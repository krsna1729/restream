//! HTTP PUT uploader for remote HLS ingest targets, on Tokio with Reqwest.
//!
//! What to send, where (both the `file=` query and the playlist-path URL
//! shapes) and how to react is [`crate::hls::upload_policy`]; this module is
//! the transport and the egress status reporting.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tracing::warn;

use reqwest::{Client, Url};

use crate::engine::MediaEngine;
use crate::engine_registries::EgressRegistration;
use crate::hls::HlsStore;
use crate::hls::upload_policy::{
    Next, ResultEffect, Stopped, UploadOutcome, UploadPolicy, UploadRequest, UploadTarget,
    backlog_dropped_message, backoff, derive_hls_upload_url, dropped_message, phase,
    rejected_message, status_failure_message, upload_session_token,
};
use restream_domain::domain::stage::StageKey;
use restream_domain::domain::state::EgressPhase;

const HLS_UPLOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// The end-of-stream playlist after a stop gets this long, once.
const HLS_UPLOAD_END_TIMEOUT: Duration = Duration::from_secs(1);

/// `<manufacturer> / <model> / <version>`: YouTube asks for this form and
/// Akamai requires a User-Agent on every request.
const HLS_UPLOAD_USER_AGENT: &str = concat!("Restream / restream / ", env!("CARGO_PKG_VERSION"));

/// The clients every uploader shares: one connection pool and one TLS
/// configuration, instead of a pool and TLS state per output. `fresh` keeps
/// no idle connections: every request on it opens a new connection and
/// resolves the host again. It serves retries, which Akamai asks to
/// re-resolve, and `HLS_UPLOAD_AVOID_POOL` after any failure, until the
/// pooled connection to the failing node has idled out. The cache entry
/// remembers its rustls config so a changed trust-root set rebuilds both
/// clients (dropping the old pools) instead of reusing a stale handshake.
struct HlsUploadClients {
    tls: Arc<rustls::ClientConfig>,
    generation: u64,
    pooled: Client,
    fresh: Client,
}

#[derive(Default)]
struct HlsUploadClientCache {
    default: Option<Arc<HlsUploadClients>>,
    by_path: HashMap<String, Arc<HlsUploadClients>>,
}

static HLS_UPLOAD_CLIENTS: LazyLock<Mutex<HlsUploadClientCache>> =
    LazyLock::new(|| Mutex::new(HlsUploadClientCache::default()));

fn build_hls_upload_clients(tls: Arc<rustls::ClientConfig>, generation: u64) -> HlsUploadClients {
    let build_tls = tls.clone();
    let build = move |fresh: bool| {
        let mut builder = restream_http::client_builder_with_tls((*build_tls).clone())
            .user_agent(HLS_UPLOAD_USER_AGENT);
        if fresh {
            builder = builder.pool_max_idle_per_host(0);
        }
        builder.build().unwrap_or_else(|error| {
            warn!(error = %error, "HLS upload client build failed; using a default client");
            restream_http::client()
        })
    };
    HlsUploadClients {
        tls,
        generation,
        pooled: build(false),
        fresh: build(true),
    }
}

/// Uses the egress TLS cache (`egress::tls`, the same bounded PEM policy,
/// reload and cipher suites as the RTMPS and HLS fabric paths), reading a
/// configured PEM path on the blocking pool before selecting the matching
/// pooled and fresh Reqwest clients. A path/content change rebuilds both
/// clients; an unchanged config reuses them. Different configured paths and
/// the no-extra-roots default have separate cache entries.
async fn hls_upload_clients(extra_trust_roots_pem_path: Option<&str>) -> Arc<HlsUploadClients> {
    let (tls, generation) = match crate::egress::tls::resolve_trust_roots_async(
        extra_trust_roots_pem_path,
    )
    .await
    {
        Ok(handle) => handle.config_and_generation(),
        Err(error) => {
            if !error.already_warned() {
                warn!(error = %error, "HLS upload TLS extra trust roots unusable; using the default roots");
            }
            crate::egress::tls::default_trust_roots_handle().config_and_generation()
        }
    };
    after_resolve(extra_trust_roots_pem_path.unwrap_or(""));
    let Some(path) = extra_trust_roots_pem_path else {
        let mut cache = restream_sync::lock::lock(&HLS_UPLOAD_CLIENTS);
        if let Some(existing) = cache.default.as_ref()
            && Arc::ptr_eq(&existing.tls, &tls)
        {
            return existing.clone();
        }
        let built = Arc::new(build_hls_upload_clients(tls, generation));
        cache.default = Some(built.clone());
        return built;
    };
    {
        let cache = restream_sync::lock::lock(&HLS_UPLOAD_CLIENTS);
        if let Some(existing) = cache.by_path.get(path)
            && (existing.generation > generation
                || (existing.generation == generation && Arc::ptr_eq(&existing.tls, &tls)))
        {
            return existing.clone();
        }
    }
    let built = Arc::new(build_hls_upload_clients(tls, generation));
    let mut cache = restream_sync::lock::lock(&HLS_UPLOAD_CLIENTS);
    if let Some(existing) = cache.by_path.get(path)
        && (existing.generation > built.generation
            || (existing.generation == built.generation && Arc::ptr_eq(&existing.tls, &built.tls)))
    {
        return existing.clone();
    }
    cache.by_path.insert(path.to_owned(), built.clone());
    built
}

#[cfg(test)]
type AfterResolveHook = Box<dyn FnOnce(&str) + Send>;

#[cfg(test)]
static AFTER_RESOLVE: Mutex<Option<(String, AfterResolveHook)>> = Mutex::new(None);

#[cfg(test)]
fn set_after_resolve_hook(path: &str, hook: impl FnOnce(&str) + Send + 'static) {
    *restream_sync::lock::lock(&AFTER_RESOLVE) = Some((path.to_owned(), Box::new(hook)));
}

#[cfg(test)]
fn after_resolve(path: &str) {
    let hook = {
        let mut slot = restream_sync::lock::lock(&AFTER_RESOLVE);
        if slot.as_ref().is_some_and(|(expected, _)| expected == path) {
            slot.take().map(|(_, hook)| hook)
        } else {
            None
        }
    };
    if let Some(hook) = hook {
        hook(path);
    }
}

#[cfg(not(test))]
fn after_resolve(_path: &str) {}

/// Reqwest's default idle timeout for pooled connections: after a failure an
/// output stays on fresh connections this long, so its next first attempt
/// does not go back to the failed node's keep-alive connection.
const HLS_UPLOAD_AVOID_POOL: Duration = Duration::from_secs(90);

pub struct HlsUploadStart {
    pub output_id: String,
    pub pipeline_id: String,
    pub target_url: String,
    pub terminal_stage_key: StageKey,
}

pub async fn start_hls_put_upload(
    start: HlsUploadStart,
    store: Arc<HlsStore>,
    engine: Arc<MediaEngine>,
    registration: EgressRegistration,
) {
    let report = Report {
        engine: &engine,
        output_id: &start.output_id,
        pipeline_id: &start.pipeline_id,
        registration: &registration,
    };
    if let Some(playlist_url) = prepare_upload(&start, &report).await {
        upload_loop(store, &report, &playlist_url).await;
    }
}

async fn prepare_upload(start: &HlsUploadStart, report: &Report<'_>) -> Option<Url> {
    let Report {
        engine,
        output_id,
        registration,
        ..
    } = *report;
    let terminal_stage_key = &start.terminal_stage_key;

    let terminal_matches = engine
        .with_active_egress(output_id, |egress| {
            egress.attempt_id == registration.attempt_id
                && egress.terminal_stage_key.as_ref() == Some(terminal_stage_key)
        })
        .await
        .unwrap_or(false);
    if !terminal_matches {
        engine
            .record_egress_error_if_current(
                output_id,
                registration,
                "hls_terminal_stage_mismatch",
                format!("expected terminal stage {terminal_stage_key}"),
            )
            .await;
        return None;
    }

    engine
        .update_egress_phase_if_current(output_id, registration, EgressPhase::Uploading)
        .await;
    let playlist_url = match Url::parse(&start.target_url) {
        Ok(url) => url,
        Err(err) => {
            warn!(output_id = %output_id, err = %err, "invalid HLS upload URL");
            engine
                .record_egress_error_if_current(
                    output_id,
                    registration,
                    "parse_url",
                    err.to_string(),
                )
                .await;
            return None;
        }
    };
    if let Some(host) = playlist_url.host_str() {
        let port = playlist_url
            .port_or_known_default()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        engine
            .update_egress_target_addr_if_current(output_id, registration, format!("{host}:{port}"))
            .await;
    }
    Some(playlist_url)
}

async fn upload_loop(store: Arc<HlsStore>, report: &Report<'_>, playlist_url: &Url) {
    let cancel = &report.registration.cancel_token;
    let mut published = store.subscribe();
    drop(store);
    // Once every store handle is gone no segment can follow, but uploads
    // already taken (and their retries) still finish.
    let mut store_open = true;
    let mut policy = UploadPolicy::new(upload_session_token());
    let mut dropped = 0;
    let mut backlog_dropped = 0;
    // Why the last request failed, so a drop reports its cause.
    let mut last_failure: Option<String> = None;
    let mut avoid_pool_until: Option<Instant> = None;
    loop {
        let next = policy.next(Instant::now());
        if policy.dropped_segments() > dropped {
            dropped = policy.dropped_segments();
            if policy.backlog_dropped_segments() > backlog_dropped {
                backlog_dropped = policy.backlog_dropped_segments();
                report.backlog_dropped(dropped).await;
            } else {
                report.dropped(dropped, last_failure.as_deref()).await;
            }
        }
        match next {
            Next::Put(request) => {
                let avoid_pool = avoid_pool_until.is_some_and(|until| Instant::now() < until);
                let Some((outcome, failure)) =
                    put_request(report, playlist_url, &request, avoid_pool).await
                else {
                    // Abandon the request; the stop sends the end playlist next.
                    policy.on_result(UploadOutcome::Transport, Instant::now());
                    policy.finish();
                    continue;
                };
                if failure.is_some() {
                    last_failure.clone_from(&failure);
                    avoid_pool_until = Some(Instant::now() + HLS_UPLOAD_AVOID_POOL);
                } else {
                    last_failure = None;
                }
                if let Some(effect) = policy.on_result(outcome, Instant::now()) {
                    report.result(&request, effect, failure).await;
                }
            }
            Next::Wait(until) => {
                if !store_open && until.is_none() {
                    return;
                }
                let backoff = async {
                    match until {
                        Some(until) => tokio::time::sleep_until(until.into()).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = cancel.cancelled(), if !policy.is_finishing() => {
                        policy.finish();
                    }
                    changed = published.changed(), if store_open => {
                        if changed.is_err() {
                            store_open = false;
                        } else if let Some(snapshot) = published.borrow_and_update().clone() {
                            policy.on_publish(&snapshot, std::time::Instant::now());
                        }
                    }
                    _ = backoff => {}
                }
            }
            Next::Stop(Stopped::Ended) => return,
            Next::Stop(Stopped::Rejected { status }) => {
                report.log_rejection(status);
                return;
            }
        }
    }
}

/// `None` means cancellation interrupted an ordinary PUT. The end
/// playlist instead gets its own deadline, even after cancellation.
async fn put_request(
    report: &Report<'_>,
    playlist_url: &Url,
    request: &UploadRequest,
    avoid_pool: bool,
) -> Option<(UploadOutcome, Option<String>)> {
    let url = object_url(playlist_url, request);
    let ending = matches!(request.target, UploadTarget::Playlist { end: true, .. });
    let timeout = if ending {
        HLS_UPLOAD_END_TIMEOUT
    } else {
        HLS_UPLOAD_REQUEST_TIMEOUT
    };
    let clients = hls_upload_clients(report.engine.hls_upload_trust_roots()).await;
    let client = if request.fresh_connection || avoid_pool {
        &clients.fresh
    } else {
        &clients.pooled
    };
    let send = send_upload(client, url, request, timeout);
    let result = if ending {
        send.await
    } else {
        tokio::select! {
            result = send => result,
            _ = report.registration.cancel_token.cancelled() => return None,
        }
    };
    Some(match result {
        Ok(status) if status.is_success() => (UploadOutcome::Status(status.as_u16()), None),
        Ok(status) => (
            UploadOutcome::Status(status.as_u16()),
            Some(status_failure_message(request, status.as_u16())),
        ),
        Err(error) => (UploadOutcome::Transport, Some(error)),
    })
}

/// Status reporting for one uploader.
struct Report<'a> {
    engine: &'a MediaEngine,
    output_id: &'a str,
    pipeline_id: &'a str,
    registration: &'a EgressRegistration,
}

impl Report<'_> {
    fn log_rejection(&self, status: u16) {
        warn!(
            output_id = %self.output_id,
            pipeline_id = %self.pipeline_id,
            status,
            "HLS ingest rejected the upload; not retrying"
        );
    }

    /// A segment failed for its whole retry window. The failure stays
    /// recorded as an `upload_segment` failure with its cause (a timeout, a
    /// status, a reset); the drop only adds to the message.
    async fn dropped(&self, total: u64, cause: Option<&str>) {
        let cause = cause.unwrap_or("upload failed");
        warn!(
            output_id = %self.output_id,
            pipeline_id = %self.pipeline_id,
            total,
            cause,
            "HLS segment still failing after its duration; dropped"
        );
        self.engine
            .record_egress_error_if_current(
                self.output_id,
                self.registration,
                "upload_segment",
                dropped_message(cause, total),
            )
            .await;
    }

    /// The destination accepted uploads more slowly than live: the backlog
    /// passed its bound and the oldest waiting segment was dropped.
    async fn backlog_dropped(&self, total: u64) {
        warn!(
            output_id = %self.output_id,
            pipeline_id = %self.pipeline_id,
            total,
            "HLS upload backlog over its bound; oldest waiting segment dropped"
        );
        self.engine
            .record_egress_error_if_current(
                self.output_id,
                self.registration,
                "upload_segment",
                backlog_dropped_message(total),
            )
            .await;
    }

    async fn result(&self, request: &UploadRequest, effect: ResultEffect, failure: Option<String>) {
        let kind = phase(&request.target);
        match effect {
            ResultEffect::Acknowledged { bytes } => {
                self.engine
                    .clear_egress_retry_state_if_current(self.output_id, self.registration)
                    .await;
                self.engine
                    .record_egress_progress_if_current(self.output_id, self.registration, bytes)
                    .await;
            }
            ResultEffect::WillRetry { attempts } => {
                let error = failure.unwrap_or_else(|| "upload failed".to_string());
                warn!(
                    output_id = %self.output_id,
                    pipeline_id = %self.pipeline_id,
                    object = %request.file_name,
                    attempts,
                    error = %error,
                    "HLS upload failed; retrying"
                );
                self.engine
                    .record_egress_error_if_current(self.output_id, self.registration, kind, error)
                    .await;
                let backoff_ms = u64::try_from(backoff(attempts).as_millis()).unwrap_or(u64::MAX);
                self.engine
                    .update_egress_retry_state_if_current(
                        self.output_id,
                        self.registration,
                        attempts,
                        backoff_ms,
                        backoff_ms,
                    )
                    .await;
            }
            ResultEffect::EndNotDelivered => {
                tracing::info!(
                    output_id = %self.output_id,
                    error = failure.as_deref().unwrap_or("upload failed"),
                    "HLS end playlist not delivered"
                );
            }
            ResultEffect::Rejected { status } => {
                self.engine
                    .record_egress_error_if_current(
                        self.output_id,
                        self.registration,
                        kind,
                        rejected_message(&request.file_name, status),
                    )
                    .await;
            }
        }
    }
}

fn object_url(playlist_url: &Url, request: &UploadRequest) -> Url {
    match request.target {
        UploadTarget::Playlist { .. } => playlist_url.clone(),
        UploadTarget::Init | UploadTarget::Segment { .. } => {
            derive_hls_upload_url(playlist_url, &request.file_name)
        }
    }
}

/// PUT one object; the status, or why none was received.
async fn send_upload(
    client: &Client,
    url: Url,
    request: &UploadRequest,
    timeout: Duration,
) -> Result<reqwest::StatusCode, String> {
    client
        .put(url.clone())
        .timeout(timeout)
        .header(reqwest::header::CONTENT_TYPE, request.content_type)
        .body(request.body.clone())
        .send()
        .await
        .map(|response| response.status())
        .map_err(|err| {
            if err.is_timeout() {
                format!("PUT {url} timed out after {} ms", timeout.as_millis())
            } else {
                err.to_string()
            }
        })
}

#[cfg(test)]
mod tests;
