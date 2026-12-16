//! The dedicated MoQ origin owner: one OS thread "moq-origin" runs its own
//! Compio runtime and owns every `!Send` origin object (the route origin,
//! generations, broadcast pumps and track-set watchers). The ingest listener
//! keeps the `!Send` transport sessions on "moq-ingest" and reaches this
//! owner only through a bounded command channel; viewer sessions hold a send
//! `OriginSession` whose shared counter and one-slot retire wake tell the
//! origin when the last viewer left.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use moq_net::server::Handshake;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use super::{Accepted, Origin, OriginGrant, Reject, ViewerCount, ViewerSlots, log_attach_refused};
use crate::engine::MediaEngine;

#[cfg(test)]
static LIVE_ORIGIN_THREADS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
pub(crate) fn live_origin_threads(engine: &MediaEngine) -> usize {
    LIVE_ORIGIN_THREADS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(engine as *const MediaEngine as usize))
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
struct LiveOriginThread {
    engine: usize,
}

#[cfg(test)]
impl LiveOriginThread {
    fn enter(engine: usize) -> Self {
        let mut counts = LIVE_ORIGIN_THREADS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let count = counts.entry(engine).or_insert(0);
        *count = count.saturating_add(1);
        Self { engine }
    }
}

#[cfg(test)]
impl Drop for LiveOriginThread {
    fn drop(&mut self) {
        let mut counts = LIVE_ORIGIN_THREADS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(count) = counts.get_mut(&self.engine) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.engine);
            }
        }
    }
}

thread_local! {
    /// Values whose drop would wake a compio task on another thread (a reply
    /// sender, a command receiver, an origin generation) are held here when
    /// unwinding, then dropped once the panic has been caught. Calling a
    /// compio waker while its current thread is panicking aborts by design.
    static DEFERRED_DROPS: RefCell<Vec<Box<dyn Any>>> = const { RefCell::new(Vec::new()) };
}

/// Defers a cross-thread drop while unwinding; after the panic boundary
/// catches the panic, [`drop_deferred_drops`] drains these values and wakes
/// the peer tasks from a non-panicking state.
struct DeferredOnPanic<T: 'static> {
    inner: Option<T>,
}

impl<T: 'static> DeferredOnPanic<T> {
    fn new(inner: T) -> Self {
        Self { inner: Some(inner) }
    }

    fn into_inner(mut self) -> T {
        self.inner.take().expect("deferred value was already taken")
    }
}

impl<T: 'static> Deref for DeferredOnPanic<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.inner
            .as_ref()
            .expect("deferred value was already taken")
    }
}

impl<T: 'static> Drop for DeferredOnPanic<T> {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(inner) = self.inner.take()
        {
            DEFERRED_DROPS.with(|slot| slot.borrow_mut().push(Box::new(inner)));
        }
    }
}

fn drop_deferred_drops() {
    loop {
        let drops = DEFERRED_DROPS.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
        if drops.is_empty() {
            break;
        }
        drop(drops);
    }
}

/// How long shutdown waits for viewer grants and in-flight attaches to drain
/// before dropping the origin runtime (same bound as the ingest listener).
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(1);

/// One viewer session's attachment to a served generation, safe to move to
/// the transport thread while all origin state stays on the origin thread.
/// Dropping releases its shared viewer count; the last viewer sets the retire
/// flag and wakes the owner over a one-slot channel.
pub(crate) struct OriginSession {
    generation: u64,
    publisher: moq_net::origin::Consumer,
    closed: CancellationToken,
    viewers: Arc<ViewerCount>,
    wake: flume::Sender<()>,
}

impl OriginSession {
    pub(super) fn new(
        generation: u64,
        publisher: moq_net::origin::Consumer,
        closed: CancellationToken,
        viewers: Arc<ViewerCount>,
        wake: flume::Sender<()>,
    ) -> Self {
        Self {
            generation,
            publisher,
            closed,
            viewers,
            wake,
        }
    }
}

impl Drop for OriginSession {
    fn drop(&mut self) {
        if self.viewers.leave() {
            // A full channel already holds a pending wake; the retire flag is
            // set before this non-blocking send, so the owner cannot miss it.
            let _ = self.wake.try_send(());
        }
    }
}

/// The origin thread's handle for the ingest listener and its connection
/// tasks. Admission is synchronous (token verification plus the shared atomic
/// viewer cap); attaching a viewer is an awaited bounded command.
#[derive(Clone)]
pub(crate) struct OriginClient {
    commands: flume::Sender<OriginCommand>,
    closed: CancellationToken,
    admission: super::OriginAdmission,
    #[cfg(test)]
    pub(crate) attached_generation: Arc<std::sync::Mutex<Option<u64>>>,
    #[cfg(test)]
    origin_thread: Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>,
    #[cfg(test)]
    attach_started: Arc<std::sync::atomic::AtomicUsize>,
}

impl OriginClient {
    #[cfg(test)]
    pub(crate) fn slots_in_use(&self) -> usize {
        self.admission.slots_in_use()
    }

    #[cfg(test)]
    pub(crate) fn origin_thread_id(&self) -> Option<std::thread::ThreadId> {
        self.origin_thread.lock().ok().and_then(|thread| *thread)
    }

    #[cfg(test)]
    pub(crate) fn attach_started(&self) -> usize {
        self.attach_started
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) async fn attach_for_test(&self, pipeline_id: &str) -> Result<OriginSession, String> {
        self.attach(pipeline_id).await
    }

    /// Verify a viewer token and take one viewer slot.
    pub(crate) fn admit(
        &self,
        accepted: &Accepted,
        token: Option<&str>,
    ) -> Result<OriginGrant, Reject> {
        self.admission.admit(accepted, token)
    }

    async fn attach(&self, pipeline_id: &str) -> Result<OriginSession, String> {
        #[cfg(test)]
        self.attach_started
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (reply, answer) = tokio::sync::oneshot::channel();
        let closed = self.closed.clone();
        tokio::select! {
            biased;
            () = closed.cancelled() => {
                return Err("MoQ origin is unavailable".to_string());
            }
            sent = self.commands.send_async(OriginCommand::Attach {
                pipeline_id: pipeline_id.to_string(),
                reply,
            }) => {
                sent.map_err(|_| "MoQ origin is unavailable".to_string())?;
            }
        }
        let closed = self.closed.clone();
        tokio::select! {
            biased;
            () = closed.cancelled() => Err("MoQ origin is unavailable".to_string()),
            answer = answer => {
                answer.map_err(|_| "MoQ origin attach was abandoned".to_string())?
            }
        }
    }

    /// Complete the paused handshake publishing the grant's pipeline and drive
    /// the viewer session until it leaves or the generation closes. Never
    /// blocks: the bounded attach and reply wait asynchronously on the
    /// transport's own owner.
    pub(crate) async fn serve<S: moq_net::transport::poll::Session>(
        &self,
        grant: OriginGrant,
        handshake: Handshake<S>,
    ) {
        let pipeline_id = grant.pipeline_id.clone();
        let session = match self.attach(&pipeline_id).await {
            Ok(session) => session,
            Err(reason) => {
                log_attach_refused(&pipeline_id, &reason);
                handshake.close(moq_net::Error::NotFound);
                return;
            }
        };
        let generation = session.generation;
        #[cfg(test)]
        if let Ok(mut record) = self.attached_generation.lock() {
            *record = Some(generation);
        }
        let publisher = session.publisher.clone();
        let closed = session.closed.clone();
        super::serve_generation(&pipeline_id, generation, publisher, closed, handshake).await;
        drop(session);
        drop(grant);
    }
}

enum OriginCommand {
    Attach {
        pipeline_id: String,
        reply: tokio::sync::oneshot::Sender<Result<OriginSession, String>>,
    },
}

impl std::fmt::Debug for OriginCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Attach { pipeline_id, .. } => f
                .debug_struct("Attach")
                .field("pipeline_id", pipeline_id)
                .finish(),
        }
    }
}

/// A started origin OS thread and its listener-side handle.
pub(crate) struct OriginRuntime {
    pub(crate) client: OriginClient,
    pub(crate) thread: std::thread::JoinHandle<()>,
    pub(crate) ended: tokio::sync::oneshot::Receiver<()>,
}

impl OriginRuntime {
    /// Build and start the origin runtime on its own OS thread, waiting until
    /// the owner is ready. The shutdown token is shared with the ingest
    /// listener run, so either thread ending stops the other. A failed start
    /// joins the spawned thread before returning the error.
    pub(crate) async fn start(
        engine: Arc<MediaEngine>,
        max_viewers: usize,
        command_capacity: usize,
        shutdown: CancellationToken,
    ) -> Result<Self, String> {
        let slots = ViewerSlots::new(max_viewers);
        let admission = super::OriginAdmission::from_slots(slots.clone());
        let (commands_tx, commands_rx) = flume::bounded(command_capacity.max(1));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();
        let max_viewers_for_ready = max_viewers;
        let closed = CancellationToken::new();
        let closed_for_worker = closed.clone();
        #[cfg(test)]
        let origin_thread = Arc::new(std::sync::Mutex::new(None));
        #[cfg(test)]
        let origin_thread_for_worker = origin_thread.clone();
        #[cfg(test)]
        let attach_started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let thread = std::thread::Builder::new()
            .name("moq-origin".to_string())
            .spawn(move || {
                let _ended = ended_tx;
                #[cfg(test)]
                let _live = LiveOriginThread::enter(Arc::as_ptr(&engine) as usize);
                #[cfg(test)]
                if let Ok(mut thread) = origin_thread_for_worker.lock() {
                    *thread = Some(std::thread::current().id());
                }
                run_origin_thread(
                    engine,
                    slots,
                    max_viewers_for_ready,
                    commands_rx,
                    shutdown,
                    ready_tx,
                    closed_for_worker,
                );
            })
            .map_err(|error| format!("spawn the MoQ origin thread: {error}"))?;
        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                client: OriginClient {
                    commands: commands_tx,
                    closed,
                    admission,
                    #[cfg(test)]
                    attached_generation: Arc::new(std::sync::Mutex::new(None)),
                    #[cfg(test)]
                    origin_thread,
                    #[cfg(test)]
                    attach_started,
                },
                thread,
                ended: ended_rx,
            }),
            Ok(Err(reason)) => {
                join_thread(thread).await;
                Err(reason)
            }
            Err(_) => {
                join_thread(thread).await;
                Err("the MoQ origin thread exited before starting".to_string())
            }
        }
    }
}

/// Join a stopped MoQ origin thread off the Tokio worker awaiting startup.
async fn join_thread(thread: std::thread::JoinHandle<()>) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = thread.join();
    })
    .await;
}

fn run_origin_thread(
    engine: Arc<MediaEngine>,
    slots: ViewerSlots,
    max_viewers: usize,
    commands: flume::Receiver<OriginCommand>,
    shutdown: CancellationToken,
    ready: tokio::sync::oneshot::Sender<Result<(), String>>,
    closed: CancellationToken,
) {
    let runtime = match compio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let reason = format!("MoQ origin runtime: {error}");
            error!(
                event_class = "lifecycle",
                event_type = "restream.moq.origin.start_failed",
                reason = %reason,
                "MoQ origin failed to start"
            );
            let _ = ready.send(Err(reason));
            closed.cancel();
            return;
        }
    };
    // Thread-entry boundary: a panic outside the per-command boundary (the
    // actor loop, a pump or watcher task, compio's driver) is counted and
    // reported, and ends this thread so its supervisor restarts the listener.
    let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_origin_runtime(
            runtime,
            engine,
            slots,
            max_viewers,
            commands,
            shutdown,
            ready,
        );
    }));
    if let Err(payload) = served {
        drop_deferred_drops();
        let panic = crate::panic_boundary::record_contained(payload.as_ref());
        error!(
            event_class = "lifecycle",
            event_type = "restream.moq.origin.faulted",
            panic,
            "MoQ origin panicked; its supervisor restarts the MoQ listener"
        );
    }
    closed.cancel();
}

fn run_origin_runtime(
    runtime: compio::runtime::Runtime,
    engine: Arc<MediaEngine>,
    slots: ViewerSlots,
    max_viewers: usize,
    commands: flume::Receiver<OriginCommand>,
    shutdown: CancellationToken,
    ready: tokio::sync::oneshot::Sender<Result<(), String>>,
) {
    runtime.block_on(serve_origin(
        engine,
        slots,
        max_viewers,
        commands,
        shutdown,
        ready,
    ));
}

#[expect(
    clippy::cognitive_complexity,
    reason = "one owner command loop and bounded shutdown drain; split it before growing it"
)]
async fn serve_origin(
    engine: Arc<MediaEngine>,
    slots: ViewerSlots,
    max_viewers: usize,
    commands: flume::Receiver<OriginCommand>,
    shutdown: CancellationToken,
    ready: tokio::sync::oneshot::Sender<Result<(), String>>,
) {
    let origin = DeferredOnPanic::new(Origin::with_slots(engine, slots));
    let commands = DeferredOnPanic::new(commands);
    let (wake_tx, wake_rx) = flume::bounded(1);
    let wake_rx = DeferredOnPanic::new(wake_rx);
    let active = Rc::new(Cell::new(0usize));
    info!(
        event_class = "lifecycle",
        event_type = "restream.moq.origin.ready",
        max_viewers,
        "MoQ origin ready"
    );
    if ready.send(Ok(())).is_err() {
        return;
    }

    loop {
        origin.retire_pending();
        let command = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            woke = wake_rx.recv_async() => {
                if woke.is_err() {
                    break;
                }
                continue;
            }
            command = commands.recv_async() => match command {
                Ok(command) => command,
                Err(_) => break,
            },
        };
        match command {
            OriginCommand::Attach { pipeline_id, reply } => {
                let reply = DeferredOnPanic::new(reply);
                #[cfg(test)]
                if pipeline_id == super::INJECTED_PANIC_OWNER_PIPELINE {
                    std::panic::resume_unwind(Box::new("injected MoQ origin owner panic"));
                }
                if shutdown.is_cancelled() || origin.closed.get() {
                    let reply = reply.into_inner();
                    let _ = reply.send(Err("MoQ origin is shutting down".to_string()));
                    continue;
                }
                let origin = Rc::clone(&origin);
                let wake = wake_tx.clone();
                let active = active.clone();
                active.set(active.get() + 1);
                let reply = reply.into_inner();
                compio::runtime::spawn(async move {
                    // Fault domain: a panic while attaching one viewer
                    // (pipeline resolution or generation start) refuses only
                    // that viewer; the origin thread keeps serving.
                    let result =
                        std::panic::AssertUnwindSafe(origin.attach_session(&pipeline_id, wake))
                            .catch_unwind()
                            .await;
                    let result = match result {
                        Ok(result) => result,
                        Err(payload) => {
                            let panic = crate::panic_boundary::record_contained(payload.as_ref());
                            error!(
                                event_class = "lifecycle",
                                event_type = "restream.moq.origin.attach_panicked",
                                pipeline_id = %pipeline_id,
                                panic,
                                "MoQ origin attach panicked; only that viewer was refused"
                            );
                            Err("the MoQ origin panicked while attaching the viewer".to_string())
                        }
                    };
                    active.set(active.get().saturating_sub(1));
                    let _ = reply.send(result);
                })
                .detach();
            }
        }
    }

    // Orderly drain: close every generation so its viewer sessions end, then
    // reject new attaches and wait (bounded) for grants and in-flight attach
    // tasks to release.
    origin.begin_shutdown();
    let deadline = Instant::now() + SHUTDOWN_DRAIN;
    loop {
        origin.retire_pending();
        if active.get() == 0 && origin.viewer_slots_in_use() == 0 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            biased;
            woke = wake_rx.recv_async() => {
                if woke.is_err() {
                    break;
                }
            }
            command = commands.recv_async() => {
                match command {
                    Ok(OriginCommand::Attach { reply, .. }) => {
                        let _ = reply.send(Err("MoQ origin is shutting down".to_string()));
                    }
                    Err(_) => break,
                }
            }
            () = compio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    while let Ok(OriginCommand::Attach { reply, .. }) = commands.try_recv() {
        let _ = reply.send(Err("MoQ origin is shutting down".to_string()));
    }
    let remaining = origin.viewer_slots_in_use();
    let active_attaches = active.get();
    info!(
        event_class = "lifecycle",
        event_type = "restream.moq.origin.stopped",
        remaining,
        active_attaches,
        "MoQ origin stopped"
    );
}
