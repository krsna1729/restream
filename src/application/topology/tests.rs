use super::*;
use restream_domain::domain::output_spec::OutputConfig;
use restream_domain::domain::state::DesiredOutputState;
use sqlx::SqlitePool;

async fn pool() -> SqlitePool {
    let pool = crate::db::create_pool("sqlite::memory:").await.unwrap();
    crate::db::setup_database_schema(&pool).await.unwrap();
    pool
}

fn db(pool: &SqlitePool) -> DeadlineDb {
    DeadlineDb::new(pool.clone(), crate::db::SHARED_LOOP_DEADLINE)
}

async fn outputs(pool: &SqlitePool) -> Vec<Output> {
    crate::db::list_outputs(pool)
        .await
        .unwrap()
        .into_iter()
        .map(crate::application::outputs::from_record)
        .collect()
}

async fn create_output(pool: &SqlitePool, id: &str, pipeline_id: &str) {
    crate::db::create_output(
        pool,
        id,
        pipeline_id,
        id,
        "rtmp://dest.example/live/k",
        None,
        DesiredOutputState::Running,
        &OutputConfig::source(),
    )
    .await
    .unwrap();
}

fn forwarded_input(engine: &MediaEngine, pipeline_id: &str) -> Option<String> {
    engine
        .ingests
        .active
        .try_read()
        .unwrap()
        .get(pipeline_id)
        .map(|ingest| ingest.input_id.clone())
}

/// One pull input's rows: an enabled input starts a pull task, disabling it
/// stops the task, re-enabling starts a fresh one, and a pass that changes
/// nothing starts nothing at all.
#[tokio::test]
async fn pull_inputs_follow_their_rows_across_passes() {
    let pool = pool().await;
    crate::db::create_pipeline(&pool, "pipe", "P", "key-p", None, None)
        .await
        .unwrap();
    let (_engine, ingest) = restream_engine::hls_ingest::test_support::test_ingest(
        restream_engine::hls_ingest::HlsIngestLimits::default(),
    );
    // A listener that accepts and never answers, so the pull task parks in
    // its first request; a closed port would log a warning on every backoff.
    let (origin, stalled) = restream_engine::hls_ingest::test_support::stalled_origin();
    let pull = |url: String| restream_domain::domain::pipeline_input::PipelineInputSource {
        kind: restream_domain::domain::pipeline_input::PipelineInputSourceKind::HlsPull,
        url: Some(url),
        variant_rule: restream_domain::domain::pipeline_input::VariantRule::HighestBandwidth,
        auth: restream_domain::domain::pipeline_input::PullAuth::None,
        push_auth: restream_domain::domain::pipeline_input::PushAuth::None,
    };
    let first_url = format!("http://{origin}/master.m3u8");
    crate::db::create_pipeline_input(
        &pool,
        "in-pull",
        "pipe",
        "pull",
        "key-pull",
        &pull(first_url.clone()),
    )
    .await
    .unwrap();
    crate::db::create_pipeline_input(
        &pool,
        "in-keyed",
        "pipe",
        "keyed",
        "key-keyed",
        &restream_domain::domain::pipeline_input::PipelineInputSource::keyed(),
    )
    .await
    .unwrap();

    assert_eq!(
        converge_pull_inputs(&db(&pool), &ingest).await.unwrap(),
        ["in-pull".to_string()],
        "only the pull input pulls, and the pass reports what it started"
    );
    assert_eq!(
        ingest.pull_input_ids(),
        ["in-pull".to_string()].into_iter().collect()
    );

    assert!(
        converge_pull_inputs(&db(&pool), &ingest)
            .await
            .unwrap()
            .is_empty(),
        "a pass that changes nothing starts nothing: the running task is left alone"
    );
    assert!(ingest.pull_input_ids().contains("in-pull"));

    crate::db::update_pipeline_input(&pool, "pipe", "in-pull", "pull", false, &pull(first_url))
        .await
        .unwrap();
    converge_pull_inputs(&db(&pool), &ingest).await.unwrap();
    assert!(
        ingest.pull_input_ids().is_empty(),
        "a disabled input stops pulling"
    );
    assert!(
        converge_pull_inputs(&db(&pool), &ingest)
            .await
            .unwrap()
            .is_empty(),
        "a disabled input is not started again"
    );

    crate::db::update_pipeline_input(
        &pool,
        "pipe",
        "in-pull",
        "pull",
        true,
        &pull(format!("http://{origin}/other.m3u8")),
    )
    .await
    .unwrap();
    assert_eq!(
        converge_pull_inputs(&db(&pool), &ingest).await.unwrap(),
        ["in-pull".to_string()],
        "an edited row pulls again"
    );
    assert!(ingest.pull_input_ids().contains("in-pull"));
    ingest.cancel_all_pulls();
    stalled.abort();
}

/// A deleted input's key state is released by the pass; a live input's is not.
#[tokio::test]
async fn a_deleted_inputs_key_state_is_released() {
    let pool = pool().await;
    crate::db::create_pipeline(&pool, "pipe", "P", "key-p", None, None)
        .await
        .unwrap();
    let (_engine, ingest) = restream_engine::hls_ingest::test_support::test_ingest(
        restream_engine::hls_ingest::HlsIngestLimits::default(),
    );
    for input_id in ["in-live", "in-gone"] {
        crate::db::create_pipeline_input(
            &pool,
            input_id,
            "pipe",
            input_id,
            &format!("key-{input_id}"),
            &restream_domain::domain::pipeline_input::PipelineInputSource::keyed(),
        )
        .await
        .unwrap();
        ingest.seed_applied_init_for_tests(input_id);
    }

    crate::db::delete_pipeline_input(&pool, "pipe", "in-gone")
        .await
        .unwrap();
    assert_eq!(
        converge_ingest_key_state(&db(&pool), &ingest)
            .await
            .unwrap(),
        vec!["in-gone".to_string()],
        "only the deleted input's key state is released"
    );
    assert_eq!(
        ingest.keyed_input_ids(),
        HashSet::from(["in-live".to_string()]),
        "a live input keeps the init its encoder may resume with"
    );
    assert!(
        converge_ingest_key_state(&db(&pool), &ingest)
            .await
            .unwrap()
            .is_empty(),
        "a second pass releases nothing"
    );
}

#[tokio::test]
async fn a_deleted_output_loses_its_egress_and_its_sibling_keeps_running() {
    let pool = pool().await;
    let engine = MediaEngine::new();
    crate::db::create_pipeline(&pool, "pipe", "P", "key-p", None, None)
        .await
        .unwrap();
    create_output(&pool, "out-deleted", "pipe").await;
    create_output(&pool, "out-kept", "pipe").await;
    create_output(&pool, "out-retry-deleted", "pipe").await;
    let deleted = engine
        .register_egress("out-deleted", "pipe", "rtmp://a")
        .await;
    let kept = engine.register_egress("out-kept", "pipe", "rtmp://b").await;
    engine
        .update_egress_retry_state("out-retry-deleted", 2, 5_000, 4_000)
        .await;

    assert!(
        crate::db::delete_output(&pool, "pipe", "out-deleted")
            .await
            .unwrap()
    );
    assert!(
        crate::db::delete_output(&pool, "pipe", "out-retry-deleted")
            .await
            .unwrap()
    );
    converge_topology(&db(&pool), &engine, &outputs(&pool).await).await;

    assert!(deleted.is_cancelled());
    assert!(!kept.is_cancelled());
    assert_eq!(
        engine.registered_egress_output_ids().await,
        vec!["out-kept".to_string()]
    );
    assert!(
        engine.recent_egress_outcome("out-deleted").await.is_none(),
        "a deleted output must not leave a settled status behind"
    );
    assert!(
        engine
            .egress_retry_state("out-retry-deleted")
            .await
            .is_none(),
        "a deleted output must not leave retry state behind"
    );
}

#[tokio::test]
async fn a_deleted_pipeline_loses_its_runtime_and_other_pipelines_keep_theirs() {
    let pool = pool().await;
    let engine = Arc::new(MediaEngine::new());
    for (id, key) in [("pipe-gone", "key-gone"), ("pipe-kept", "key-kept")] {
        crate::db::create_pipeline(&pool, id, id, key, None, None)
            .await
            .unwrap();
        let _ = engine.get_or_create_pipeline(id).await;
    }
    create_output(&pool, "out-gone", "pipe-gone").await;
    let egress = engine
        .register_egress("out-gone", "pipe-gone", "rtmp://a")
        .await;
    let gone_ingest = engine
        .try_register_ingest("pipe-gone", "key-gone", "rtmp")
        .await
        .unwrap();
    let kept_ingest = engine
        .try_register_ingest("pipe-kept", "key-kept", "rtmp")
        .await
        .unwrap();
    // An input preview can key a ring; it is not a pipeline.
    let preview = restream_engine::preview_ids::input_hls_preview_resource_id("input-x");
    let _ = engine.get_or_create_pipeline(&preview).await;

    assert!(
        crate::db::delete_pipeline(&pool, "pipe-gone")
            .await
            .unwrap()
    );
    converge_topology(&db(&pool), &engine, &outputs(&pool).await).await;

    assert!(gone_ingest.registration.cancel_token.is_cancelled());
    assert!(egress.is_cancelled(), "the output row cascaded away");
    assert!(
        engine.recent_egress_outcome("out-gone").await.is_none(),
        "a deleted pipeline must not leave settled output records behind"
    );
    assert!(!kept_ingest.registration.cancel_token.is_cancelled());
    assert_eq!(
        engine.runtime_pipeline_ids().await,
        HashSet::from(["pipe-kept".to_string()])
    );
    assert!(engine.ingests.pipelines.read().await.contains_key(&preview));
}

#[tokio::test]
async fn a_persisted_promotion_switches_the_forwarded_input_on_request() {
    let pool = pool().await;
    let engine = Arc::new(MediaEngine::new());
    let requests = ReconcileRequests::new();
    crate::db::create_pipeline(&pool, "pipe", "P", "key-p", None, None)
        .await
        .unwrap();
    crate::db::create_pipeline_input(
        &pool,
        "input-backup",
        "pipe",
        "Backup",
        "key-b",
        &restream_domain::domain::pipeline_input::PipelineInputSource::keyed(),
    )
    .await
    .unwrap();
    let primary = engine
        .try_register_pipeline_input_attempt("pipe", "input_primary_pipe", "key-p", "rtmp", true)
        .await
        .unwrap();
    let _backup = engine
        .try_register_pipeline_input_attempt("pipe", "input-backup", "key-b", "rtmp", false)
        .await
        .unwrap();

    crate::db::promote_pipeline_input(&pool, "pipe", "input-backup")
        .await
        .unwrap()
        .unwrap();
    apply_requested_selections(&db(&pool), &engine, &requests).await;
    converge_topology(&db(&pool), &engine, &[]).await;
    assert_eq!(
        forwarded_input(&engine, "pipe").as_deref(),
        Some("input_primary_pipe"),
        "selection changes only on request",
    );

    requests.input_selection_changed("pipe");
    apply_requested_selections(&db(&pool), &engine, &requests).await;
    assert_eq!(
        forwarded_input(&engine, "pipe").as_deref(),
        Some("input-backup")
    );
    assert!(
        !primary.registration.cancel_token.is_cancelled(),
        "demoted, not dropped"
    );
}

#[tokio::test]
async fn a_pass_never_demotes_a_stream_key_session_without_a_request() {
    // File ingests and legacy publishers register under the stream key, so
    // the engine's selected id differs from the persisted input row id.
    let pool = pool().await;
    let engine = Arc::new(MediaEngine::new());
    crate::db::create_pipeline(&pool, "pipe", "P", "key-p", None, None)
        .await
        .unwrap();
    let file_ingest = engine
        .try_register_ingest("pipe", "key-p", "file")
        .await
        .unwrap();

    apply_requested_selections(&db(&pool), &engine, &ReconcileRequests::new()).await;
    converge_topology(&db(&pool), &engine, &[]).await;

    assert_eq!(forwarded_input(&engine, "pipe").as_deref(), Some("key-p"));
    assert!(!file_ingest.registration.cancel_token.is_cancelled());
}

#[test]
fn a_wake_makes_exactly_one_pass_due() {
    let requests = ReconcileRequests::new();
    let now = Instant::now();
    assert!(!requests.take_due(now), "idle: no pass");
    requests.wake();
    requests.wake();
    assert!(requests.take_due(now), "wakes coalesce into one pass");
    assert!(!requests.take_due(now));
}

#[test]
fn a_deadline_makes_a_pass_due_only_once_it_is_reached() {
    let requests = ReconcileRequests::new();
    let now = Instant::now();
    let soon = now + std::time::Duration::from_secs(1);
    let later = now + std::time::Duration::from_secs(5);
    requests.wake_at(later);
    requests.wake_at(soon);
    assert_eq!(requests.next_deadline(), Some(soon));
    assert!(!requests.take_due(now));
    assert!(requests.take_due(soon), "a deadline is due at its instant");
    assert_eq!(
        requests.next_deadline(),
        Some(later),
        "later deadlines survive"
    );
    assert!(!requests.take_due(soon));
    assert!(requests.take_due(later + std::time::Duration::from_secs(1)));
    assert_eq!(requests.next_deadline(), None);
}

#[test]
fn repeated_event_drops_replace_only_the_fallback_deadline() {
    let requests = ReconcileRequests::new();
    let first = Instant::now();
    let next = first + Duration::from_secs(1);
    let grace = Duration::from_secs(5);
    let retry = first + Duration::from_secs(3);
    let real_grace_end = first + Duration::from_secs(10);

    requests.wake_after_event_drop(first, grace);
    assert!(requests.take_due(first));
    let obsolete_fallback = requests.next_deadline().unwrap();

    requests.wake_at(retry);
    requests.wake_at(real_grace_end);
    requests.wake_after_event_drop(next, grace);
    assert!(requests.take_due(next));
    assert_eq!(requests.next_deadline(), Some(retry));
    assert!(requests.take_due(retry));
    assert!(!requests.take_due(obsolete_fallback));

    let quiet_fallback = obsolete_fallback + (next - first);
    assert_eq!(requests.next_deadline(), Some(quiet_fallback));
    assert!(
        requests.take_due(quiet_fallback),
        "last loss gets a grace pass"
    );
    assert!(!requests.take_due(quiet_fallback));
    assert_eq!(requests.next_deadline(), Some(real_grace_end));
    assert!(requests.take_due(real_grace_end));
}

#[test]
fn lifecycle_events_request_the_passes_their_effects_need() {
    use restream_engine::events::EventKind;
    let grace = std::time::Duration::from_secs(5);
    let requests = ReconcileRequests::new();
    let before = Instant::now();
    request_pass_for_event(
        &requests,
        &EventKind::IngestDisconnected {
            pipeline_id: "pipe".into(),
            protocol: "rtmp".into(),
        },
        grace,
    );
    assert!(requests.take_due(Instant::now()), "outputs react at once");
    let grace_end = requests
        .next_deadline()
        .expect("a pass when the grace ends");
    assert!(
        grace_end > before + grace,
        "after the grace, not at its edge"
    );
    assert!(grace_end < Instant::now() + grace + std::time::Duration::from_secs(1));

    let requests = ReconcileRequests::new();
    request_pass_for_event(
        &requests,
        &EventKind::EgressStopped {
            pipeline_id: "pipe".into(),
            output_id: "out".into(),
        },
        grace,
    );
    assert!(
        requests.take_due(Instant::now()),
        "an ended egress is retried or swept"
    );

    let requests = ReconcileRequests::new();
    request_pass_for_event(
        &requests,
        &EventKind::IngestProbed {
            pipeline_id: "pipe".into(),
            protocol: "hls".into(),
        },
        grace,
    );
    assert!(
        requests.take_due(Instant::now()),
        "an output held for the probe starts on the next pass"
    );

    let requests = ReconcileRequests::new();
    request_pass_for_event(
        &requests,
        &EventKind::EgressStarted {
            pipeline_id: "pipe".into(),
            output_id: "out".into(),
        },
        grace,
    );
    assert!(
        !requests.take_due(Instant::now()),
        "a start changes nothing to converge"
    );
    assert_eq!(requests.next_deadline(), None);

    // Each error of a still-active egress (every upload retry) must not
    // drive a whole pass; its end does, through EgressStopped.
    request_pass_for_event(
        &requests,
        &EventKind::EgressFailed {
            pipeline_id: "pipe".into(),
            output_id: "out".into(),
            phase: "upload_segment".into(),
            error: "upload failed".into(),
        },
        grace,
    );
    assert!(
        !requests.take_due(Instant::now()),
        "an egress error is not a pass"
    );
}
