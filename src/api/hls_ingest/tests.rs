//! The HLS push ingest route's request contract on a real HTTP server.
//! FFmpeg end-to-end pushes live in `tests/hls_push_ingest.rs`: API modules
//! never start FFmpeg.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt as _;
use reqwest::StatusCode;

use crate::application::catalog_auth::CatalogAuth;
use crate::application::pipeline_inputs::PipelineInputService;
use crate::application::services::PipelineService;
use crate::db::{self, DeadlineDb};
use restream_domain::domain::pipeline_input::{PipelineInputSource, PushAuth};
use restream_engine::engine::MediaEngine;
use restream_engine::hls_ingest::test_support::{
    INPUT_ID, PIPELINE_ID, STREAM_KEY, fmp4_video_objects, test_ingest,
};
use restream_engine::hls_ingest::{HlsIngest, HlsIngestLimits};

/// Basic auth verification uses a process-wide KDF permit; serialize the
/// tests that exercise it so parallel test threads do not observe `503`
/// credential-verification busy responses.
static BASIC_PUSH_AUTH_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A fresh password per call, so no credential is a literal in source.
fn random_password() -> String {
    use std::hash::{BuildHasher, Hasher};
    let hasher = std::collections::hash_map::RandomState::new().build_hasher();
    format!("{:016x}", hasher.finish())
}

fn source_with_auth(push_auth: PushAuth) -> PipelineInputSource {
    PipelineInputSource {
        push_auth,
        ..PipelineInputSource::keyed()
    }
}

async fn catalog(auth: PushAuth) -> (PipelineInputService, Arc<CatalogAuth>) {
    let pool = db::create_pool("sqlite::memory:").await.unwrap();
    db::setup_database_schema(&pool).await.unwrap();
    db::create_pipeline(&pool, PIPELINE_ID, "HLS", "unused-primary", None, None)
        .await
        .unwrap();
    db::create_pipeline_input(
        &pool,
        INPUT_ID,
        PIPELINE_ID,
        "Publisher",
        STREAM_KEY,
        &source_with_auth(auth),
    )
    .await
    .unwrap();
    let db = DeadlineDb::api(pool);
    let catalog = CatalogAuth::new(db.clone());
    catalog.load().await.unwrap();
    let pipelines = PipelineService::new(db.clone(), catalog.clone());
    (
        PipelineInputService::new(db, pipelines, catalog.clone()),
        catalog,
    )
}

struct Server {
    engine: Arc<MediaEngine>,
    base: String,
    _ingest: Arc<HlsIngest>,
    inputs: PipelineInputService,
}

impl Server {
    async fn set_push_auth(&self, auth: PushAuth) {
        self.inputs
            .update(
                PIPELINE_ID,
                INPUT_ID,
                "Publisher",
                true,
                source_with_auth(auth),
            )
            .await
            .unwrap();
    }
}

async fn serve(limits: HlsIngestLimits) -> Server {
    serve_with_auth(limits, PushAuth::None).await
}

async fn serve_with_auth(limits: HlsIngestLimits, auth: PushAuth) -> Server {
    let (engine, ingest) = test_ingest(limits);
    let (inputs, catalog) = catalog(auth).await;
    let app = crate::api::create_hls_ingest_router(ingest.clone(), catalog);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(crate::api::http_server::serve(
        listener,
        app,
        crate::api::http_server::ServeOptions::new(
            1_024,
            tokio_util::sync::CancellationToken::new(),
        ),
    ));
    Server {
        engine,
        base: format!("http://{address}/ingest/hls"),
        _ingest: ingest,
        inputs,
    }
}

fn small_limits() -> HlsIngestLimits {
    HlsIngestLimits {
        max_playlist_bytes: 256,
        max_segment_bytes: 1_024,
        total_buffer_bytes: 1_500,
        ..HlsIngestLimits::default()
    }
}

fn url(server: &Server, key: &str, path: &str) -> String {
    format!("{}/{key}/{path}", server.base)
}

async fn put(
    server: &Server,
    key: &str,
    path: &str,
    body: impl Into<reqwest::Body>,
) -> reqwest::Response {
    restream_http::client()
        .put(url(server, key, path))
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn wait_until_unregistered(engine: &MediaEngine) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while engine.input_has_session(PIPELINE_ID, INPUT_ID).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("HLS session unregistered");
}

#[tokio::test]
async fn a_wrong_key_is_refused_before_any_body_byte_is_read() {
    let server = serve(HlsIngestLimits::default()).await;
    // A body that never yields: answering proves it was never awaited.
    let endless = reqwest::Body::wrap_stream(futures_util::stream::pending::<
        Result<Bytes, std::io::Error>,
    >());
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        restream_http::client()
            .put(url(&server, "wrong-key", "index0.ts"))
            .body(endless)
            .send(),
    )
    .await
    .expect("answered without reading the body")
    .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let delete = restream_http::client()
        .delete(url(&server, "wrong-key", "index0.ts"))
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), StatusCode::FORBIDDEN);
    assert!(!server.engine.input_has_session(PIPELINE_ID, INPUT_ID).await);
}

async fn basic_auth(password: &str) -> PushAuth {
    let password = password.to_string();
    PushAuth::Basic {
        username: "encoder".to_string(),
        password_hash: tokio::task::spawn_blocking(move || {
            super::super::auth::hash_password(&password)
        })
        .await
        .unwrap(),
    }
}

#[tokio::test]
async fn hls_push_basic_rejects_before_polling_body_including_delete() {
    use axum::body::Body;
    use axum::http::{Method, Request};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    let _basic_auth = BASIC_PUSH_AUTH_TEST_LOCK.lock().await;
    let (engine, ingest) = test_ingest(HlsIngestLimits::default());
    let password = random_password();
    let bearer = format!("Bearer {password}");
    let (_inputs, catalog) = catalog(basic_auth(&password).await).await;
    let app = crate::api::create_hls_ingest_router(ingest, catalog);
    let mut request_index = 0u8;
    for method in [Method::PUT, Method::POST, Method::DELETE] {
        for authorization in [
            None,
            Some("Basic ZW5jb2Rlcjp3cm9uZw=="),
            Some(bearer.as_str()),
            Some("Basic !!!!"),
            Some("Basic ZW5jb2Rlcg=="),
        ] {
            let polls = Arc::new(AtomicUsize::new(0));
            let observed = polls.clone();
            let body = Body::from_stream(futures_util::stream::poll_fn(move |_| {
                observed.fetch_add(1, Ordering::Relaxed);
                std::task::Poll::Ready(Some(Ok::<_, std::io::Error>(Bytes::from_static(
                    b"must not read",
                ))))
            }));
            request_index += 1;
            let ip = std::net::Ipv4Addr::new(198, 51, 100, request_index);
            let mut request = Request::builder()
                .method(method.clone())
                .uri(format!("/ingest/hls/{STREAM_KEY}/index0.ts"))
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                    std::net::IpAddr::V4(ip),
                    40_000,
                )));
            if let Some(value) = authorization {
                request = request.header("authorization", value);
            }
            let response = app
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(response.headers().contains_key("www-authenticate"));
            assert_eq!(
                polls.load(Ordering::Relaxed),
                0,
                "{method}: unauthorized body polled"
            );
        }
    }
    assert!(!engine.input_has_session(PIPELINE_ID, INPUT_ID).await);
}

#[tokio::test]
async fn hls_push_basic_real_http_accepts_and_observes_replace_clear() {
    let _basic_auth = BASIC_PUSH_AUTH_TEST_LOCK.lock().await;
    let password = random_password();
    let server = serve_with_auth(HlsIngestLimits::default(), basic_auth(&password).await).await;
    let client = restream_http::client();
    for method in [
        reqwest::Method::PUT,
        reqwest::Method::POST,
        reqwest::Method::DELETE,
    ] {
        for attempt in [None, Some("wrong"), Some(password.as_str())] {
            let mut request = client.request(method.clone(), url(&server, STREAM_KEY, "index0.ts"));
            if let Some(attempt) = attempt {
                request = request.basic_auth("encoder", Some(attempt));
            }
            let response = request.body(vec![0x47u8; 188]).send().await.unwrap();
            let expected = if attempt == Some(password.as_str()) {
                if method == reqwest::Method::DELETE {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                }
            } else {
                StatusCode::UNAUTHORIZED
            };
            assert_eq!(response.status(), expected, "{method} request status");
            if expected == StatusCode::ACCEPTED {
                assert!(
                    server.engine.input_has_session(PIPELINE_ID, INPUT_ID).await,
                    "{method}: an authenticated upload reached the ingest session"
                );
            }
        }
    }
    let replacement_password = random_password();
    let replacement = basic_auth(&replacement_password).await;
    server.set_push_auth(replacement).await;
    assert_eq!(
        client
            .delete(url(&server, STREAM_KEY, "index0.ts"))
            .basic_auth("encoder", Some(&password))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .delete(url(&server, STREAM_KEY, "index0.ts"))
            .basic_auth("encoder", Some(&replacement_password))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    server.set_push_auth(PushAuth::None).await;
    assert_eq!(
        client
            .delete(url(&server, STREAM_KEY, "index0.ts"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Clearing the credential restores key-only push, body and all.
    assert_eq!(
        client
            .put(url(&server, STREAM_KEY, "index0.ts"))
            .body(vec![0x47u8; 188])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    assert!(server.engine.input_has_session(PIPELINE_ID, INPUT_ID).await);
    server.engine.cancel_pipeline_input(INPUT_ID).await;
}

#[tokio::test]
async fn hls_push_basic_bounds_headers_and_refuses_ambiguous_authorization() {
    use axum::http::{HeaderMap, HeaderValue};
    let _basic_auth = BASIC_PUSH_AUTH_TEST_LOCK.lock().await;
    let auth = basic_auth(&random_password()).await;
    let oversized = format!("Basic {}", "A".repeat(super::MAX_BASIC_HEADER));
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_str(&oversized).unwrap());
    assert_eq!(
        super::require_push_auth(auth.clone(), &headers)
            .await
            .unwrap_err()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    headers.insert(
        "authorization",
        HeaderValue::from_static("Basic ZW5jb2RlcjpzZWNyZXQ="),
    );
    headers.append(
        "authorization",
        HeaderValue::from_static("Basic ZW5jb2RlcjpzZWNyZXQ="),
    );
    assert_eq!(
        super::require_push_auth(auth, &headers)
            .await
            .unwrap_err()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(
        super::require_push_auth(PushAuth::None, &headers)
            .await
            .is_ok(),
        "unconfigured auth preserves key-only behavior"
    );
}

#[tokio::test]
async fn methods_other_than_put_post_and_delete_are_not_allowed() {
    let server = serve(HlsIngestLimits::default()).await;
    let response = restream_http::client()
        .get(url(&server, STREAM_KEY, "index.m3u8"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], "PUT, POST, DELETE");

    let delete = restream_http::client()
        .delete(url(&server, STREAM_KEY, "index0.ts"))
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), StatusCode::OK);
    assert!(!server.engine.input_has_session(PIPELINE_ID, INPUT_ID).await);
}

#[tokio::test]
async fn bodies_over_their_bound_are_refused_by_length_or_while_streaming() {
    let server = serve(small_limits()).await;
    let declared = put(&server, STREAM_KEY, "index.m3u8", vec![b'#'; 257]).await;
    assert_eq!(declared.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let chunks = futures_util::stream::iter(
        (0..4).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![0x47u8; 400]))),
    );
    let chunked = put(
        &server,
        STREAM_KEY,
        "index0.ts",
        reqwest::Body::wrap_stream(chunks),
    )
    .await;
    assert_eq!(chunked.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!server.engine.input_has_session(PIPELINE_ID, INPUT_ID).await);
}

#[tokio::test]
async fn unsupported_objects_and_paths_are_refused() {
    let server = serve(HlsIngestLimits::default()).await;
    let matroska = put(&server, STREAM_KEY, "index0.mkv", vec![0u8; 8]).await;
    assert_eq!(matroska.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let backslash = put(&server, STREAM_KEY, "a%5Cb.ts", vec![0u8; 8]).await;
    assert_eq!(backslash.status(), StatusCode::BAD_REQUEST);
    let malformed = put(&server, STREAM_KEY, "index.m3u8", "not a playlist").await;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    server.engine.cancel_pipeline_input(INPUT_ID).await;
}

/// One top-level box: a 32-bit size, a type, then `payload_len` zeros.
fn mp4_box(kind: &[u8; 4], payload_len: usize) -> Vec<u8> {
    let size = u32::try_from(payload_len + 8).unwrap();
    let mut bytes = size.to_be_bytes().to_vec();
    bytes.extend_from_slice(kind);
    bytes.resize(payload_len + 8, 0);
    bytes
}

#[tokio::test]
async fn fmp4_objects_are_checked_on_arrival_and_cannot_join_a_ts_stream() {
    let server = serve(HlsIngestLimits {
        max_init_bytes: 64,
        ..HlsIngestLimits::default()
    })
    .await;
    // A box walk that finds no fragment is malformed.
    let not_fmp4 = put(&server, STREAM_KEY, "index0.m4s", mp4_box(b"free", 8)).await;
    assert_eq!(not_fmp4.status(), StatusCode::BAD_REQUEST);
    // An init (a top-level `moov`) over its own bound.
    let oversized = put(&server, STREAM_KEY, "init.mp4", mp4_box(b"moov", 100)).await;
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    // The first accepted media object fixes MPEG-TS; fMP4 cannot join.
    let ts = put(&server, STREAM_KEY, "index0.ts", vec![0x47u8; 188]).await;
    assert_eq!(ts.status(), StatusCode::ACCEPTED);
    let mixed = put(&server, STREAM_KEY, "index1.m4s", mp4_box(b"free", 8)).await;
    assert_eq!(mixed.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    server.engine.cancel_pipeline_input(INPUT_ID).await;
}

/// fMP4 media needs the playlist's `EXT-X-MAP`: under a playlist that names
/// none it is refused on arrival, not held until it ages out.
#[tokio::test]
async fn fmp4_media_under_a_playlist_without_a_map_is_refused() {
    let server = serve(HlsIngestLimits::default()).await;
    let (_, segments) = fmp4_video_objects(1, 2);
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:0.1,\nindex0.m4s\n";
    let applied = put(&server, STREAM_KEY, "index.m3u8", playlist).await;
    assert_eq!(applied.status(), StatusCode::OK);

    let refused = put(&server, STREAM_KEY, "index0.m4s", segments[0].clone()).await;
    assert_eq!(refused.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    server.engine.cancel_pipeline_input(INPUT_ID).await;
}

#[tokio::test]
async fn an_early_segment_is_answered_202_at_once_and_idle_ends_the_session() {
    let server = serve(HlsIngestLimits {
        idle_floor: Duration::from_millis(300),
        ..HlsIngestLimits::default()
    })
    .await;
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        put(&server, STREAM_KEY, "index0.ts", vec![0x47u8; 188]),
    )
    .await
    .expect("a held segment never waits for its playlist");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(server.engine.input_has_session(PIPELINE_ID, INPUT_ID).await);

    wait_until_unregistered(&server.engine).await;
    let restarted = put(&server, STREAM_KEY, "index1.ts", vec![0x47u8; 188]).await;
    assert_eq!(
        restarted.status(),
        StatusCode::ACCEPTED,
        "a later object starts a new session"
    );
    server.engine.cancel_pipeline_input(INPUT_ID).await;
}

#[tokio::test]
async fn an_input_held_by_another_publisher_is_a_conflict() {
    let server = serve(HlsIngestLimits::default()).await;
    let rtmp = server
        .engine
        .try_register_pipeline_input_attempt(PIPELINE_ID, INPUT_ID, STREAM_KEY, "rtmp", true)
        .await
        .expect("RTMP publisher registers");
    let response = put(&server, STREAM_KEY, "index0.ts", vec![0x47u8; 188]).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    rtmp.lease
        .finish(restream_engine::ingest_lease::IngestEnd::Released)
        .await;
}

#[tokio::test]
async fn the_global_buffer_budget_refuses_with_retry_after_then_recovers() {
    let server = serve(small_limits()).await;
    let held = put(&server, STREAM_KEY, "index0.ts", vec![0x47u8; 1_000]).await;
    assert_eq!(held.status(), StatusCode::ACCEPTED);

    let refused = put(&server, STREAM_KEY, "index1.ts", vec![0x47u8; 1_000]).await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "1");

    // Listing index0 publishes it (right after the reply, between objects),
    // which returns its bytes to the budget.
    let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nindex0.ts\n";
    assert_eq!(
        put(&server, STREAM_KEY, "index.m3u8", playlist)
            .await
            .status(),
        StatusCode::OK
    );
    let mut recovered = put(&server, STREAM_KEY, "index1.ts", vec![0x47u8; 1_000]).await;
    for _ in 0..50 {
        if recovered.status() != StatusCode::SERVICE_UNAVAILABLE {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        recovered = put(&server, STREAM_KEY, "index1.ts", vec![0x47u8; 1_000]).await;
    }
    assert_eq!(recovered.status(), StatusCode::ACCEPTED);
    server.engine.cancel_pipeline_input(INPUT_ID).await;
}

#[tokio::test]
async fn a_stalled_body_times_out_with_408_and_returns_its_budget() {
    let server = serve(HlsIngestLimits {
        idle_floor: Duration::from_millis(300),
        total_buffer_bytes: 1_000,
        ..HlsIngestLimits::default()
    })
    .await;
    let stalled = futures_util::stream::once(async {
        Ok::<_, std::io::Error>(Bytes::from(vec![0x47u8; 800]))
    })
    .chain(futures_util::stream::pending());
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        put(
            &server,
            STREAM_KEY,
            "index0.ts",
            reqwest::Body::wrap_stream(stalled),
        ),
    )
    .await
    .expect("a stalled body is answered");
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);

    // The 800 bytes read before the stall are back in the budget.
    let next = put(&server, STREAM_KEY, "index0.ts", vec![0x47u8; 900]).await;
    assert_eq!(next.status(), StatusCode::ACCEPTED);
    server.engine.cancel_pipeline_input(INPUT_ID).await;
}

/// A body that keeps every frame inside the idle floor but crawls still
/// ends at the whole-body deadline (four idle floors before a playlist).
#[tokio::test]
async fn a_trickling_body_hits_the_whole_body_deadline() {
    let server = serve(HlsIngestLimits {
        idle_floor: Duration::from_millis(300),
        ..HlsIngestLimits::default()
    })
    .await;
    let trickle = futures_util::stream::unfold((), |()| async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Some((Ok::<_, std::io::Error>(Bytes::from_static(&[0x47])), ()))
    });
    let started = std::time::Instant::now();
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        put(
            &server,
            STREAM_KEY,
            "index0.ts",
            reqwest::Body::wrap_stream(trickle),
        ),
    )
    .await
    .expect("a trickling body is answered");
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(
        started.elapsed() >= Duration::from_millis(1_100),
        "answered after {:?}, before the 1.2 s body deadline",
        started.elapsed()
    );
}

async fn rate_limited_hls_router(
    auth: PushAuth,
    failure_limit: i64,
) -> (
    axum::Router,
    Arc<restream_engine::security::IngestSecurityService>,
) {
    use restream_domain::domain::ingest_security::IngestSecurityConfig;

    let pool = db::create_pool("sqlite::memory:").await.unwrap();
    db::setup_database_schema(&pool).await.unwrap();
    db::create_pipeline(&pool, PIPELINE_ID, "HLS", "unused-primary", None, None)
        .await
        .unwrap();
    db::create_pipeline_input(
        &pool,
        INPUT_ID,
        PIPELINE_ID,
        "Publisher",
        STREAM_KEY,
        &source_with_auth(auth),
    )
    .await
    .unwrap();
    let catalog = CatalogAuth::new(DeadlineDb::api(pool));
    catalog.load().await.unwrap();
    let security = Arc::new(restream_engine::security::IngestSecurityService::new(
        IngestSecurityConfig {
            failure_limit,
            failure_window_ms: 60_000,
            ban_ms: 60_000,
            tracked_ip_limit: 100,
        },
    ));
    let access = Arc::new(
        crate::application::catalog_auth::CatalogIngestAuthenticator::new(
            catalog.clone(),
            security.clone(),
        ),
    );
    let ingest = HlsIngest::new(
        Arc::new(MediaEngine::new()),
        access,
        security.clone(),
        HlsIngestLimits::default(),
        restream_engine::hls_pull::spawn,
    );
    let app = crate::api::create_hls_ingest_router(ingest, catalog);
    (app, security)
}

fn hls_delete_request(
    ip: &str,
    authorization: Option<&str>,
) -> axum::http::Request<axum::body::Body> {
    let mut builder = axum::http::Request::builder()
        .method("DELETE")
        .uri(format!("/ingest/hls/{STREAM_KEY}/index0.ts"))
        .extension(axum::extract::ConnectInfo(std::net::SocketAddr::new(
            ip.parse().unwrap(),
            40_000,
        )));
    if let Some(value) = authorization {
        builder = builder.header("authorization", value);
    }
    builder.body(axum::body::Body::empty()).unwrap()
}

fn hls_publish_failures(
    security: &restream_engine::security::IngestSecurityService,
    ip: &str,
) -> usize {
    security
        .snapshots()
        .into_iter()
        .find(|snapshot| snapshot.scope == "hls-publish" && snapshot.ip == ip)
        .map_or(0, |snapshot| snapshot.failure_count)
}

#[tokio::test]
async fn hls_push_basic_failures_count_until_both_factors_pass_and_ban() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use tower::ServiceExt as _;

    let _basic_auth = BASIC_PUSH_AUTH_TEST_LOCK.lock().await;
    let password = random_password();
    let (app, security) = rate_limited_hls_router(basic_auth(&password).await, 3).await;
    let ip = "198.51.100.23";
    let wrong = format!("Basic {}", STANDARD.encode("encoder:wrong"));
    let good = format!("Basic {}", STANDARD.encode(format!("encoder:{password}")));

    let first = app
        .clone()
        .oneshot(hls_delete_request(ip, Some(&wrong)))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(hls_publish_failures(&security, ip), 1);

    // The valid stream key must not clear the failure count before the
    // missing Basic credential is checked.
    let missing = app
        .clone()
        .oneshot(hls_delete_request(ip, None))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(hls_publish_failures(&security, ip), 2);

    // Both factors pass: the failure state clears.
    let accepted = app
        .clone()
        .oneshot(hls_delete_request(ip, Some(&good)))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(hls_publish_failures(&security, ip), 0);

    for expected in [
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
    ] {
        let response = app
            .clone()
            .oneshot(hls_delete_request(ip, Some(&wrong)))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert_eq!(hls_publish_failures(&security, ip), 3);

    let banned = app
        .oneshot(hls_delete_request(ip, Some(&good)))
        .await
        .unwrap();
    assert_eq!(
        banned.status(),
        StatusCode::FORBIDDEN,
        "the ban holds even for valid credentials until it expires"
    );
}

#[tokio::test]
async fn hls_push_basic_failures_count_from_loopback_proxy() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use tower::ServiceExt as _;

    let _basic_auth = BASIC_PUSH_AUTH_TEST_LOCK.lock().await;
    let password = random_password();
    let (app, security) = rate_limited_hls_router(basic_auth(&password).await, 2).await;
    let ip = "127.0.0.1";
    let wrong = format!("Basic {}", STANDARD.encode("encoder:wrong"));
    let good = format!("Basic {}", STANDARD.encode(format!("encoder:{password}")));

    let first = app
        .clone()
        .oneshot(hls_delete_request(ip, Some(&wrong)))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(hls_publish_failures(&security, ip), 1);

    let second = app
        .clone()
        .oneshot(hls_delete_request(ip, Some(&wrong)))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::FORBIDDEN);
    assert_eq!(hls_publish_failures(&security, ip), 2);

    let banned = app
        .oneshot(hls_delete_request(ip, Some(&good)))
        .await
        .unwrap();
    assert_eq!(
        banned.status(),
        StatusCode::FORBIDDEN,
        "a loopback TLS proxy cannot bypass the HLS publish ban"
    );
}
