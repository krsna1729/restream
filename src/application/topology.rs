//! Runtime convergence for topology mutations.
//!
//! API and agent handlers only persist a change and then call
//! [`ReconcileRequests`]; the reconciler applies it with
//! [`converge_topology`]. A handler never tears down or switches runtime state
//! itself, so the persisted state stays authoritative: a crash or a failed
//! runtime step between the two halves is converged by the next pass, and a
//! restart starts from the same rows.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tracing::{info, warn};

use crate::db::DeadlineDb;
use restream_domain::models::Output;
use restream_engine::engine::MediaEngine;

/// Requests to the reconciler. The output pass runs only when
/// something asked for it: a mutation or engine lifecycle event
/// ([`Self::wake`]), or a deadline that came due ([`Self::wake_at`]: retry
/// backoff, ingest-disconnect grace). A deadline only
/// wakes the pass, which re-reads current state, so a stale deadline costs one
/// pass and can never act on old state.
#[derive(Default)]
pub struct ReconcileRequests {
    wake: Notify,
    dirty: AtomicBool,
    deadlines: Mutex<ReconcileDeadlines>,
    dirty_selections: Mutex<HashSet<String>>,
}

#[derive(Default)]
struct ReconcileDeadlines {
    scheduled: BTreeSet<Instant>,
    event_drop: Option<Instant>,
}

fn ingest_grace_deadline(observed_at: Instant, grace: Duration) -> Instant {
    // The grace check is `elapsed < grace`; pass just after it ends.
    observed_at + grace + Duration::from_millis(10)
}

impl ReconcileRequests {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run an output pass now. A wake sent while a pass runs is kept: the
    /// loop runs one more pass after it.
    pub fn wake(&self) {
        self.dirty.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// Run an output pass at `at` (or right away if it is past).
    pub fn wake_at(&self, at: Instant) {
        restream_sync::lock::lock(&self.deadlines)
            .scheduled
            .insert(at);
        // The loop recomputes its sleep with the new deadline.
        self.wake.notify_one();
    }

    /// A disconnect can change the result now and again when grace ends.
    fn wake_for_ingest_disconnect(&self, grace: Duration) {
        self.wake();
        self.wake_at(ingest_grace_deadline(Instant::now(), grace));
    }

    /// Reread current state now for each observed loss. Keep one fallback
    /// pass after the last loss's grace in case a disconnect was dropped.
    pub(crate) fn wake_after_event_drop(&self, observed_at: Instant, grace: Duration) {
        let deadline = ingest_grace_deadline(observed_at, grace);
        restream_sync::lock::lock(&self.deadlines).event_drop = Some(deadline);
        self.wake();
    }

    /// Whether an output pass is due at `now`: consumes the dirty flag and
    /// every deadline at or before `now`.
    pub fn take_due(&self, now: Instant) -> bool {
        let dirty = self.dirty.swap(false, Ordering::AcqRel);
        let mut deadlines = restream_sync::lock::lock(&self.deadlines);
        let drop_due = deadlines.event_drop.take_if(|at| *at <= now).is_some();
        let before = deadlines.scheduled.len();
        deadlines.scheduled.retain(|at| *at > now);
        dirty || drop_due || deadlines.scheduled.len() != before
    }

    /// The earliest pending deadline.
    pub fn next_deadline(&self) -> Option<Instant> {
        let deadlines = restream_sync::lock::lock(&self.deadlines);
        deadlines
            .scheduled
            .first()
            .copied()
            .into_iter()
            .chain(deadlines.event_drop)
            .min()
    }

    /// The pipeline's persisted input selection changed: the next pass makes
    /// the engine forward the selected input.
    ///
    /// Selection is applied only on request, never by comparing state each
    /// pass: legacy and file-ingest sessions register under their stream key,
    /// not an input row id, so the engine's selected id legitimately differs
    /// from the persisted one while they publish.
    pub fn input_selection_changed(&self, pipeline_id: &str) {
        restream_sync::lock::lock(&self.dirty_selections).insert(pipeline_id.to_string());
        self.wake();
    }

    /// Resolves when a handler asked for a pass.
    pub async fn woken(&self) {
        self.wake.notified().await;
    }

    fn take_dirty_selections(&self) -> HashSet<String> {
        std::mem::take(&mut *restream_sync::lock::lock(&self.dirty_selections))
    }

    fn keep_dirty_selection(&self, pipeline_id: String) {
        restream_sync::lock::lock(&self.dirty_selections).insert(pipeline_id);
    }
}

/// Engine lifecycle events that change what the output pass decides: an
/// ingest arriving or leaving (outputs start or stop; a departure also once
/// its grace ends), an ingest's probe landing (outputs held for it start) and
/// an egress ending (retry it). Stages need no pass: their consumers' leases
/// stop them.
/// `EgressFailed` is not one: it reports each error of a still-active egress
/// (every upload retry), and the egress ending emits `EgressStopped`.
pub fn request_pass_for_event(
    requests: &ReconcileRequests,
    event: &restream_engine::events::EventKind,
    ingest_disconnect_grace: Duration,
) {
    use restream_engine::events::EventKind;
    match event {
        EventKind::IngestDisconnected { .. } => {
            requests.wake_for_ingest_disconnect(ingest_disconnect_grace);
        }
        EventKind::IngestConnected { .. }
        | EventKind::IngestProbed { .. }
        | EventKind::EgressStopped { .. } => requests.wake(),
        _ => {}
    }
}

/// Applies requested input selections from their persisted rows. The
/// reconciler runs this first in a pass, so a manual failover waits only for
/// a pass already in progress. A deleted pipeline has no input rows: no-op.
/// Returns whether every selection was applied; one whose rows could not be
/// read stays requested for the next pass.
pub async fn apply_requested_selections(
    db: &DeadlineDb,
    engine: &MediaEngine,
    requests: &ReconcileRequests,
) -> bool {
    let mut applied = true;
    for pipeline_id in requests.take_dirty_selections() {
        match db
            .read(|pool| crate::db::list_pipeline_inputs(pool, &pipeline_id))
            .await
        {
            Ok(inputs) => {
                if let Some(selected) = inputs.iter().find(|input| input.selected) {
                    engine
                        .select_pipeline_input(&pipeline_id, &selected.id)
                        .await;
                }
            }
            Err(error) => {
                warn!(pipeline_id = %pipeline_id, err = %error, "DB error reading inputs; selection retried next pass");
                requests.keep_dirty_selection(pipeline_id);
                applied = false;
            }
        }
    }
    applied
}

/// Converge runtime with the persisted topology: tear down deleted pipelines
/// and stop egresses whose output row is gone. `outputs` are the rows this
/// reconcile pass read. Returns whether the pipeline rows could be read.
pub async fn converge_topology(db: &DeadlineDb, engine: &MediaEngine, outputs: &[Output]) -> bool {
    // Snapshot runtime before reading rows. Runtime for a pipeline is created
    // only after its row commits, so an id seen here and missing from the rows
    // read below belongs to a deleted pipeline, never to a new one.
    let runtime_pipelines = engine.runtime_pipeline_ids().await;
    let pipelines = match db.read(crate::db::list_pipelines).await {
        Ok(rows) => rows.into_iter().map(|row| row.id).collect::<HashSet<_>>(),
        Err(error) => {
            warn!(err = %error, "DB error reading pipelines; topology not converged this pass");
            return false;
        }
    };
    // Only the reconciler registers egresses, always from its own output rows,
    // so a registration absent from these rows is for a deleted output.
    // Consumers stop before their producers: an egress whose stage the
    // teardown below cancels is then already stopped, not failed with
    // `stage_ended` and counted for a retry.
    let wanted = outputs
        .iter()
        .filter(|output| pipelines.contains(&output.pipeline_id))
        .map(|output| output.id.clone())
        .collect::<HashSet<_>>();
    for output_id in engine.registered_egress_output_ids().await {
        if !wanted.contains(&output_id) {
            engine.unregister_egress(&output_id).await;
            engine.clear_egress_retry_state(&output_id).await;
        }
    }
    // Deleted outputs and pipelines take their settled status with them; a
    // stopped but still configured output keeps it.
    engine.retain_egress_records(&wanted).await;

    for pipeline_id in runtime_pipelines.difference(&pipelines) {
        engine.teardown_pipeline_runtime(pipeline_id).await;
    }
    true
}

/// Release the ingest key state of inputs whose rows are gone.
///
/// A key's state holds the `EXT-X-MAP` init its last session applied, so an
/// encoder that resumes after an idle timeout can publish without re-uploading
/// it. A deleted input has no encoder to resume, and eviction waits for the
/// init to be empty, so without this pass the registry holds up to
/// `max_init_bytes` per deleted fMP4 input until the process restarts.
///
/// Returns the inputs whose key state was released; `None` when the input
/// rows could not be read.
pub async fn converge_ingest_key_state(
    db: &DeadlineDb,
    ingest: &Arc<restream_engine::hls_ingest::HlsIngest>,
) -> Option<Vec<String>> {
    let live: HashSet<String> = match db.read(crate::db::list_pipeline_input_ids).await {
        Ok(ids) => ids,
        Err(error) => {
            warn!(err = %error, "DB error reading inputs; ingest key state not converged this pass");
            return None;
        }
    };
    let mut released = Vec::new();
    for input_id in ingest.keyed_input_ids() {
        if !live.contains(&input_id) {
            ingest.forget_input(&input_id);
            released.push(input_id);
        }
    }
    Some(released)
}

/// Converge HLS pull inputs with their rows: an enabled `hls_pull` input has
/// a running pull task, and every other pull task is stopped.
///
/// The row is the whole instruction, so a pass is one read and a comparison:
/// an input that is disabled, deleted (the cascade takes its row), or whose
/// URL, rendition or credential changed is stopped or replaced, and one that
/// is newly enabled starts. A source that is running is left alone, so a pass
/// costs no work while nothing changes.
///
/// Returns the inputs this pass started or replaced: what a caller logs, and
/// what a test asserts on — a second pass over unchanged rows starts nothing;
/// `None` when the rows could not be read.
///
/// This runs before [`converge_topology`] so a deleted pipeline's pull tasks
/// stop before its runtime is torn down, and a pull task can never recreate
/// the ring of a pipeline that is going away.
pub async fn converge_pull_inputs(
    db: &DeadlineDb,
    ingest: &Arc<restream_engine::hls_ingest::HlsIngest>,
) -> Option<Vec<String>> {
    let pulls = match db.read(crate::db::list_pull_inputs).await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(err = %error, "DB error reading pull inputs; pull inputs not converged this pass");
            return None;
        }
    };
    let wanted = pulls
        .iter()
        .filter(|input| input.enabled && input.source_url.is_some())
        .map(|input| input.id.as_str())
        .collect::<HashSet<_>>();
    stop_stale_pulls(ingest, &wanted).await;

    let mut started = Vec::new();
    for input in pulls
        .iter()
        .filter(|input| wanted.contains(input.id.as_str()))
    {
        if start_pull(ingest, input).await {
            started.push(input.id.clone());
        }
    }
    Some(started)
}

/// Cancels every running pull not wanted, before awaiting any of them: the
/// joins run together, so one stalled origin cannot hold this pass — and
/// with it every other pipeline's topology convergence, which runs after —
/// behind each join in turn.
async fn stop_stale_pulls(ingest: &restream_engine::hls_ingest::HlsIngest, wanted: &HashSet<&str>) {
    let stale: Vec<String> = ingest
        .pull_input_ids()
        .into_iter()
        .filter(|input_id| !wanted.contains(input_id.as_str()))
        .collect();
    for input_id in ingest.cancel_pulls(&stale).await {
        info!(input_id = %input_id, "HLS pull stopped");
    }
}

/// Ensures one input's pull runs; true when this call started it.
async fn start_pull(
    ingest: &Arc<restream_engine::hls_ingest::HlsIngest>,
    input: &restream_domain::domain::pipeline_input::PipelineInput,
) -> bool {
    // Validation requires a URL for a pull input; a row without one is left
    // alone rather than pulled from nowhere.
    let Some(url) = input.source_url.clone() else {
        return false;
    };
    let did_start = ingest
        .ensure_pull(
            restream_engine::hls_pull::PullIdentity {
                pipeline_id: input.pipeline_id.clone(),
                input_id: input.id.clone(),
                stream_key: input.stream_key.clone(),
                selected: input.selected,
            },
            restream_engine::hls_pull::PullSource {
                url,
                variant: input.variant_rule,
                auth: input.source_auth.clone(),
            },
        )
        .await;
    if did_start {
        info!(input_id = %input.id, pipeline_id = %input.pipeline_id, "HLS pull started");
    }
    did_start
}

/// Converge SRT caller inputs with their rows: the SRT server dials every
/// enabled `srt_call` input and hangs up every other call. Like
/// [`converge_pull_inputs`], unchanged rows cost a comparison.
///
/// Returns the inputs whose call this pass started or replaced; `None` when
/// the rows could not be read.
pub async fn converge_srt_call_inputs(
    db: &DeadlineDb,
    engine: &MediaEngine,
) -> Option<Vec<String>> {
    let rows = match db.read(crate::db::list_srt_call_inputs).await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(err = %error, "DB error reading SRT call inputs; calls not converged this pass");
            return None;
        }
    };
    let wanted = rows
        .into_iter()
        .filter(|input| input.enabled)
        .filter_map(|input| {
            Some(restream_srt::calls::SrtCallSpec {
                url: input.source_url?,
                pipeline_id: input.pipeline_id,
                input_id: input.id,
                stream_key: input.stream_key,
                selected: input.selected,
            })
        })
        .collect();
    let started = engine.converge_srt_calls(wanted);
    for input_id in &started {
        info!(input_id = %input_id, "SRT call input (re)dialled");
    }
    Some(started)
}

#[cfg(test)]
mod tests;
