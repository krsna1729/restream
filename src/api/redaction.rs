//! Role-dependent response redaction for the dashboard API.
//!
//! Several dashboard reads (pipelines, inputs, outputs, file ingests, runtime
//! telemetry and graphs) are intentionally readable by viewers, but carry
//! stream keys or destination/source URLs that grant publish or ingest
//! access. Operators and admins see them; a viewer session, including an
//! operator viewing as a viewer, gets `null` in their place.

use serde_json::Value;

use crate::application::team::Principal;
use restream_domain::domain::role::Role;

/// Whether this session may read stream keys and credential-bearing URLs.
pub(crate) fn reveals_secrets(principal: &Principal) -> bool {
    principal.effective_role() >= Role::Operator
}

/// Hides secret fields from a JSON response unless the session acts with at
/// least the operator role.
pub(crate) fn for_principal(principal: &Principal, mut value: Value) -> Value {
    if !reveals_secrets(principal) {
        redact_secret_fields(&mut value);
    }
    value
}

/// Replaces every secret field nested in `value` with `null`.
pub(crate) fn redact_secret_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_secret_field(key) {
                    *child = Value::Null;
                } else {
                    redact_secret_fields(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_secret_fields(item);
            }
        }
        _ => {}
    }
}

fn is_secret_field(key: &str) -> bool {
    matches!(
        key,
        "streamKey"
            | "stream_key"
            | "ingestUrls"
            | "ingest_urls"
            | "sourceUrl"
            | "source_url"
            | "url"
            | "monitoringUrl"
            | "monitoring_url"
            | "targetUrl"
            | "target_url"
            | "passphrase"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::team::Principal;

    fn principal(role: Role, view_as: Option<Role>) -> Principal {
        Principal {
            user_id: "u".into(),
            username: "member".into(),
            role,
            view_as,
        }
    }

    #[test]
    fn viewers_lose_secret_fields_nested_in_responses() {
        let value = serde_json::json!({
            "streamKey": "sk_secret",
            "ingestUrls": {"rtmp": "rtmp://host/live/sk_secret"},
            "fileIngest": {"streamKey": "sk_secret"},
            "inputs": [{
                "streamKey": "sk_secret",
                "sourceUrl": "srt://origin?streamid=cam&passphrase=secret",
                "ingestUrls": {"srt": "srt://host?streamid=publish:sk_secret"},
                "previewUrl": "/hls/inputs/i/master.m3u8",
            }],
            "srtIngestPolicy": {"mode": "encrypted", "passphrase": "srt-passphrase-secret"},
            "outputs": [{
                "url": "rtmp://dest.example/live/dest_secret",
                "monitoringUrl": "https://youtube.example/watch?v=1",
            }],
            "egresses": [{"targetUrl": "rtmp://dest.example/live/dest_secret"}],
            "explanation": {"url": "rtmp://dest.example/live/dest_secret"},
        });

        let viewer = for_principal(&principal(Role::Viewer, None), value.clone());
        let serialized = viewer.to_string();
        for (index, secret) in [
            "sk_secret",
            "dest_secret",
            "srt-passphrase-secret",
            "passphrase=secret",
            "streamid=cam",
        ]
        .iter()
        .enumerate()
        {
            assert!(
                !serialized.contains(secret),
                "viewer payload leaked secret #{index}"
            );
        }
        assert_eq!(viewer["streamKey"], Value::Null);
        assert_eq!(viewer["ingestUrls"], Value::Null);
        assert_eq!(viewer["fileIngest"]["streamKey"], Value::Null);
        assert_eq!(viewer["inputs"][0]["streamKey"], Value::Null);
        assert_eq!(viewer["inputs"][0]["sourceUrl"], Value::Null);
        assert_eq!(viewer["inputs"][0]["ingestUrls"], Value::Null);
        assert_eq!(
            viewer["inputs"][0]["previewUrl"], "/hls/inputs/i/master.m3u8",
            "non-secret fields stay readable"
        );
        assert_eq!(viewer["srtIngestPolicy"]["passphrase"], Value::Null);
        assert_eq!(viewer["outputs"][0]["url"], Value::Null);
        assert_eq!(viewer["outputs"][0]["monitoringUrl"], Value::Null);
        assert_eq!(viewer["egresses"][0]["targetUrl"], Value::Null);
        assert_eq!(viewer["explanation"]["url"], Value::Null);

        let viewing_as_viewer = for_principal(
            &principal(Role::Operator, Some(Role::Viewer)),
            value.clone(),
        );
        assert_eq!(viewing_as_viewer["streamKey"], Value::Null);

        let operator = for_principal(&principal(Role::Operator, None), value.clone());
        assert_eq!(operator, value);
    }
}

#[cfg(test)]
mod route_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use serde_json::Value;
    use tower::ServiceExt as _;

    use crate::api::create_router;
    use crate::api::state::{AppState, hash_session_token};
    use crate::db;
    use crate::infrastructure::service_wiring::ControlPlane;
    use restream_domain::domain::output_spec::OutputConfig;
    use restream_domain::domain::pipeline_input::{PipelineInputSource, PipelineInputSourceKind};
    use restream_domain::domain::role::Role;
    use restream_domain::domain::state::DesiredOutputState;
    use restream_engine::engine::MediaEngine;
    use restream_engine::security::IngestSecurityService;
    use restream_engine::srt::SrtIngestPolicyStore;

    const PIPELINE_SECRET: &str = "sk_pipeline_secret";
    const PULL_SECRET: &str = "sk_pull_secret";
    const ORIGIN_TOKEN: &str = "origin-token-secret";
    const DEST_SECRET: &str = "dest-secret-key";
    const MONITOR_SECRET: &str = "monitor-secret";
    const ADMIN: &str = "admin-token";
    const OPERATOR: &str = "operator-token";
    const VIEWER: &str = "viewer-token";

    async fn routed_state() -> (Arc<AppState>, axum::Router) {
        let pool = db::create_pool("sqlite::memory:").await.unwrap();
        db::setup_database_schema(&pool).await.unwrap();
        db::create_pipeline(
            &pool,
            "pipe-redact",
            "Secret pipeline",
            PIPELINE_SECRET,
            None,
            None,
        )
        .await
        .unwrap();
        let pull = PipelineInputSource {
            kind: PipelineInputSourceKind::HlsPull,
            url: Some(format!(
                "https://origin.example/master.m3u8?token={ORIGIN_TOKEN}"
            )),
            ..PipelineInputSource::keyed()
        };
        db::create_pipeline_input(
            &pool,
            "input-pull",
            "pipe-redact",
            "Pull backup",
            PULL_SECRET,
            &pull,
        )
        .await
        .unwrap();
        let dest_url = format!("https://dest.example/live/{DEST_SECRET}");
        let monitor_url = format!("https://watch.example/{MONITOR_SECRET}");
        db::create_output(
            &pool,
            "out-redact",
            "pipe-redact",
            "Destination",
            &dest_url,
            Some(&monitor_url),
            DesiredOutputState::Stopped,
            &OutputConfig::source(),
        )
        .await
        .unwrap();
        db::create_ingest(
            &pool,
            "ingest-redact",
            "clip.mp4",
            PIPELINE_SECRET,
            false,
            "00:00:00",
            false,
            2,
        )
        .await
        .unwrap();

        let now = jiff::Timestamp::now().as_millisecond();
        for (id, username, role) in [
            ("u-operator", "ops", Role::Operator),
            ("u-viewer", "watch", Role::Viewer),
        ] {
            db::team_repo::insert_user(
                &pool,
                id,
                username,
                role.as_str(),
                now,
                "unused-login-hash",
            )
            .await
            .unwrap();
        }
        let mut hashes = HashSet::new();
        for (token, user_id) in [
            (ADMIN, None),
            (OPERATOR, Some("u-operator")),
            (VIEWER, Some("u-viewer")),
        ] {
            let hash = hash_session_token(token);
            db::create_session(&pool, &hash, now).await.unwrap();
            if let Some(user_id) = user_id {
                db::team_repo::set_session_principal(&pool, &hash, Some(user_id), None)
                    .await
                    .unwrap();
            }
            hashes.insert(hash);
        }

        let security = Arc::new(IngestSecurityService::new(
            restream_domain::domain::ingest_security::DEFAULT_INGEST_SECURITY_CONFIG,
        ));
        let state = Arc::new(AppState::test_new(
            ControlPlane::on_pool(&pool).services,
            security,
            Arc::new(SrtIngestPolicyStore::new(
                restream_domain::domain::srt_ingest::SrtGlobalIngestConfig::default(),
                &[],
            )),
            Arc::new(tokio::sync::RwLock::new(hashes)),
            Arc::new(MediaEngine::new()),
            tokio::sync::broadcast::channel(8).0,
        ));
        let app = create_router(state.clone());
        (state, app)
    }

    fn request(method: &str, uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::COOKIE, format!("session={token}"))
            .body(Body::empty())
            .unwrap()
    }

    async fn get_json(app: &axum::Router, uri: &str, token: &str) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(request("GET", uri, token))
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn assert_no_secrets(value: &Value) {
        let text = value.to_string();
        for (index, secret) in [
            PIPELINE_SECRET,
            PULL_SECRET,
            ORIGIN_TOKEN,
            DEST_SECRET,
            MONITOR_SECRET,
        ]
        .iter()
        .enumerate()
        {
            assert!(
                !text.contains(secret),
                "viewer response leaked secret #{index}"
            );
        }
    }

    #[tokio::test]
    async fn viewer_reads_redact_stream_keys_and_credential_urls() {
        let (_state, app) = routed_state().await;

        let (status, pipelines) = get_json(&app, "/api/v1/pipelines", VIEWER).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&pipelines);
        assert!(pipelines["pipelines"][0]["streamKey"].is_null());
        assert!(pipelines["pipelines"][0]["ingestUrls"].is_null());

        let (status, detail) = get_json(&app, "/api/v1/pipelines/pipe-redact", VIEWER).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&detail);
        assert!(detail["pipeline"]["streamKey"].is_null());
        assert!(detail["pipeline"]["ingestUrls"].is_null());
        assert!(detail["outputs"][0]["url"].is_null());
        assert!(detail["outputs"][0]["monitoringUrl"].is_null());

        let (status, inputs) = get_json(&app, "/api/v1/pipelines/pipe-redact/inputs", VIEWER).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&inputs);
        for input in inputs["inputs"].as_array().unwrap() {
            assert!(input["streamKey"].is_null());
            assert!(input["sourceUrl"].is_null());
            assert!(input["ingestUrls"].is_null());
        }

        let (status, file_ingest) =
            get_json(&app, "/api/v1/pipelines/pipe-redact/file-ingest", VIEWER).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&file_ingest);
        assert!(file_ingest["streamKey"].is_null());

        let (status, ingests) = get_json(&app, "/api/v1/ingests", VIEWER).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&ingests);
        assert!(ingests[0]["streamKey"].is_null());

        let (status, runtime) = get_json(&app, "/api/v1/state", VIEWER).await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&runtime);
        for input in runtime["inputs"].as_array().unwrap() {
            assert!(input["streamKey"].is_null());
            assert!(input["sourceUrl"].is_null());
            assert!(input["ingestUrls"].is_null());
        }

        for uri in [
            "/api/v1/pipelines/pipe-redact/graph",
            "/api/v1/pipelines/pipe-redact/telemetry",
            "/api/v1/engine/telemetry",
        ] {
            let (status, view) = get_json(&app, uri, VIEWER).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_no_secrets(&view);
        }
    }

    #[tokio::test]
    async fn operators_still_read_secrets_while_only_admins_delete_outputs() {
        let (_state, app) = routed_state().await;

        let (status, inputs) =
            get_json(&app, "/api/v1/pipelines/pipe-redact/inputs", OPERATOR).await;
        assert_eq!(status, StatusCode::OK);
        let text = inputs.to_string();
        assert!(text.contains(PIPELINE_SECRET));
        assert!(text.contains(ORIGIN_TOKEN));

        let denied = app
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/pipelines/pipe-redact/outputs/out-redact",
                OPERATOR,
            ))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        let allowed = app
            .oneshot(request(
                "DELETE",
                "/api/v1/pipelines/pipe-redact/outputs/out-redact",
                ADMIN,
            ))
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
    }
}
