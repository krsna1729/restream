//! Process, listener, file-ingest, recording, and shutdown resources.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::engine::MediaEngine;
use crate::ingest_registry::IngestRegistration;
use crate::snapshots::ListenerSocketStats;
use restream_sync::RingBuffer;

/// Listener supervised by the application runtime.
#[derive(Clone, Copy)]
pub enum IngestListener {
    Rtmp,
    Srt,
    Moq,
}

struct RunningRtmpOwners<'a>(&'a std::sync::atomic::AtomicU64);

impl Drop for RunningRtmpOwners<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

impl MediaEngine {
    pub fn listener_stats_handle(&self) -> Arc<ListenerSocketStats> {
        self.runtime.listener_stats.clone()
    }

    pub fn bonding_available(&self) -> bool {
        self.runtime
            .listener_stats
            .bonding_available
            .load(Ordering::Relaxed)
    }

    /// Current RTMP and SRT ingress owner counts.
    pub fn ingress_owner_counts(&self) -> (usize, usize) {
        let rtmp = self
            .runtime
            .rtmp_listener_stats
            .owners
            .load(Ordering::Relaxed) as usize;
        let srt = self
            .runtime
            .listener_stats
            .ingress_owner
            .owners
            .load(Ordering::Relaxed) as usize;
        (rtmp, srt)
    }

    pub fn record_listener_restart(&self, listener: IngestListener) {
        let counter = match listener {
            IngestListener::Rtmp => &self.runtime.rtmp_listener_stats.restarts,
            IngestListener::Srt => &self.runtime.listener_stats.restarts,
            IngestListener::Moq => &self.runtime.moq_listener_restarts,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn rtmp_listener_health(&self) -> crate::snapshots::RtmpListenerSnapshot {
        let stats = &self.runtime.rtmp_listener_stats;
        crate::snapshots::RtmpListenerSnapshot {
            accept_errors: stats.rtmp_accept_errors.load(Ordering::Relaxed),
            fd_exhaustion_errors: stats.rtmp_fd_exhaustion_errors.load(Ordering::Relaxed),
            restarts: stats.restarts.load(Ordering::Relaxed),
            ingress_owners: stats.owners.load(Ordering::Relaxed),
        }
    }

    pub fn srt_listener_health(&self) -> crate::snapshots::SrtListenerSnapshot {
        let stats = &self.runtime.listener_stats;
        crate::snapshots::SrtListenerSnapshot {
            bonding_available: stats.bonding_available.load(Ordering::Relaxed),
            restarts: stats.restarts.load(Ordering::Relaxed),
            ingress_owner: stats.ingress_owner.snapshot(),
        }
    }

    pub fn moq_listener_health(&self) -> crate::snapshots::MoqListenerSnapshot {
        crate::snapshots::MoqListenerSnapshot {
            restarts: self.runtime.moq_listener_restarts.load(Ordering::Relaxed),
        }
    }

    /// Report running owners until the listener stops accepting.
    pub(crate) fn publish_rtmp_owners(&self, owners: usize) -> impl Drop + '_ {
        let gauge = &self.runtime.rtmp_listener_stats.owners;
        gauge.store(u64::try_from(owners).unwrap_or(u64::MAX), Ordering::Relaxed);
        RunningRtmpOwners(gauge)
    }

    pub fn record_rtmp_listener_error(&self, accept_failed: bool, fd_exhaustion: bool) {
        let stats = &self.runtime.rtmp_listener_stats;
        if accept_failed {
            stats.rtmp_accept_errors.fetch_add(1, Ordering::Relaxed);
        }
        if fd_exhaustion {
            stats
                .rtmp_fd_exhaustion_errors
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn srt_sender_threads(&self, limit: u64) -> u64 {
        limit.saturating_sub(self.runtime.sender_semaphore.available_permits() as u64)
    }

    pub fn running_os_thread_count(&self) -> u64 {
        restream_sync::lock::lock(&self.runtime.os_threads)
            .iter()
            .filter(|thread| thread.is_running())
            .count() as u64
    }

    pub fn emit_event(&self, event: crate::events::EventKind) {
        self.runtime.event_log.emit(event);
    }

    /// Register an OS thread JoinHandle so it can be joined at shutdown.
    /// Already-finished handles are pruned opportunistically.
    pub fn register_os_thread(&self, handle: std::thread::JoinHandle<()>) {
        let _ = self.register_os_thread_handle(handle);
    }

    /// Register an OS thread and return its joinable entry so a listener can
    /// take and join it before returning; engine shutdown still drains any
    /// entry the listener has not taken yet.
    pub(crate) fn register_os_thread_handle(
        &self,
        handle: std::thread::JoinHandle<()>,
    ) -> Arc<crate::engine_registries::RegisteredOsThread> {
        let registered = Arc::new(crate::engine_registries::RegisteredOsThread::new(handle));
        let mut guards = restream_sync::lock::lock(&self.runtime.os_threads);
        guards.retain(|thread| thread.is_running());
        guards.push(registered.clone());
        registered
    }

    pub(crate) fn remove_os_thread(
        &self,
        registered: &Arc<crate::engine_registries::RegisteredOsThread>,
    ) {
        let mut guards = restream_sync::lock::lock(&self.runtime.os_threads);
        guards.retain(|thread| !Arc::ptr_eq(thread, registered));
    }

    pub fn register_listener_shutdown(&self, shutdown: impl Fn() + Send + Sync + 'static) {
        restream_sync::lock::lock(&self.runtime.listener_shutdowns).push(Box::new(shutdown));
    }

    pub fn shutdown_listeners(&self) {
        let shutdowns: Vec<_> = restream_sync::lock::lock(&self.runtime.listener_shutdowns)
            .drain(..)
            .collect();
        for shutdown in shutdowns {
            shutdown();
        }
    }

    /// Drain all registered OS thread handles for joining at shutdown.
    pub fn drain_os_thread_handles(&self) -> Vec<std::thread::JoinHandle<()>> {
        let registered: Vec<_> = restream_sync::lock::lock(&self.runtime.os_threads)
            .drain(..)
            .collect();
        registered
            .into_iter()
            .filter_map(|thread| thread.take_handle())
            .collect()
    }

    pub async fn get_or_create_diag_semaphore(
        &self,
        pipeline_id: &str,
    ) -> Arc<tokio::sync::Semaphore> {
        let mut map = self.runtime.diag_semaphores.write().await;
        map.entry(pipeline_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone()
    }

    pub async fn stop_file_ingest_child(&self, ingest_id: &str) -> bool {
        let child = self.file_ingests.children.write().await.remove(ingest_id);
        let Some(mut child) = child else {
            return false;
        };
        crate::child_process::reap(&mut child, std::time::Duration::ZERO).await;
        true
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "lock order `children` -> `active` (module docs of `engine_registries`): `children` is held through the `active` update so a stop or reap, which must take `children` to remove the child, clears `active` only after it"
    )]
    pub async fn is_file_ingest_running(&self, id: &str) -> bool {
        let mut children = self.file_ingests.children.write().await;
        match children.get_mut(id).map(tokio::process::Child::try_wait) {
            Some(Ok(None)) => {
                self.file_ingests
                    .active
                    .write()
                    .await
                    .insert(id.to_string());
                true
            }
            Some(_) => {
                children.remove(id);
                self.file_ingests.active.write().await.remove(id);
                false
            }
            None => self.file_ingests.active.read().await.contains(id),
        }
    }

    pub async fn reap_file_ingests(&self) {
        let stopped = {
            let mut children = self.file_ingests.children.write().await;
            let mut stopped = Vec::new();
            children.retain(|id, child| match child.try_wait() {
                Ok(None) => true,
                _ => {
                    info!("File ingest child process {} has exited/stopped", id);
                    stopped.push(id.clone());
                    false
                }
            });
            stopped
        };

        if !stopped.is_empty() {
            let mut active = self.file_ingests.active.write().await;
            for id in stopped {
                active.remove(&id);
            }
        }
    }

    pub async fn mark_file_ingest_running(&self, id: &str) {
        self.file_ingests
            .active
            .write()
            .await
            .insert(id.to_string());
    }

    pub async fn clear_file_ingest_running(&self, id: &str) {
        self.file_ingests.active.write().await.remove(id);
        self.file_ingests.positions.write().await.remove(id);
    }

    /// Records which item of its playlist a file ingest is playing.
    pub async fn set_file_ingest_position(&self, id: &str, index: usize) {
        self.file_ingests
            .positions
            .write()
            .await
            .insert(id.to_string(), index);
    }

    /// The item a running file ingest is playing.
    pub async fn file_ingest_position(&self, id: &str) -> Option<usize> {
        self.file_ingests.positions.read().await.get(id).copied()
    }

    /// Registers a recording, or returns `None` if already active; check-and-insert under one lock closes the start/start race.
    pub async fn register_recording(&self, pipeline_id: &str) -> Option<CancellationToken> {
        let mut tokens = self.recordings.cancel_tokens.write().await;
        if tokens.get(pipeline_id).is_some_and(|t| !t.is_cancelled()) {
            return None;
        }
        let token = CancellationToken::new();
        tokens.insert(pipeline_id.to_string(), token.clone());
        Some(token)
    }

    /// Unregister and cancel an active recording for a pipeline.
    pub async fn unregister_recording(&self, pipeline_id: &str) {
        let mut tokens = self.recordings.cancel_tokens.write().await;
        if let Some(token) = tokens.remove(pipeline_id) {
            token.cancel();
        }
    }

    pub async fn is_recording_active(&self, pipeline_id: &str) -> bool {
        let tokens = self.recordings.cancel_tokens.read().await;
        tokens
            .get(pipeline_id)
            .is_some_and(|token| !token.is_cancelled())
    }

    /// Every recording pipeline with its running flag.
    pub async fn recording_activity(&self) -> HashMap<String, bool> {
        self.recordings
            .cancel_tokens
            .read()
            .await
            .iter()
            .map(|(pipeline_id, token)| (pipeline_id.clone(), !token.is_cancelled()))
            .collect()
    }

    /// The pipelines whose recordings are still running.
    pub async fn active_recording_pipelines(&self) -> HashSet<String> {
        self.recordings
            .cancel_tokens
            .read()
            .await
            .iter()
            .filter(|(_, token)| !token.is_cancelled())
            .map(|(pipeline_id, _)| pipeline_id.clone())
            .collect()
    }

    /// Takes this attempt's file-ingest child when it still owns it.
    pub async fn take_file_ingest_child(
        &self,
        ingest_id: &str,
        child_pid: Option<u32>,
    ) -> Option<tokio::process::Child> {
        let mut children = self.file_ingests.children.write().await;
        if child_pid.is_some()
            && children
                .get(ingest_id)
                .is_some_and(|child| child.id() == child_pid)
        {
            children.remove(ingest_id)
        } else {
            None
        }
    }

    /// Clears one attempt's file-ingest state, unless a newer attempt holds
    /// its input. A replacement registration needs `sessions.write()`, so the
    /// `sessions` guard is held through the removal and a newer generation
    /// cannot be cleared. `children` is not held here: its order is
    /// `children` -> `active`.
    pub async fn clear_file_ingest_if_current(
        &self,
        ingest_id: &str,
        pipeline_id: &str,
        registration: &IngestRegistration,
    ) {
        self.ingests
            .with_input_session_locked(&registration.input_id, async |session| {
                if session.is_none_or(|session| {
                    session.pipeline_id == pipeline_id
                        && session.attempt_id == registration.attempt_id
                }) {
                    self.file_ingests.active.write().await.remove(ingest_id);
                    self.file_ingests.positions.write().await.remove(ingest_id);
                }
            })
            .await;
    }

    /// Registers one attempt's running file-ingest child, unless a newer
    /// attempt holds its input; the child comes back then.
    pub async fn register_file_ingest_child_if_current(
        &self,
        ingest_id: &str,
        registration: &IngestRegistration,
        child: tokio::process::Child,
    ) -> Result<(), tokio::process::Child> {
        self.ingests
            .with_input_session_locked(&registration.input_id, async |session| {
                if session.is_none_or(|session| session.attempt_id != registration.attempt_id) {
                    return Err(child);
                }
                self.file_ingests
                    .children
                    .write()
                    .await
                    .insert(ingest_id.to_string(), child);
                Ok(())
            })
            .await
    }

    /// Registers a pipeline's stream checks, or returns `None` if they run
    /// already; check-and-insert under one lock, as for recordings.
    pub fn register_stream_qa(
        &self,
        pipeline_id: &str,
    ) -> Option<(
        CancellationToken,
        Arc<std::sync::Mutex<crate::stream_qa::StreamQa>>,
    )> {
        let mut entries = restream_sync::lock::lock(&self.stream_qa.entries);
        if entries
            .get(pipeline_id)
            .is_some_and(|entry| !entry.cancel.is_cancelled())
        {
            return None;
        }
        let entry = crate::engine_registries::StreamQaEntry {
            cancel: CancellationToken::new(),
            findings: Arc::default(),
        };
        let handles = (entry.cancel.clone(), entry.findings.clone());
        entries.insert(pipeline_id.to_string(), entry);
        Some(handles)
    }

    /// Stops a pipeline's stream checks.
    pub fn unregister_stream_qa(&self, pipeline_id: &str) {
        if let Some(entry) = restream_sync::lock::lock(&self.stream_qa.entries).remove(pipeline_id)
        {
            entry.cancel.cancel();
        }
    }

    /// Runs a pipeline's stream checks until `cancel`, over this engine's
    /// ingests (`stream_qa::runner::run`).
    pub async fn run_stream_qa(
        &self,
        pipeline_id: String,
        ring: Arc<RingBuffer>,
        findings: Arc<std::sync::Mutex<crate::stream_qa::StreamQa>>,
        cancel: CancellationToken,
    ) {
        crate::stream_qa::runner::run(self.ingests.clone(), pipeline_id, ring, findings, cancel)
            .await;
    }

    /// Drops the entry a finished sampler left, unless a newer one replaced
    /// it (a stop and a start raced the thread's exit).
    pub fn release_stream_qa(
        &self,
        pipeline_id: &str,
        findings: &Arc<std::sync::Mutex<crate::stream_qa::StreamQa>>,
    ) {
        let mut entries = restream_sync::lock::lock(&self.stream_qa.entries);
        if entries
            .get(pipeline_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.findings, findings))
        {
            entries.remove(pipeline_id);
        }
    }

    pub fn is_stream_qa_active(&self, pipeline_id: &str) -> bool {
        restream_sync::lock::lock(&self.stream_qa.entries)
            .get(pipeline_id)
            .is_some_and(|entry| !entry.cancel.is_cancelled())
    }

    /// The latest findings of a pipeline's running checks.
    pub fn stream_qa(&self, pipeline_id: &str) -> Option<crate::stream_qa::StreamQa> {
        let entries = restream_sync::lock::lock(&self.stream_qa.entries);
        let entry = entries.get(pipeline_id)?;
        Some(restream_sync::lock::lock(&entry.findings).clone())
    }

    pub async fn cancel_all_active_tasks(&self) {
        {
            let egresses = self.egresses.cancel_tokens.read().await;
            for token in egresses.values() {
                token.cancel();
            }
        }
        self.ingests.cancel_all_attempts().await;
        {
            let recordings = self.recordings.cancel_tokens.read().await;
            for token in recordings.values() {
                token.cancel();
            }
        }
        for entry in restream_sync::lock::lock(&self.stream_qa.entries).values() {
            entry.cancel.cancel();
        }
        self.shutdown_all_srt_fabric_runtimes().await;
        self.shutdown_all_rtmp_fabric_runtimes().await;
        self.shutdown_all_sink_fabric_runtimes().await;
        self.shutdown_all_pipeline_fabric_runtimes().await;
        self.shutdown_all_hls_put_fabric_runtimes().await;
        self.shutdown_all_moq_fabric_runtimes().await;
    }
}
