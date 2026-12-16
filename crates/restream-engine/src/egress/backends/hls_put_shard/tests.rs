use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::*;
use crate::egress::backends::compio_tcp::CompioTcpPoller;
use crate::egress::command::{FeedId, ShardId};
use crate::egress::policy::LeafPolicy;
use crate::egress::shard::{EgressShardConfig, EgressShardHandle};

mod panic;

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    content_type: String,
    body: Vec<u8>,
    connection: usize,
}

/// A scripted HTTP/1.1 origin on std threads: `answer(nth request, target)`
/// gives the status and whether to close the connection after answering.
struct Origin {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Origin {
    fn start(answer: impl Fn(usize, &str) -> (u16, bool) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
        let answer = Arc::new(answer);
        let seen_for_accept = seen.clone();
        std::thread::spawn(move || {
            for (connection, stream) in listener.incoming().enumerate() {
                let Ok(stream) = stream else { return };
                let (seen, answer) = (seen_for_accept.clone(), answer.clone());
                std::thread::spawn(move || serve(stream, connection, &seen, &*answer));
            }
        });
        Self { port, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        restream_sync::lock::lock(&self.seen).clone()
    }

    fn wait_for(&self, what: &str, done: impl Fn(&[Seen]) -> bool) -> Vec<Seen> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = self.seen();
            if done(&seen) {
                return seen;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {seen:#?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn serve(
    mut stream: impl std::io::Read + std::io::Write,
    connection: usize,
    seen: &Mutex<Vec<Seen>>,
    answer: &(dyn Fn(usize, &str) -> (u16, bool) + Send + Sync),
) {
    let mut buffer = Vec::new();
    loop {
        let head_end = loop {
            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
        let mut words = head.split_whitespace();
        let (method, target) = (
            words.next().unwrap().to_string(),
            words.next().unwrap().to_string(),
        );
        let content_type = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Type: "))
            .unwrap_or("")
            .to_string();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .map_or(0, |value| value.trim().parse().unwrap());
        while buffer.len() < head_end + length {
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
        }
        let body = buffer[head_end..head_end + length].to_vec();
        buffer.drain(..head_end + length);
        let nth = {
            let mut seen = restream_sync::lock::lock(seen);
            seen.push(Seen {
                method,
                target: target.clone(),
                content_type,
                body,
                connection,
            });
            seen.len() - 1
        };
        let (status, close) = answer(nth, &target);
        let connection_header = if close { "Connection: close\r\n" } else { "" };
        let response =
            format!("HTTP/1.1 {status} X\r\n{connection_header}Content-Length: 0\r\n\r\n");
        if stream.write_all(response.as_bytes()).is_err() || close {
            return;
        }
    }
}

struct Output {
    handle: EgressShardHandle,
    store: Arc<HlsStore>,
    bytes_sent: Arc<AtomicU64>,
    terminated: Arc<AtomicBool>,
    upload_status: Arc<Mutex<crate::egress::leaf::UploadStatus>>,
}

impl Output {
    fn upload_status(&self) -> crate::egress::leaf::UploadStatus {
        restream_sync::lock::lock(&self.upload_status).clone()
    }
}

fn start_output(port: u16) -> Output {
    start_output_with(
        format!("http://127.0.0.1:{port}/live/out.m3u8"),
        crate::egress::tls::rustls_client_config(),
        Bytes::from_static(b"segment-zero"),
    )
}

fn start_output_with(
    url: String,
    client_config: Arc<rustls::ClientConfig>,
    first_segment: Bytes,
) -> Output {
    let store = Arc::new(HlsStore::new());
    store.push_segment(1.5, first_segment);
    start_output_store(url, client_config, store)
}

fn start_fmp4_output(port: u16) -> Output {
    let store = Arc::new(HlsStore::new());
    store.publish_fmp4_segment(
        1.5,
        Bytes::from_static(b"init-0"),
        Bytes::from_static(b"media-0"),
    );
    start_output_store(
        format!("http://127.0.0.1:{port}/live/out.m3u8"),
        crate::egress::tls::rustls_client_config(),
        store,
    )
}

fn start_output_store(
    url: String,
    client_config: impl Into<crate::egress::tls::TrustRootHandle>,
    store: Arc<HlsStore>,
) -> Output {
    let client_config = client_config.into();
    let config = EgressShardConfig::new(16, 4, 4, 4, Duration::from_millis(5)).unwrap();
    let backend_store = store.clone();
    let handle = EgressShardHandle::spawn_with(ShardId::new(0), config, move || {
        HlsPutShardBackend::new(
            CompioTcpPoller::new(64).unwrap(),
            backend_store,
            client_config,
            8,
        )
    });
    let bytes_sent = Arc::new(AtomicU64::new(0));
    let terminated = Arc::new(AtomicBool::new(false));
    let upload_status = Arc::new(Mutex::new(crate::egress::leaf::UploadStatus::default()));
    handle
        .try_send(EgressCommand::Add(OutputSpec {
            id: OutputId::new("out-hls"),
            generation: 1,
            feed: FeedId::new("hls:pipe"),
            protocol: ProtocolSpec::HlsPut { url },
            policy: LeafPolicy::default(),
            progress: EgressProgressSink {
                bytes_sent: Some(bytes_sent.clone()),
                terminated_unexpectedly: Some(terminated.clone()),
                upload_status: Some(upload_status.clone()),
                ..Default::default()
            },
        }))
        .unwrap();
    Output {
        handle,
        store,
        bytes_sent,
        terminated,
        upload_status,
    }
}

fn segment_targets(seen: &[Seen]) -> Vec<String> {
    seen.iter()
        .filter(|request| request.target.ends_with(".ts"))
        .map(|request| request.target.rsplit_once('-').unwrap().1.to_string())
        .collect()
}

/// A whole session on a real shard thread: segment, playlist, a second
/// segment on the next publish, all on one persistent connection, then the
/// end playlist after the output is removed.
#[test]
fn a_session_uploads_on_one_connection_and_ends_with_endlist() {
    let origin = Origin::start(|_, _| (200, false));
    let output = start_output(origin.port);

    origin.wait_for("segment and playlist", |seen| seen.len() >= 2);
    output
        .store
        .push_segment(1.5, Bytes::from_static(b"segment-one"));
    output.handle.try_send(EgressCommand::FeedWake).unwrap();
    origin.wait_for("second segment and playlist", |seen| seen.len() >= 4);
    output
        .handle
        .try_send(EgressCommand::Remove(OutputId::new("out-hls")))
        .unwrap();
    let seen = origin.wait_for("end playlist", |seen| {
        seen.last()
            .is_some_and(|last| last.body.ends_with(b"#EXT-X-ENDLIST\n"))
    });

    assert!(seen.iter().all(|request| request.method == "PUT"));
    assert_eq!(segment_targets(&seen), ["0.ts", "1.ts"]);
    let order: Vec<bool> = seen
        .iter()
        .map(|request| request.target.ends_with(".ts"))
        .collect();
    assert_eq!(
        order,
        [true, false, true, false, false],
        "segment, playlist, ..."
    );
    assert_eq!(seen[0].body, b"segment-zero");
    assert!(
        seen.iter()
            .all(|request| request.connection == seen[0].connection),
        "one persistent connection"
    );
    assert!(output.bytes_sent.load(Ordering::Relaxed) >= 23);
    assert!(!output.terminated.load(Ordering::Relaxed));
    assert!(!output.handle.shutdown_and_join().panicked);
}

/// fMP4 on a real shard: init before media, EXT-X-VERSION:7 + EXT-X-MAP,
/// CMAF content types/extensions, one persistent connection and an end
/// playlist that repeats the map.
#[test]
fn an_fmp4_session_uploads_init_media_and_version7_map_on_one_connection() {
    let origin = Origin::start(|_, _| (200, false));
    let output = start_fmp4_output(origin.port);

    let seen = origin.wait_for("init, media and playlist", |seen| seen.len() >= 3);
    assert!(seen[0].target.ends_with("-init.mp4"), "{seen:?}");
    assert!(seen[1].target.ends_with("-0.m4s"), "{seen:?}");
    assert_eq!(seen[2].target, "/live/out.m3u8");
    assert_eq!(
        seen[0].content_type,
        crate::hls::upload_policy::HLS_FMP4_INIT_CONTENT_TYPE
    );
    assert_eq!(seen[0].body, b"init-0");
    assert_eq!(
        seen[1].content_type,
        crate::hls::upload_policy::HLS_FMP4_SEGMENT_CONTENT_TYPE
    );
    assert_eq!(seen[1].body, b"media-0");
    assert_eq!(
        seen[2].content_type,
        crate::hls::upload_policy::HLS_PLAYLIST_CONTENT_TYPE
    );
    let init_name = seen[0].target.rsplit('/').next().unwrap().to_string();
    let playlist = std::str::from_utf8(&seen[2].body).unwrap();
    assert!(playlist.contains("#EXT-X-VERSION:7\n"), "{playlist}");
    assert!(
        playlist.contains(&format!("#EXT-X-MAP:URI=\"{init_name}\"\n")),
        "{playlist}"
    );
    assert!(playlist.contains("-0.m4s\n"), "{playlist}");

    output.store.publish_fmp4_segment(
        1.5,
        Bytes::from_static(b"init-0"),
        Bytes::from_static(b"media-1"),
    );
    output.handle.try_send(EgressCommand::FeedWake).unwrap();
    let seen = origin.wait_for("second fMP4 media and playlist", |seen| seen.len() >= 5);
    assert!(seen[3].target.ends_with("-1.m4s"), "{seen:?}");
    assert_eq!(seen[3].body, b"media-1");
    assert_eq!(seen[4].target, "/live/out.m3u8");
    let playlist = std::str::from_utf8(&seen[4].body).unwrap();
    assert_eq!(playlist.matches("#EXT-X-MAP:").count(), 1, "{playlist}");
    assert!(playlist.contains("-0.m4s\n"), "{playlist}");
    assert!(playlist.contains("-1.m4s\n"), "{playlist}");
    assert_eq!(
        seen.iter()
            .filter(|request| request.target.ends_with("-init.mp4"))
            .count(),
        1,
        "the init is uploaded once: {seen:?}"
    );
    assert!(
        seen.iter()
            .all(|request| request.connection == seen[0].connection),
        "one persistent connection"
    );

    output
        .handle
        .try_send(EgressCommand::Remove(OutputId::new("out-hls")))
        .unwrap();
    let seen = origin.wait_for("fMP4 end playlist", |seen| {
        seen.last()
            .is_some_and(|last| last.body.ends_with(b"#EXT-X-ENDLIST\n"))
    });
    let end = std::str::from_utf8(&seen.last().unwrap().body).unwrap();
    assert!(end.contains("#EXT-X-VERSION:7\n"), "{end}");
    assert!(
        end.contains(&format!("#EXT-X-MAP:URI=\"{init_name}\"\n")),
        "{end}"
    );
    assert!(!output.terminated.load(Ordering::Relaxed));
    assert!(!output.handle.shutdown_and_join().panicked);
}

/// An output abandoned because its stage ended sends no end playlist, so
/// the destination keeps the stream open for the retry; the shard drops it
/// and uploads nothing more for it, even through a shutdown.
#[test]
fn an_abandoned_output_ends_without_an_end_playlist() {
    let origin = Origin::start(|_, _| (200, false));
    let output = start_output(origin.port);

    origin.wait_for("segment and playlist", |seen| seen.len() >= 2);
    output
        .handle
        .try_send(EgressCommand::Abandon(OutputId::new("out-hls")))
        .unwrap();
    output
        .store
        .push_segment(1.5, Bytes::from_static(b"segment-one"));
    output.handle.try_send(EgressCommand::FeedWake).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!output.handle.shutdown_and_join().panicked);

    let seen = origin.seen();
    assert_eq!(seen.len(), 2, "nothing after the abandon");
    assert!(
        seen.iter()
            .all(|request| !request.body.ends_with(b"#EXT-X-ENDLIST\n"))
    );
    assert!(!output.terminated.load(Ordering::Relaxed));
}

/// A 401 (YouTube: the cid expired) ends the leaf without a retry and
/// reports it, so the egress task records the failure.
#[test]
fn a_rejection_ends_the_leaf_and_reports_it() {
    let origin = Origin::start(|_, _| (401, false));
    let output = start_output(origin.port);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !output.terminated.load(Ordering::Relaxed) {
        assert!(Instant::now() < deadline, "the rejection was not reported");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(origin.seen().len(), 1, "no retry after a 401");
    assert!(!output.handle.shutdown_and_join().panicked);
}

/// A rejection after a retried failure ends the retry: the output reports
/// the rejection, not a retry still in progress.
#[test]
fn a_rejection_after_a_retry_reports_no_retry() {
    let origin = Origin::start(|nth, _| (if nth == 0 { 503 } else { 401 }, false));
    let output = start_output(origin.port);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !output.terminated.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "the rejection was not reported");
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = output.upload_status();
    assert_eq!(status.failures, 2);
    assert_eq!(status.retry, None, "the rejection left a retry in progress");
    let (phase, message) = status.last_failure.expect("the rejection is recorded");
    assert_eq!(phase, "upload_segment");
    assert!(
        message.contains("rejected") && message.ends_with("with HTTP 401"),
        "{message}"
    );
    assert!(!output.handle.shutdown_and_join().panicked);
}

/// A 503 is retried on a fresh connection and the session recovers.
#[test]
fn a_server_error_is_retried_on_a_new_connection() {
    let origin = Origin::start(|nth, _| (if nth == 0 { 503 } else { 200 }, false));
    let output = start_output(origin.port);
    let seen = origin.wait_for("the retry and the playlist", |seen| seen.len() >= 3);
    assert_eq!(
        segment_targets(&seen[..2]),
        ["0.ts", "0.ts"],
        "the same segment again"
    );
    assert_ne!(seen[0].connection, seen[1].connection, "a fresh connection");
    assert!(!output.terminated.load(Ordering::Relaxed));
    // Reported as the Tokio uploader reports it: the failure with its
    // object and status, and no retry left once the upload succeeded.
    let status = output.upload_status();
    assert_eq!(status.failures, 1);
    let (phase, message) = status.last_failure.expect("the failure is recorded");
    assert_eq!(phase, "upload_segment");
    assert!(
        message.ends_with("-0.ts returned HTTP 503 Service Unavailable"),
        "{message}"
    );
    assert_eq!(status.retry, None, "the success cleared the retry");
    assert!(!output.handle.shutdown_and_join().panicked);
}

/// While a request is being retried the output reports the retry (its
/// attempts and backoff), as the Tokio uploader does.
#[test]
fn a_retry_in_progress_is_reported() {
    let origin = Origin::start(|_, _| (503, false));
    let output = start_output(origin.port);
    let deadline = Instant::now() + Duration::from_secs(5);
    while output.upload_status().retry.is_none() {
        assert!(Instant::now() < deadline, "no retry was reported");
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = output.upload_status();
    let (attempts, backoff_ms) = status.retry.expect("checked above");
    assert!(attempts >= 1);
    let expected = u64::try_from(crate::hls::upload_policy::backoff(attempts).as_millis()).unwrap();
    assert_eq!(backoff_ms, expected);
    assert_eq!(
        status.last_failure.map(|(phase, _)| phase),
        Some("upload_segment")
    );
    assert!(!output.terminated.load(Ordering::Relaxed));
    assert!(!output.handle.shutdown_and_join().panicked);
}

/// An origin that closes after every response still gets every upload,
/// each on a new connection and without a failed attempt.
#[test]
fn an_origin_that_closes_after_each_response_gets_every_upload() {
    let origin = Origin::start(|_, _| (200, true));
    let output = start_output(origin.port);
    origin.wait_for("segment and playlist", |seen| seen.len() >= 2);
    output
        .store
        .push_segment(1.5, Bytes::from_static(b"segment-one"));
    output.handle.try_send(EgressCommand::FeedWake).unwrap();
    let seen = origin.wait_for("second segment and playlist", |seen| seen.len() >= 4);
    assert_eq!(segment_targets(&seen), ["0.ts", "1.ts"]);
    let connections: std::collections::BTreeSet<_> =
        seen.iter().map(|request| request.connection).collect();
    assert_eq!(
        connections.len(),
        seen.len(),
        "a new connection per request"
    );
    assert!(!output.handle.shutdown_and_join().panicked);
}

fn backend(capacity: usize) -> HlsPutShardBackend<CompioTcpPoller> {
    let store = Arc::new(HlsStore::new());
    store.push_segment(1.5, Bytes::from_static(b"segment-zero"));
    HlsPutShardBackend::new(
        CompioTcpPoller::new(64).unwrap(),
        store,
        crate::egress::tls::rustls_client_config(),
        capacity,
    )
}

fn hls_spec(id: &str, port: u16) -> OutputSpec {
    OutputSpec {
        id: OutputId::new(id),
        generation: 1,
        feed: FeedId::new("hls:pipe"),
        protocol: ProtocolSpec::HlsPut {
            url: format!("http://127.0.0.1:{port}/live/{id}.m3u8"),
        },
        policy: LeafPolicy::default(),
        progress: EgressProgressSink::default(),
    }
}

/// A DNS answer for a removed output must not connect the output that
/// reuses its slot (both start their lookups at token 1): it would send
/// the new output's segments and stream key to the old output's origin.
#[test]
fn a_removed_outputs_late_dns_answer_does_not_reach_the_slots_next_output() {
    let mut backend = backend(1);
    backend.on_command(EgressCommand::Add(hls_spec("old", 1)));
    let old = backend.by_output[&OutputId::new("old")];
    backend.close_slot(old);
    backend.on_command(EgressCommand::Add(hls_spec("new", 2)));
    let new = backend.by_output[&OutputId::new("new")];
    let new_token = match backend.slots.get(new).map(|slot| &slot.conn) {
        Some(Conn::Resolving { token, .. }) => *token,
        _ => panic!("the new output resolves first"),
    };

    backend.resolved(Resolved {
        key: old,
        token: new_token,
        addr: Ok("127.0.0.1:9".parse().unwrap()),
    });

    assert!(
        matches!(
            backend.slots.get(new).map(|slot| &slot.conn),
            Some(Conn::Resolving { .. })
        ),
        "the old output's answer connected the new output"
    );
}

/// A lookup or connect that outlives its deadline fails the waiting
/// request (and is retried) instead of holding the slot until the kernel
/// gives up, with the shard re-arming an already-expired timer meanwhile.
#[test]
fn an_expired_resolve_fails_the_waiting_request() {
    let mut backend = backend(1);
    backend.on_command(EgressCommand::Add(hls_spec("slow-dns", 1)));
    let key = backend.by_output[&OutputId::new("slow-dns")];
    let past = Instant::now() - Duration::from_secs(1);
    if let Some(slot) = backend.slots.get_mut(key) {
        assert!(
            slot.waiting_request.is_some(),
            "the first segment waits for a connection"
        );
        slot.conn = Conn::Resolving {
            token: u64::MAX,
            deadline: past,
        };
    }

    backend.drive(key, Instant::now());

    let slot = backend.slots.get(key).unwrap();
    assert!(
        !matches!(
            slot.conn,
            Conn::Resolving {
                token: u64::MAX,
                ..
            }
        ),
        "the expired lookup still holds the slot"
    );
    assert!(
        slot.waiting_request.is_none(),
        "the request was failed and handed back"
    );
}

/// Remove then shutdown (the last output on a pipeline): while the end
/// playlist is in flight the backend must report work, or the shard's
/// "idle while draining" check stops it and EXT-X-ENDLIST is lost.
#[test]
fn a_drain_stays_alive_while_an_end_playlist_is_in_flight() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Accepts and reads, never answers: every exchange stays in flight.
    let _silent = std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().take(4).collect();
        std::thread::sleep(Duration::from_secs(5));
        drop(held);
    });
    let mut backend = backend(1);
    backend.on_command(EgressCommand::Add(hls_spec("ending", port)));
    let deadline = Instant::now() + Duration::from_secs(2);
    while backend
        .slots
        .get(backend.by_output[&OutputId::new("ending")])
        .is_some_and(|slot| slot.exchange.is_none())
    {
        assert!(Instant::now() < deadline, "the first upload never started");
        backend.on_ready();
        std::thread::sleep(Duration::from_millis(5));
    }
    backend.on_command(EgressCommand::Remove(OutputId::new("ending")));
    backend.on_command(EgressCommand::Shutdown);

    assert!(!backend.slots.is_empty());
    assert_ne!(
        backend.on_ready(),
        EgressShardCommandEffect::Continue,
        "a draining shard with an end playlist outstanding reported no work"
    );
    backend.on_shutdown();
}

fn scheduled_output(effect: EgressShardCommandEffect) -> Option<String> {
    match effect {
        EgressShardCommandEffect::ScheduleTimer { output_id, .. } => {
            Some(output_id.as_str().to_owned())
        }
        _ => None,
    }
}

/// The shard holds one timer, at the earliest slot deadline. It must
/// follow that deadline as slots move theirs and go away, past the heap
/// entries they leave behind: a removed or moved slot's old, earlier entry
/// must not hold the timer, and a slot with a deadline must not be missed.
#[test]
fn the_shard_timer_follows_the_earliest_live_deadline() {
    let mut backend = backend(3);
    for id in ["a", "b", "c"] {
        backend.on_command(EgressCommand::Add(hls_spec(id, 1)));
    }
    let key = |backend: &HlsPutShardBackend<_>, id: &str| backend.by_output[&OutputId::new(id)];
    let base = Instant::now() + Duration::from_secs(60);
    let set = |backend: &mut HlsPutShardBackend<_>, id: &str, at: Instant| {
        let key = key(backend, id);
        if let Some(slot) = backend.slots.get_mut(key) {
            slot.conn = Conn::Resolving {
                token: u64::MAX,
                deadline: at,
            };
        }
        backend.index_deadline(key);
    };
    set(&mut backend, "a", base);
    set(&mut backend, "b", base + Duration::from_secs(1));
    set(&mut backend, "c", base + Duration::from_secs(2));
    backend.scheduled = None;
    assert_eq!(
        scheduled_output(backend.timer_effect()).as_deref(),
        Some("a")
    );

    // a moves later than b: its earlier entry is stale.
    set(&mut backend, "a", base + Duration::from_secs(3));
    assert_eq!(
        scheduled_output(backend.timer_effect()).as_deref(),
        Some("b")
    );

    // b goes away: its entry belongs to no slot.
    let b = key(&backend, "b");
    backend.close_slot(b);
    assert_eq!(
        scheduled_output(backend.timer_effect()).as_deref(),
        Some("c")
    );

    // c loses its deadline without being indexed (the connection drops).
    let c = key(&backend, "c");
    if let Some(slot) = backend.slots.get_mut(c) {
        slot.conn = Conn::Idle;
    }
    assert_eq!(
        scheduled_output(backend.timer_effect()).as_deref(),
        Some("a")
    );

    // Nothing due before a's deadline; at it, only a is driven.
    backend.drive_due(base + Duration::from_secs(2));
    assert!(matches!(
        backend.slots.get(key(&backend, "a")).map(|slot| &slot.conn),
        Some(Conn::Resolving {
            token: u64::MAX,
            ..
        })
    ));
    backend.drive_due(base + Duration::from_secs(3));
    assert!(
        !matches!(
            backend.slots.get(key(&backend, "a")).map(|slot| &slot.conn),
            Some(Conn::Resolving {
                token: u64::MAX,
                ..
            })
        ),
        "a's expired lookup was not driven at its deadline"
    );
}

/// An HTTPS origin: `Origin` with each connection behind a rustls server
/// using a fresh self-signed certificate for 127.0.0.1. Returns the origin
/// and a client config that trusts only that certificate (through the
/// production extra-roots path).
fn tls_origin() -> (Origin, Arc<rustls::ClientConfig>) {
    let (origin, pem) = tls_origin_with_cert();
    let path = std::env::temp_dir().join(format!(
        "restream-hls-tls-origin-{}-{}.pem",
        std::process::id(),
        NEXT_TLS_ORIGIN_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, &pem).unwrap();
    let client_config = crate::egress::tls::client_config::rustls_client_config_with_extra_roots(
        path.to_str().unwrap(),
    )
    .unwrap();
    let _ = std::fs::remove_file(&path);
    (origin, client_config)
}

static NEXT_TLS_ORIGIN_FILE: AtomicU64 = AtomicU64::new(0);

fn tls_origin_with_cert() -> (Origin, Vec<u8>) {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    let cert_key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let cert_pem = cert_key.cert.pem().into_bytes();
    let server_config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert_key.cert.der().clone()],
            PrivatePkcs8KeyDer::from(cert_key.signing_key.serialize_der()).into(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
    let seen_for_accept = seen.clone();
    std::thread::spawn(move || {
        for (connection, stream) in listener.incoming().enumerate() {
            let Ok(stream) = stream else { return };
            let (seen, server_config) = (seen_for_accept.clone(), server_config.clone());
            std::thread::spawn(move || {
                let tls = rustls::ServerConnection::new(server_config).unwrap();
                let stream = rustls::StreamOwned::new(tls, stream);
                serve(stream, connection, &seen, &|_, _| (200, false));
            });
        }
    });
    (Origin { port, seen }, cert_pem)
}

/// A segment several times the 64 KiB transmit staging bound goes out in
/// many sends; all but the last carry MSG_MORE. Over kernel TLS the last
/// send must not, or the final record stays open in the kernel and the
/// origin never receives the end of the body.
#[test]
fn an_https_segment_larger_than_the_staging_bound_arrives_whole() {
    use rustls::{CipherSuite, ProtocolVersion};
    // The client offers only suites kTLS supports (see `crypto_provider`).
    if ![
        CipherSuite::TLS13_AES_128_GCM_SHA256,
        CipherSuite::TLS13_AES_256_GCM_SHA384,
    ]
    .into_iter()
    .any(|suite| crate::egress::tls::ktls::supports(ProtocolVersion::TLSv1_3, suite))
    {
        return;
    }
    let (origin, client_config) = tls_origin();
    let segment: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();
    let output = start_output_with(
        format!("https://127.0.0.1:{}/live/out.m3u8", origin.port),
        client_config,
        Bytes::from(segment.clone()),
    );
    let seen = origin.wait_for("the large segment", |seen| {
        seen.iter().any(|request| request.target.ends_with(".ts"))
    });
    let uploaded = seen
        .iter()
        .find(|request| request.target.ends_with(".ts"))
        .unwrap();
    assert_eq!(uploaded.body.len(), segment.len());
    assert!(uploaded.body == segment, "the segment arrived altered");
    assert!(!output.terminated.load(Ordering::Relaxed));
    let _ = output.handle.try_send(EgressCommand::Shutdown);
}

/// A live shard's TLS connections read the shared trust-root handle at leaf
/// activation: replacing a valid PEM file and refreshing the cache changes
/// the CA accepted by a new output's connection without replacing the shard,
/// while the already-open connection keeps the handshake it made.
#[test]
fn a_live_tls_shard_uses_reloaded_roots_for_new_connections() {
    use rustls::{CipherSuite, ProtocolVersion};
    if ![
        CipherSuite::TLS13_AES_128_GCM_SHA256,
        CipherSuite::TLS13_AES_256_GCM_SHA384,
    ]
    .into_iter()
    .any(|suite| crate::egress::tls::ktls::supports(ProtocolVersion::TLSv1_3, suite))
    {
        return;
    }
    let (origin_a, pem_a) = tls_origin_with_cert();
    let (origin_b, pem_b) = tls_origin_with_cert();
    let path = std::env::temp_dir().join(format!(
        "restream-hls-tls-reload-{}-{}.pem",
        std::process::id(),
        NEXT_TLS_ORIGIN_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, &pem_a).unwrap();
    let handle = crate::egress::tls::resolve_trust_roots(Some(path.to_str().unwrap())).unwrap();
    let store = Arc::new(HlsStore::new());
    store.push_segment(1.5, Bytes::from_static(b"segment-zero"));
    let output = start_output_store(
        format!("https://127.0.0.1:{}/live/out.m3u8", origin_a.port),
        handle,
        store,
    );
    origin_a.wait_for("first TLS upload", |seen| !seen.is_empty());

    std::fs::write(&path, &pem_b).unwrap();
    crate::egress::tls::resolve_trust_roots(Some(path.to_str().unwrap())).unwrap();
    let spec = OutputSpec {
        id: OutputId::new("out-reloaded"),
        generation: 1,
        feed: FeedId::new("hls:pipe"),
        protocol: ProtocolSpec::HlsPut {
            url: format!("https://127.0.0.1:{}/live/out-reloaded.m3u8", origin_b.port),
        },
        policy: LeafPolicy::default(),
        progress: EgressProgressSink::default(),
    };
    output.handle.try_send(EgressCommand::Add(spec)).unwrap();
    origin_b.wait_for("reloaded-roots TLS upload", |seen| !seen.is_empty());
    let _ = output
        .handle
        .try_send(EgressCommand::Remove(OutputId::new("out-reloaded")));
    let _ = output
        .handle
        .try_send(EgressCommand::Remove(OutputId::new("out-hls")));
    let _ = output.handle.shutdown_and_join();
    let _ = std::fs::remove_file(&path);
}
