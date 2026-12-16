//! The MoQ listener: one OS thread "moq-ingest" with its own Compio runtime
//! owns the UDP endpoint (native QUIC and HTTP/3 WebTransport on one port,
//! moq-lite or IETF MOQT), every connection and its media. Origin state,
//! broadcast pumps and generation watchers live on their own OS/Compio thread
//! "moq-origin" ([`crate::moq::origin::OriginRuntime`]); the listener hands
//! viewer admittance and generation attachments over a bounded command channel
//! and the `!Send` transport stays on its own owner. Tokio only admits,
//! probes and records ([`super::TokioLifecycle`]).
//!
//! Each accepted connection runs as a local task: transport handshake, MoQ
//! SETUP (`Server::accept_request`, any version), then routing. A connection
//! that presents an origin token or declares itself a subscriber (moq-lite
//! only has the role) is served by the origin
//! ([`crate::moq::origin`]); any other is a publisher
//! ([`super::session::publish`]). At most `max_connections` handshakes and
//! publishers run at once; further handshakes are refused. An admitted
//! viewer leaves that count (the origin's viewer cap bounds viewers), so an
//! audience never locks publishers out. One client (an IPv4 address or an
//! IPv6 /64) holds at most `max_connections_per_ip` connections of any kind,
//! from its first packet to its close, so it cannot take every slot of
//! either cap. Shutdown closes the endpoint, gives the
//! sessions a moment to close cleanly and ends every remaining one with its
//! input released. The bootstrap supervises the listener as it does RTMP and
//! SRT: [`MoqListener::run`] returns once both threads have ended, and a
//! listener that ends without a shutdown is started again after a backoff.

use std::cell::Cell;
use std::net::SocketAddr;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use compio::quic::{Endpoint, Incoming, VarInt};
use futures_util::FutureExt;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use super::session::{SessionLimits, publish};
use super::{MoqIngestServer, TokioLifecycle};
use crate::config::{MoqIngestConfig, MoqIngestSetting};
use crate::engine::MediaEngine;
use crate::engine_registries::RegisteredOsThread;
use crate::ingest_auth::PipelineAccessAuthenticator;
use crate::moq::origin::{OriginClient, OriginRuntime, request_token};
use crate::moq_transport as transport;
use crate::security::IngestSecurityService;
use restream_core::pem_limits;
use restream_moq::tls;
use restream_sync::client_slots::ClientSlots;

/// How long shutdown waits for sessions to close before dropping them.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(1);

#[cfg(test)]
static LIVE_LISTENER_THREADS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
pub(crate) fn live_listener_threads(engine: &MediaEngine) -> usize {
    LIVE_LISTENER_THREADS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(engine as *const MediaEngine as usize))
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
struct LiveListenerThread {
    engine: usize,
}

#[cfg(test)]
impl LiveListenerThread {
    fn enter(engine: usize) -> Self {
        let mut counts = LIVE_LISTENER_THREADS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let count = counts.entry(engine).or_insert(0);
        *count = count.saturating_add(1);
        Self { engine }
    }
}

#[cfg(test)]
impl Drop for LiveListenerThread {
    fn drop(&mut self) {
        let mut counts = LIVE_LISTENER_THREADS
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

struct Listener {
    lifecycle: TokioLifecycle,
    origin: OriginClient,
    limits: SessionLimits,
    shutdown: CancellationToken,
    /// Every connection task, for the shutdown drain.
    active: Cell<usize>,
    /// Handshakes in progress and publishers, under `max_connections`.
    capped: Cell<usize>,
    /// Connections of any kind per client, under `max_connections_per_ip`.
    clients: Arc<ClientSlots>,
}

/// Counts one connection task for the shutdown drain.
struct Active(Rc<Listener>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.set(self.0.active.get().saturating_sub(1));
    }
}

/// Holds one `max_connections` slot: a handshake, then a publisher. An
/// admitted viewer drops it.
struct CapSlot(Rc<Listener>);

impl Drop for CapSlot {
    fn drop(&mut self) {
        self.0.capped.set(self.0.capped.get().saturating_sub(1));
    }
}

/// The MoQ ingest listener the bootstrap supervises. [`Self::run`] serves
/// until both the listener and origin-owner threads end, so its caller
/// restarts it after a fault: a thread-entry panic in either owner, an accept
/// loop that ended without a shutdown, or a failed start.
pub struct MoqListener {
    config: MoqIngestConfig,
    engine: Arc<MediaEngine>,
    server: Arc<MoqIngestServer>,
    shutdown: CancellationToken,
}

impl MoqListener {
    /// The listener the setting asks for: `None` when MoQ is off, or when
    /// the setting is invalid, which is logged and leaves the other
    /// listeners alone.
    pub fn new(
        setting: &MoqIngestSetting,
        pipeline_access: Arc<dyn PipelineAccessAuthenticator>,
        engine: Arc<MediaEngine>,
        security: Arc<IngestSecurityService>,
    ) -> Option<Arc<Self>> {
        let config = match setting {
            MoqIngestSetting::Off => return None,
            MoqIngestSetting::Invalid(reason) => {
                error!(
                    event_class = "lifecycle",
                    event_type = "restream.moq.ingest.config_invalid",
                    reason = %reason,
                    "MoQ listener not started: invalid configuration",
                );
                return None;
            }
            MoqIngestSetting::On(config) => config.clone(),
        };
        let server = Arc::new(MoqIngestServer::new(
            pipeline_access,
            engine.clone(),
            security,
        ));
        Some(Self::configured(config, engine, server))
    }

    /// `server` serves sessions for `engine`, which also stops and joins
    /// the MoQ listener and origin threads with its other listeners.
    fn configured(
        config: MoqIngestConfig,
        engine: Arc<MediaEngine>,
        server: Arc<MoqIngestServer>,
    ) -> Arc<Self> {
        let shutdown = CancellationToken::new();
        engine.register_listener_shutdown({
            let shutdown = shutdown.clone();
            move || shutdown.cancel()
        });
        Arc::new(Self {
            config,
            engine,
            server,
            shutdown,
        })
    }

    /// Start the origin and listener threads, send the bound address on
    /// `started`, then wait until both threads end. A failed start is logged
    /// and returns at once, dropping `started`.
    pub async fn run(self: Arc<Self>, started: Option<tokio::sync::oneshot::Sender<SocketAddr>>) {
        let (local, running) = match self.start().await {
            Ok(running) => running,
            Err(reason) => {
                error!(
                    event_class = "lifecycle",
                    event_type = "restream.moq.ingest.start_failed",
                    addr = %self.config.listen,
                    reason = %reason,
                    "MoQ listener failed to start",
                );
                return;
            }
        };
        info!(
            event_class = "lifecycle",
            event_type = "restream.moq.ingest.ready",
            addr = %local,
            max_connections = self.config.max_connections,
            "MoQ listener ready (QUIC and WebTransport)",
        );
        if let Some(started) = started {
            let _ = started.send(local);
        }
        running.wait().await;
    }

    /// Start the origin owner and listener threads and wait until both have
    /// started (origin ready, endpoint bound). Both are joined and stopped with
    /// the engine's other listeners: the shutdown is registered before they
    /// start, so a shutdown during the start still reaches them. An error
    /// awaits both sentinels and joins any started thread before returning.
    async fn start(&self) -> Result<(SocketAddr, StartedListener), String> {
        let config = &self.config;
        let server = self.server.clone();
        let tokio = tokio::runtime::Handle::current();
        #[cfg(test)]
        let engine_key = Arc::as_ptr(&self.engine) as usize;
        let run_shutdown = self.shutdown.child_token();
        let OriginRuntime {
            client: origin,
            thread: origin_thread,
            ended: origin_ended,
        } = OriginRuntime::start(
            self.engine.clone(),
            config.origin_max_viewers,
            config.max_connections.max(1),
            run_shutdown.clone(),
        )
        .await?;
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (ended_tx, ended_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = match std::thread::Builder::new()
            .name("moq-ingest".to_string())
            .spawn({
                let config = config.clone();
                let shutdown = run_shutdown.clone();
                move || {
                    let _ended = ended_tx;
                    #[cfg(test)]
                    let _live = LiveListenerThread::enter(engine_key);
                    run_thread(&config, server, tokio, shutdown, origin, ready_tx);
                }
            }) {
            Ok(thread) => thread,
            Err(error) => {
                run_shutdown.cancel();
                let _ = origin_ended.await;
                join_thread(origin_thread).await;
                return Err(format!("spawn the MoQ listener thread: {error}"));
            }
        };
        let local = match ready_rx
            .await
            .unwrap_or_else(|_| Err("the MoQ listener thread exited before binding".to_string()))
        {
            Ok(local) => local,
            Err(reason) => {
                run_shutdown.cancel();
                let _ = origin_ended.await;
                let _ = ended_rx.await;
                join_thread(thread).await;
                join_thread(origin_thread).await;
                return Err(reason);
            }
        };
        let listener_thread = self.engine.register_os_thread_handle(thread);
        let origin_thread = self.engine.register_os_thread_handle(origin_thread);
        Ok((
            local,
            StartedListener {
                listener_ended: ended_rx,
                origin_ended,
                shutdown: run_shutdown,
                engine: self.engine.clone(),
                listener_thread,
                origin_thread,
            },
        ))
    }
}

/// The two threads of one started listener run. Either thread ending cancels
/// the other; `run` waits for both to finish so a replacement cannot overlap
/// the old threads.
struct StartedListener {
    listener_ended: tokio::sync::oneshot::Receiver<()>,
    origin_ended: tokio::sync::oneshot::Receiver<()>,
    shutdown: CancellationToken,
    engine: Arc<MediaEngine>,
    listener_thread: Arc<RegisteredOsThread>,
    origin_thread: Arc<RegisteredOsThread>,
}

impl std::fmt::Debug for StartedListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartedListener").finish_non_exhaustive()
    }
}

impl StartedListener {
    async fn wait(self) {
        let Self {
            mut listener_ended,
            mut origin_ended,
            shutdown,
            engine,
            listener_thread,
            origin_thread,
        } = self;
        let mut listener_done = false;
        let mut origin_done = false;
        while !(listener_done && origin_done) {
            tokio::select! {
                _ = &mut listener_ended, if !listener_done => {
                    listener_done = true;
                    shutdown.cancel();
                }
                _ = &mut origin_ended, if !origin_done => {
                    origin_done = true;
                    shutdown.cancel();
                }
            }
        }
        join_registered_threads(engine, listener_thread, origin_thread).await;
    }
}

/// Join both stopped MoQ threads off the Tokio worker before `run` returns or
/// a supervisor restarts the listener on the same port.
async fn join_registered_threads(
    engine: Arc<MediaEngine>,
    listener: Arc<RegisteredOsThread>,
    origin: Arc<RegisteredOsThread>,
) {
    let _ = tokio::task::spawn_blocking(move || {
        for thread in [listener, origin] {
            if let Some(handle) = thread.take_handle() {
                let _ = handle.join();
            }
            thread.mark_stopped();
            engine.remove_os_thread(&thread);
        }
    })
    .await;
}

/// Join a stopped MoQ OS thread off the Tokio worker that awaits startup.
async fn join_thread(thread: std::thread::JoinHandle<()>) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = thread.join();
    })
    .await;
}

fn run_thread(
    config: &MoqIngestConfig,
    server: Arc<MoqIngestServer>,
    tokio: tokio::runtime::Handle,
    shutdown: CancellationToken,
    origin: OriginClient,
    ready: tokio::sync::oneshot::Sender<Result<SocketAddr, String>>,
) {
    let runtime = match compio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(format!("MoQ listener runtime: {error}")));
            return;
        }
    };
    // Thread-entry boundary: a panic outside a connection task (the accept
    // loop, origin code it runs, compio's driver-error panic) is counted and
    // reported, and ends the thread, so its supervisor restarts the
    // listener. compio's `block_on` clears its executor before re-raising,
    // so no task is polled during this unwind.
    let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        serve(config, server, tokio, shutdown, origin, ready, runtime);
    }));
    if let Err(payload) = served {
        let panic = crate::panic_boundary::record_contained(payload.as_ref());
        error!(
            event_class = "lifecycle",
            event_type = "restream.moq.ingest.faulted",
            panic,
            "MoQ listener panicked; its supervisor restarts it",
        );
    }
}

fn serve(
    config: &MoqIngestConfig,
    server: Arc<MoqIngestServer>,
    tokio: tokio::runtime::Handle,
    shutdown: CancellationToken,
    origin: OriginClient,
    ready: tokio::sync::oneshot::Sender<Result<SocketAddr, String>>,
    runtime: compio::runtime::Runtime,
) {
    runtime.block_on(async move {
        let endpoint = match bind(config).await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let local = match endpoint.local_addr() {
            Ok(local) => local,
            Err(error) => {
                let _ = ready.send(Err(format!("MoQ listener address: {error}")));
                return;
            }
        };
        let listener = Rc::new(Listener {
            lifecycle: TokioLifecycle::new(tokio.clone(), server),
            origin,
            limits: SessionLimits::default(),
            shutdown,
            active: Cell::new(0),
            capped: Cell::new(0),
            clients: ClientSlots::new(config.max_connections_per_ip),
        });
        if ready.send(Ok(local)).is_err() {
            return;
        }
        accept_loop(&endpoint, &listener, config.max_connections).await;
        endpoint.close(VarInt::from_u32(0), b"Restream is shutting down");
        let deadline = Instant::now() + SHUTDOWN_DRAIN;
        while listener.active.get() > 0 && Instant::now() < deadline {
            compio::time::sleep(Duration::from_millis(10)).await;
        }
        info!(
            event_class = "lifecycle",
            event_type = "restream.moq.ingest.stopped",
            remaining = listener.active.get(),
            "MoQ listener stopped",
        );
    });
    // Dropping the runtime drops any session still running; each releases
    // its input on drop.
}

/// The TLS configuration from the PEM files, and the endpoint. Reading the
/// files blocks this thread only, before it serves anything.
async fn bind(config: &MoqIngestConfig) -> Result<Endpoint, String> {
    let cert = pem_limits::read_pem_file(Path::new(&config.tls_cert_path))
        .map_err(|error| format!("read {}: {error}", config.tls_cert_path))?;
    let key = pem_limits::read_pem_file(Path::new(&config.tls_key_path))
        .map_err(|error| format!("read {}: {error}", config.tls_key_path))?;
    let tls = tls::server_config(&transport::SERVER_ALPNS, &cert, &key)?;
    transport::server_endpoint(config.listen, tls)
        .await
        .map_err(|error| format!("bind MoQ listener on {}: {error}", config.listen))
}

async fn accept_loop(endpoint: &Endpoint, listener: &Rc<Listener>, max_connections: usize) {
    loop {
        let incoming = tokio::select! {
            biased;
            () = listener.shutdown.cancelled() => return,
            incoming = endpoint.wait_incoming() => incoming,
        };
        let Some(incoming) = incoming else {
            return;
        };
        #[cfg(test)]
        if max_connections == INJECTED_PANIC_MAX_CONNECTIONS {
            std::panic::resume_unwind(Box::new("injected MoQ listener panic"));
        }
        if listener.capped.get() >= max_connections {
            debug!(
                peer = %incoming.remote_address(),
                max_connections,
                "MoQ connection refused: at the connection cap",
            );
            incoming.refuse();
            continue;
        }
        let Some(client) = listener.clients.try_acquire(incoming.remote_address().ip()) else {
            debug!(
                peer = %incoming.remote_address(),
                "MoQ connection refused: the client holds its share of the connections",
            );
            incoming.refuse();
            continue;
        };
        listener.active.set(listener.active.get() + 1);
        listener.capped.set(listener.capped.get() + 1);
        let active = Active(listener.clone());
        let slot = CapSlot(listener.clone());
        compio::runtime::spawn(async move {
            let peer = incoming.remote_address();
            // Fault domain: a panic while serving one connection (its
            // handshake, publisher session or origin viewer) ends only that
            // connection. Its slots, input attempt and viewer drop with it
            // after the unwind, and the panic is counted and reported.
            let served = std::panic::AssertUnwindSafe(serve_connection(incoming, &active.0, slot))
                .catch_unwind()
                .await;
            if let Err(payload) = served {
                let panic = crate::panic_boundary::record_contained(payload.as_ref());
                error!(
                    event_class = "media",
                    event_type = "restream.moq.ingest.connection_panicked",
                    %peer,
                    panic,
                    "MoQ connection panicked; only that connection was closed",
                );
            }
            drop((client, active));
        })
        .detach();
    }
}

/// One connection: handshake, SETUP, then origin or publisher.
async fn serve_connection(incoming: Incoming, listener: &Rc<Listener>, slot: CapSlot) {
    let peer = incoming.remote_address();
    let accepted = match transport::accept(incoming).await {
        Ok(accepted) => accepted,
        Err(error) => {
            log_handshake_failed(peer, &error);
            return;
        }
    };
    // A peer that never sends its SETUP must not hold a connection slot.
    let setup = compio::time::timeout(
        transport::HANDSHAKE_TIMEOUT,
        moq_net::Server::new().accept_request(Instant::now(), accepted.session.clone()),
    )
    .await;
    let handshake = match setup {
        Ok(Ok(handshake)) => handshake,
        Ok(Err(error)) => {
            log_setup_failed(peer, &error);
            return;
        }
        Err(_) => {
            log_setup_timeout(peer);
            return;
        }
    };
    let token = request_token(&accepted, handshake.path());
    if token.is_some() || handshake.role() == Some(moq_net::Role::Subscriber) {
        match listener.origin.admit(&accepted, token) {
            Ok(grant) => {
                // Viewers are bounded by the origin's viewer cap, not this one.
                drop(slot);
                listener.origin.serve(grant, handshake).await;
            }
            Err(reject) => {
                log_viewer_refused(peer, &reject);
                handshake.close(reject.error());
            }
        }
        return;
    }
    let path = if accepted.path.is_empty() {
        handshake.path().to_string()
    } else {
        accepted.path.clone()
    };
    let end = publish(
        &listener.lifecycle,
        peer,
        &path,
        handshake,
        listener.limits,
        &listener.shutdown,
    )
    .await;
    log_session_ended(peer, &end.reason);
}

#[cold]
fn log_handshake_failed(peer: SocketAddr, error: &impl std::fmt::Display) {
    debug!(%peer, %error, "MoQ handshake failed");
}

#[cold]
fn log_setup_failed(peer: SocketAddr, error: &impl std::fmt::Display) {
    debug!(%peer, %error, "MoQ SETUP failed");
}

#[cold]
fn log_setup_timeout(peer: SocketAddr) {
    debug!(%peer, "MoQ SETUP timed out");
}

#[cold]
fn log_viewer_refused(peer: SocketAddr, reject: &impl std::fmt::Display) {
    info!(
        event_class = "media",
        event_type = "restream.moq.origin.refused",
        %peer,
        reason = %reject,
        "MoQ subscriber refused",
    );
}

#[cold]
fn log_session_ended(peer: SocketAddr, reason: &impl std::fmt::Display) {
    info!(
        event_class = "media",
        event_type = "restream.moq.ingest.session_ended",
        %peer,
        reason = %reason,
        "MoQ publisher session ended",
    );
}

/// A `max_connections` that makes the accept loop panic on its first
/// connection, outside any connection task.
#[cfg(test)]
const INJECTED_PANIC_MAX_CONNECTIONS: usize = 7_919;

#[cfg(test)]
mod tests;
