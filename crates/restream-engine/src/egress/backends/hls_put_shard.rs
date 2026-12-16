//! HLS PUT fabric shard backend: every HLS PUT output of one HLS store on
//! this shard is a slot that drives the shared upload policy
//! (`crate::hls::upload_policy`) over one persistent connection.
//!
//! The shard owns the connections (Compio TCP through the same poller as
//! RTMP, TLS through `egress::tls`, kernel TLS after the handshake) and the
//! clock. A store publish wakes the shard directly (see
//! `engine_hls_egress_fabric.rs`); names resolve on the process resolver
//! (`crate::resolver`), so one destination with a hanging name server holds
//! one lookup thread, not every output's connects, and every retry
//! resolves again (Akamai). One request is in flight per output, and each
//! output's deadlines (backoff, resolve, connect, request timeout) are
//! shard timers. Slots live in a `LeafArena`: a late DNS answer or poller
//! event for a removed output never reaches the output reusing its slot.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::compio_tcp::CompioTcpStream;
use super::compio_tcp::TcpConnectAttempt;
use super::compio_tcp::TlsTcpConnection;
use super::hls_put::{Exchange, ExchangeStep, HlsPutTarget};
use super::rtmp_shard_poller::RtmpReadinessPoller;
use super::tcp::{TcpReadyLeaf, connect_error};
use crate::egress::command::{EgressCommand, OutputId, OutputSpec, ProtocolSpec};
use crate::egress::delivery::{DeliveryTracker, LeafServiceSweep};
use crate::egress::leaf::EgressProgressSink;
use crate::egress::leaf_arena::{LeafArena, LeafKey};
use crate::egress::metrics::ShardMetrics;
use crate::egress::scheduler::ReadyQueue;
use crate::egress::shard::{EgressShardBackend, EgressShardCommandEffect, EgressShardIdleWake};
use crate::egress::tls::TlsCounters;
use crate::hls::HlsStore;
use crate::hls::upload_policy::{
    self, Next, ResultEffect, Stopped, UploadOutcome, UploadPolicy, UploadRequest,
};
use crate::resolver::{ResolveError, Resolver};

/// HTTPS connection and kTLS counters for HLS PUT, reported beside RTMPS.
pub static HLS_PUT_TLS_COUNTERS: TlsCounters = TlsCounters::new();

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// The end playlist after a remove gets this long.
const END_TIMEOUT: Duration = Duration::from_secs(1);
/// TX staging bound for upload connections, above the 64 KiB default: a
/// 2 MiB segment goes out in four sends instead of 32, each with one
/// completion and shard visit. HTTPS x600 and HTTP x1000 A/B, 512 KiB vs
/// 64 KiB, paired rounds: 7-20 CPU points lower in every pair.
const TRANSMIT_CAPACITY: usize = 512 * 1024;
const SCRATCH_BYTES: usize = 16 * 1024;
/// Rates each output's on-time segment bytes over half a minute: about ten
/// segments, so the sizer learns from a steady rate, not single segments.
const DELIVERY_RATE_WINDOW: Duration = Duration::from_secs(30);

struct Resolved {
    key: LeafKey,
    token: u64,
    addr: Result<SocketAddr, ResolveError>,
}

// ---------------------------------------------------------------------------
// Slots
// ---------------------------------------------------------------------------

enum Conn {
    Idle,
    Resolving {
        token: u64,
        deadline: Instant,
    },
    Connecting {
        stream: CompioTcpStream,
        deadline: Instant,
    },
    Open(Box<TlsTcpConnection>),
}

struct Slot {
    output_id: OutputId,
    generation: u64,
    progress: EgressProgressSink,
    target: HlsPutTarget,
    policy: UploadPolicy,
    conn: Conn,
    /// Taken from the policy, waiting for a connection.
    waiting_request: Option<UploadRequest>,
    /// The request whose exchange is running, kept for its status report.
    in_flight: Option<UploadRequest>,
    /// Why the last request failed, so a drop reports its cause.
    last_failure: Option<String>,
    /// The policy's drop counts already reported.
    dropped_seen: u64,
    backlog_dropped_seen: u64,
    exchange: Option<Exchange>,
    connect_timeout: Duration,
    resolve_timeout: Duration,
    /// The policy's backoff instant, when it is waiting for one.
    wake_at: Option<Instant>,
    resolve_token: u64,
    /// The deadline of this slot's live entry in the backend's `deadlines`
    /// heap; `None` once that entry is popped or when nothing is indexed.
    indexed_deadline: Option<Instant>,
    delivery: DeliveryTracker,
}

impl Slot {
    fn deadline(&self) -> Option<Instant> {
        let connect = match &self.conn {
            Conn::Connecting { deadline, .. } | Conn::Resolving { deadline, .. } => Some(*deadline),
            Conn::Idle | Conn::Open(_) => None,
        };
        [
            self.wake_at,
            connect,
            self.exchange.as_ref().map(|exchange| exchange.deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn fd(&self) -> Option<i32> {
        match &self.conn {
            Conn::Connecting { stream, .. } => Some(stream.as_raw_fd()),
            Conn::Open(connection) => Some(connection.raw_fd()),
            Conn::Idle | Conn::Resolving { .. } => None,
        }
    }
}

pub(crate) struct HlsPutShardBackend<P: RtmpReadinessPoller> {
    poller: P,
    store: Arc<HlsStore>,
    /// Shared trust-root handle; new TLS connections read its current config
    /// without filesystem I/O on the shard thread.
    client_config: crate::egress::tls::TrustRootHandle,
    resolver: Arc<Resolver>,
    /// The resolver's answers. Unbounded so a resolver thread never blocks
    /// on, or drops, an answer: one per lookup, each by its deadline.
    resolved_tx: flume::Sender<Resolved>,
    resolved_rx: flume::Receiver<Resolved>,
    slots: LeafArena<Slot>,
    by_output: HashMap<OutputId, LeafKey>,
    /// Reused by `drive_due`.
    due: Vec<LeafKey>,
    /// Min-heap of `(deadline, slot)`, so the due scan and the timer cost
    /// O(log n) per change instead of a pass over every slot per event.
    /// Lazy: an entry is live only while it matches the slot's
    /// `indexed_deadline` and current `deadline()`; others are dropped when
    /// they reach the top. Invariant: every slot whose `deadline()` is
    /// `Some(d)` has a live `(d, key)` entry (see `index_deadline`). A stale
    /// entry reaches the top once its instant passes, so the heap holds
    /// about one entry per deadline change within the longest timeout.
    deadlines: BinaryHeap<Reverse<(Instant, LeafKey)>>,
    /// Shutdown or drain began: keep the shard alive while a slot remains,
    /// so every end playlist gets its chance.
    draining: bool,
    /// Slots with something to do now.
    ready: ReadyQueue,
    poll_buffer: Vec<TcpReadyLeaf>,
    scratch: Vec<u8>,
    /// The timer the shard holds for us: `(fire_at, output, generation)`.
    scheduled: Option<(Instant, OutputId, u64)>,
    tx_bytes: u64,
    tx_units: u64,
    /// Rates the slots' segment delivery for the fabric's sizer.
    sweep: LeafServiceSweep,
}

/// What one phase of the slot loop decided.
enum SlotPhase {
    /// The slot did work; drive it again from the top.
    Again,
    /// Stop driving this slot for now.
    Stop,
}

/// Why a pending connection has expired, if it has.
fn expired_connection(conn: &Conn, now: Instant) -> Option<&'static str> {
    match conn {
        Conn::Resolving { deadline, .. } if now >= *deadline => Some("name resolution timed out"),
        Conn::Connecting { deadline, .. } if now >= *deadline => Some("connect timed out"),
        _ => None,
    }
}

impl<P: RtmpReadinessPoller> HlsPutShardBackend<P> {
    pub(crate) fn new(
        poller: P,
        store: Arc<HlsStore>,
        client_config: impl Into<crate::egress::tls::TrustRootHandle>,
        leaf_capacity: usize,
    ) -> Self {
        let (resolved_tx, resolved_rx) = flume::unbounded();
        Self {
            poller,
            store,
            client_config: client_config.into(),
            resolver: crate::resolver::shared(),
            resolved_tx,
            resolved_rx,
            slots: LeafArena::with_capacity(leaf_capacity),
            by_output: HashMap::new(),
            due: Vec::new(),
            deadlines: BinaryHeap::with_capacity(leaf_capacity),
            draining: false,
            ready: ReadyQueue::with_capacity(leaf_capacity),
            poll_buffer: Vec::new(),
            scratch: vec![0; SCRATCH_BYTES],
            scheduled: None,
            tx_bytes: 0,
            tx_units: 0,
            sweep: LeafServiceSweep::default(),
        }
    }

    fn add(&mut self, spec: OutputSpec) {
        let ProtocolSpec::HlsPut { url } = &spec.protocol else {
            return;
        };
        if let Some(key) = self.by_output.remove(&spec.id) {
            // A new generation replaces the old slot outright.
            self.close_slot(key);
        }
        let Some(target) = HlsPutTarget::parse(url) else {
            tracing::warn!(output_id = %spec.id, "hls put fabric leaf rejected: invalid url");
            spec.progress.mark_terminated_unexpectedly();
            return;
        };
        let mut policy = UploadPolicy::new(upload_policy::upload_session_token());
        if let Some(snapshot) = self.store.snapshot() {
            policy.on_publish(&snapshot, Instant::now());
        }
        let inserted = self.slots.insert_with(|_| Slot {
            output_id: spec.id.clone(),
            generation: spec.generation,
            progress: spec.progress.clone(),
            target,
            policy,
            conn: Conn::Idle,
            waiting_request: None,
            in_flight: None,
            last_failure: None,
            dropped_seen: 0,
            backlog_dropped_seen: 0,
            exchange: None,
            connect_timeout: spec.policy.connect_timeout,
            resolve_timeout: spec.policy.resolve_timeout,
            wake_at: None,
            resolve_token: 0,
            indexed_deadline: None,
            delivery: DeliveryTracker::default(),
        });
        let Some(key) = inserted else {
            tracing::warn!(output_id = %spec.id, "hls put fabric leaf rejected: shard leaf capacity exhausted");
            spec.progress.mark_terminated_unexpectedly();
            return;
        };
        self.by_output.insert(spec.id, key);
        self.sweep.track(key);
        self.enqueue(key);
    }

    fn enqueue(&mut self, key: LeafKey) {
        if self.slots.get(key).is_some() {
            self.ready.push(key);
        }
    }

    fn close_slot(&mut self, key: LeafKey) {
        self.sweep.forget(key);
        let Some(slot) = self.slots.remove(key) else {
            return;
        };
        if let Some(fd) = slot.fd() {
            let _ = self.poller.remove(fd);
        }
        if self.by_output.get(&slot.output_id) == Some(&key) {
            self.by_output.remove(&slot.output_id);
        }
        self.ready.remove(key);
    }

    fn drop_connection(&mut self, key: LeafKey) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        if let Some(fd) = slot.fd() {
            let _ = self.poller.remove(fd);
        }
        slot.conn = Conn::Idle;
        slot.exchange = None;
    }

    fn start_resolve(&mut self, key: LeafKey) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        let deadline = Instant::now() + slot.resolve_timeout;
        slot.resolve_token = slot.resolve_token.wrapping_add(1);
        let token = slot.resolve_token;
        slot.conn = Conn::Resolving { token, deadline };
        // A retry while an earlier lookup of the name still runs joins it
        // in the resolver instead of starting another.
        let resolved = self.resolved_tx.clone();
        self.resolver.submit(
            &slot.target.host,
            slot.target.port,
            deadline,
            move |resolution| {
                let _ = resolved.send(Resolved {
                    key,
                    token,
                    addr: resolution.and_then(|addresses| {
                        addresses.first().copied().ok_or(ResolveError::NoAddress)
                    }),
                });
            },
        );
    }

    /// The connection attempt for the waiting request failed: it counts as
    /// a transport failure of that request.
    fn connection_failed(&mut self, key: LeafKey, why: &str) {
        self.drop_connection(key);
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        let ending = slot.policy.is_finishing();
        if ending {
            // Reported once as "end playlist not delivered".
            tracing::debug!(output_id = %slot.output_id, error = why, "hls put connect failed");
        } else {
            tracing::warn!(output_id = %slot.output_id, error = why, "hls put connect failed");
        }
        if let Some(request) = slot.waiting_request.take() {
            let effect = slot
                .policy
                .on_result(UploadOutcome::Transport, Instant::now());
            report(slot, &request, effect, Some(why));
        }
        self.enqueue(key);
    }

    fn resolved(&mut self, resolved: Resolved) {
        let key = resolved.key;
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        if !matches!(slot.conn, Conn::Resolving { token, .. } if token == resolved.token) {
            return; // a stale lookup
        }
        let addr = match resolved.addr {
            Ok(addr) => addr,
            Err(error) => {
                self.connection_failed(key, &error.to_string());
                return;
            }
        };
        let (generation, timeout) = (slot.generation, slot.connect_timeout);
        match self.poller.start_connect(addr, key, generation, timeout) {
            Ok(TcpConnectAttempt::Connected(stream)) => self.activate(key, stream),
            Ok(TcpConnectAttempt::InProgress(stream)) => {
                if let Some(slot) = self.slots.get_mut(key) {
                    slot.conn = Conn::Connecting {
                        stream,
                        deadline: Instant::now() + timeout,
                    };
                }
                self.index_deadline(key);
            }
            Err(error) => self.connection_failed(key, &error.message),
        }
    }

    fn activate(&mut self, key: LeafKey, stream: CompioTcpStream) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        let connection = if slot.target.tls {
            match TlsTcpConnection::tls_with_config(
                stream,
                &slot.target.host,
                self.client_config.client_config(),
                &HLS_PUT_TLS_COUNTERS,
            ) {
                Ok(connection) => connection,
                Err(error) => {
                    self.connection_failed(key, &error);
                    return;
                }
            }
        } else {
            TlsTcpConnection::plain(stream)
        };
        let mut connection = connection;
        connection.set_transmit_capacity(TRANSMIT_CAPACITY);
        let fd = connection.raw_fd();
        if let Err(error) = self.poller.register_connection(
            fd,
            key,
            slot.generation,
            connection.completion_stream(),
        ) {
            self.connection_failed(key, &error.message);
            return;
        }
        slot.conn = Conn::Open(Box::new(connection));
        self.enqueue(key);
    }

    fn poll(&mut self) {
        if self.poller.poll_leaves(0, &mut self.poll_buffer).is_err() {
            return;
        }
        let mut events = std::mem::take(&mut self.poll_buffer);
        for event in events.drain(..) {
            let Some(slot) = self.slots.get(event.key) else {
                continue;
            };
            if slot.fd() != Some(event.fd) {
                continue; // a closed connection's event
            }
            if let Conn::Connecting { .. } = slot.conn {
                if let Err(error) = connect_error(event.fd) {
                    self.connection_failed(event.key, &error.to_string());
                    continue;
                }
                let Some(Conn::Connecting { stream, .. }) = self
                    .slots
                    .get_mut(event.key)
                    .map(|slot| std::mem::replace(&mut slot.conn, Conn::Idle))
                else {
                    continue;
                };
                // Registered again as an established connection, as RTMP does.
                self.activate(event.key, stream);
                continue;
            }
            self.enqueue(event.key);
        }
        self.poll_buffer = events;
        while let Ok(resolved) = self.resolved_rx.try_recv() {
            self.resolved(resolved);
        }
    }

    /// Drive one slot as far as it can go now, then index the deadline it
    /// is left with. Every deadline a slot gains is set here or in
    /// `resolved`; the other paths only clear one.
    ///
    /// Fault domain: a panic while driving one output fails that output, as
    /// `LeafCommon::advance` does for a leaf, not the shard thread and every
    /// other output on it.
    fn drive(&mut self, key: LeafKey, now: Instant) {
        let visit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.drive_slot(key, now);
            if let Some(slot) = self.slots.get_mut(key) {
                report_drops(slot);
            }
        }));
        if let Err(payload) = visit {
            self.slot_panicked(key, payload.as_ref());
            return;
        }
        self.index_deadline(key);
    }

    /// End the output whose slot visit panicked: its status records why and
    /// its application task retries it. The slot's state is left as the
    /// unwind found it, so the slot and its connection are dropped. What the
    /// backend shares between slots is safe to observe after the unwind:
    /// the deadline heap and ready queue tolerate stale entries.
    fn slot_panicked(&mut self, key: LeafKey, payload: &(dyn std::any::Any + Send)) {
        let detail = crate::panic_boundary::record_contained(payload);
        if let Some(slot) = self.slots.get(key) {
            tracing::error!(
                output_id = %slot.output_id,
                %detail,
                "hls put upload panicked; the output is closed and retried"
            );
            let phase = slot.in_flight.as_ref().map_or("upload_segment", |request| {
                upload_policy::phase(&request.target)
            });
            slot.progress
                .record_upload_failure(phase, format!("upload panicked: {detail}"), None);
            slot.progress.mark_terminated_unexpectedly();
        }
        self.close_slot(key);
    }

    /// Give `key`'s current deadline a live heap entry, unless it has one.
    fn index_deadline(&mut self, key: LeafKey) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        let Some(deadline) = slot.deadline() else {
            return;
        };
        if slot.indexed_deadline != Some(deadline) {
            slot.indexed_deadline = Some(deadline);
            self.deadlines.push(Reverse((deadline, key)));
        }
    }

    /// The earliest live heap entry, after dropping stale ones from the top.
    /// An entry whose slot has since moved to another deadline without
    /// being indexed (only possible for a later one) is re-indexed.
    fn earliest_deadline(&mut self) -> Option<(Instant, LeafKey)> {
        while let Some(&Reverse((at, key))) = self.deadlines.peek() {
            let Some(slot) = self.slots.get_mut(key) else {
                self.deadlines.pop();
                continue;
            };
            if slot.indexed_deadline != Some(at) {
                self.deadlines.pop(); // superseded or a duplicate
                continue;
            }
            match slot.deadline() {
                Some(current) if current == at => return Some((at, key)),
                current => {
                    self.deadlines.pop();
                    slot.indexed_deadline = None;
                    if current.is_some() {
                        self.index_deadline(key);
                    }
                }
            }
        }
        None
    }

    fn drive_slot(&mut self, key: LeafKey, now: Instant) {
        loop {
            let Some(slot) = self.slots.get(key) else {
                return;
            };
            if let Some(why) = expired_connection(&slot.conn, now) {
                self.connection_failed(key, why);
                continue;
            }
            if let Some(phase) = self.drive_exchange(key, now) {
                match phase {
                    SlotPhase::Again => continue,
                    SlotPhase::Stop => return,
                }
            }
            if let Some(phase) = self.promote_waiting_request(key, now) {
                match phase {
                    SlotPhase::Again => continue,
                    SlotPhase::Stop => return,
                }
            }
            if self.drop_closed_idle(key) {
                continue;
            }
            match self.apply_policy(key, now) {
                SlotPhase::Again => continue,
                SlotPhase::Stop => return,
            }
        }
    }

    /// Advance the in-flight exchange, if any. `None` means there is none.
    fn drive_exchange(&mut self, key: LeafKey, now: Instant) -> Option<SlotPhase> {
        let slot = self.slots.get_mut(key)?;
        let exchange = slot.exchange.as_mut()?;
        let Conn::Open(connection) = &mut slot.conn else {
            slot.exchange = None;
            self.fail_exchange(key, now, "connection closed");
            return Some(SlotPhase::Again);
        };
        let step = exchange.advance(connection.as_mut(), &mut self.scratch);
        connection.resume_receive();
        match step {
            ExchangeStep::Done(response) => {
                slot.exchange = None;
                let effect = slot
                    .policy
                    .on_result(UploadOutcome::Status(response.status), now);
                if let Some(ResultEffect::Acknowledged { bytes }) = effect {
                    self.tx_bytes = self.tx_bytes.saturating_add(bytes);
                    self.tx_units = self.tx_units.saturating_add(1);
                }
                if let Some(request) = slot.in_flight.take() {
                    let failure = (!(200..300).contains(&response.status))
                        .then(|| upload_policy::status_failure_message(&request, response.status));
                    report(slot, &request, effect, failure.as_deref());
                }
                if !response.keep_alive {
                    self.drop_connection(key);
                }
                Some(SlotPhase::Again)
            }
            ExchangeStep::Blocked if now < exchange.deadline => Some(SlotPhase::Stop),
            ExchangeStep::Blocked => {
                self.drop_connection(key);
                self.fail_exchange(key, now, "request timed out");
                Some(SlotPhase::Again)
            }
            ExchangeStep::Failed(error) => {
                self.drop_connection(key);
                self.fail_exchange(key, now, &error);
                Some(SlotPhase::Again)
            }
        }
    }

    /// Start the waiting request once a connection is open. `None` means the
    /// slot has no waiting request.
    fn promote_waiting_request(&mut self, key: LeafKey, now: Instant) -> Option<SlotPhase> {
        let slot = self.slots.get_mut(key)?;
        slot.waiting_request.as_ref()?;
        // Waiting for a connection.
        if matches!(slot.conn, Conn::Idle) {
            self.start_resolve(key);
        }
        // Take the request only once a connection is open; until then it
        // stays waiting.
        let slot = self.slots.get_mut(key)?;
        if matches!(slot.conn, Conn::Open(_))
            && let Some(request) = slot.waiting_request.take()
        {
            slot.exchange = Some(exchange_for(slot, &request, now));
            slot.in_flight = Some(request);
            return Some(SlotPhase::Again);
        }
        Some(SlotPhase::Stop)
    }

    /// Drop a connection the peer closed while idle. `true` means the slot
    /// must be driven again.
    fn drop_closed_idle(&mut self, key: LeafKey) -> bool {
        let Some(slot) = self.slots.get_mut(key) else {
            return false;
        };
        let Conn::Open(connection) = &mut slot.conn else {
            return false;
        };
        if !peer_closed_idle(connection.as_mut(), &mut self.scratch) {
            return false;
        }
        self.drop_connection(key);
        true
    }

    /// Ask the upload policy what this slot does next.
    fn apply_policy(&mut self, key: LeafKey, now: Instant) -> SlotPhase {
        let Some(slot) = self.slots.get_mut(key) else {
            return SlotPhase::Stop;
        };
        match slot.policy.next(now) {
            Next::Put(request) => {
                slot.wake_at = None;
                if request.fresh_connection && matches!(slot.conn, Conn::Open(_)) {
                    self.drop_connection(key);
                }
                let Some(slot) = self.slots.get_mut(key) else {
                    return SlotPhase::Stop;
                };
                if matches!(slot.conn, Conn::Open(_)) {
                    slot.exchange = Some(exchange_for(slot, &request, now));
                    slot.in_flight = Some(request);
                } else {
                    slot.waiting_request = Some(request);
                }
                SlotPhase::Again
            }
            Next::Wait(until) => {
                slot.wake_at = until;
                SlotPhase::Stop
            }
            Next::Stop(stopped) => {
                if let Stopped::Rejected { status } = stopped {
                    tracing::warn!(output_id = %slot.output_id, status, "HLS ingest rejected the upload; not retrying");
                    slot.progress.mark_terminated_unexpectedly();
                }
                self.close_slot(key);
                SlotPhase::Stop
            }
        }
    }

    fn fail_exchange(&mut self, key: LeafKey, now: Instant, why: &str) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        let effect = slot.policy.on_result(UploadOutcome::Transport, now);
        if let Some(request) = slot.in_flight.take() {
            report(slot, &request, effect, Some(why));
        }
    }

    fn drive_ready(&mut self) {
        let now = Instant::now();
        let mut rounds = self.ready.len();
        while rounds > 0
            && let Some(key) = self.ready.pop()
        {
            rounds -= 1;
            self.drive(key, now);
        }
    }

    fn drive_due(&mut self, now: Instant) {
        let mut due = std::mem::take(&mut self.due);
        while let Some((at, key)) = self.earliest_deadline()
            && at <= now
        {
            self.deadlines.pop();
            if let Some(slot) = self.slots.get_mut(key) {
                slot.indexed_deadline = None;
            }
            due.push(key);
        }
        for key in due.drain(..) {
            self.drive(key, now);
        }
        self.due = due;
    }

    /// Keep one shard timer at the earliest slot deadline.
    fn timer_effect(&mut self) -> EgressShardCommandEffect {
        let earliest = self.earliest_deadline();
        // Every shard unit test checks the heap against the full scan it
        // replaced; not in debug binaries, where the scan would cost O(n).
        #[cfg(test)]
        assert_eq!(
            earliest.map(|(at, _)| at),
            self.slots
                .iter()
                .filter_map(|(_, slot)| slot.deadline())
                .min(),
            "the deadline heap lost a slot deadline"
        );
        let unchanged = match (&earliest, &self.scheduled) {
            (None, None) => true,
            (Some((at, key)), Some((fire_at, output_id, generation))) => {
                at == fire_at
                    && self.slots.get(*key).is_some_and(|slot| {
                        slot.output_id == *output_id && slot.generation == *generation
                    })
            }
            _ => false,
        };
        if unchanged {
            return EgressShardCommandEffect::Continue;
        }
        let earliest = earliest.and_then(|(at, key)| {
            let slot = self.slots.get(key)?;
            Some((at, slot.output_id.clone(), slot.generation))
        });
        self.scheduled = earliest.clone();
        match earliest {
            Some((fire_at, output_id, generation)) => EgressShardCommandEffect::ScheduleTimer {
                output_id,
                generation,
                fire_at,
            },
            None => EgressShardCommandEffect::Continue,
        }
    }

    fn after_work(&mut self) -> EgressShardCommandEffect {
        if !self.ready.is_empty() {
            return EgressShardCommandEffect::ScheduleReady { count: 1 };
        }
        let effect = self.timer_effect();
        if self.draining && !self.slots.is_empty() && effect == EgressShardCommandEffect::Continue {
            // The shard stops a drain that reports nothing to do; an end
            // playlist still resolving, connecting or in flight is work.
            // Re-arm the earliest deadline (every busy slot has one).
            self.scheduled = None;
            return self.timer_effect();
        }
        effect
    }
}

fn exchange_for(slot: &Slot, request: &UploadRequest, now: Instant) -> Exchange {
    let timeout = if matches!(
        request.target,
        crate::hls::upload_policy::UploadTarget::Playlist { end: true, .. }
    ) {
        END_TIMEOUT
    } else {
        REQUEST_TIMEOUT
    };
    Exchange::new(&slot.target, request, now + timeout)
}

/// An idle keep-alive connection the peer closed (or wrote to unasked) is
/// finished; noticing now saves the next request a failed attempt.
fn peer_closed_idle(connection: &mut TlsTcpConnection, scratch: &mut [u8]) -> bool {
    if !connection.has_buffered_receive() {
        return false;
    }
    !matches!(
        std::io::Read::read(connection, scratch),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    )
}

/// Log a request's result and record it in the leaf's progress and upload
/// status, in the terms the Tokio uploader reports (`hls_upload`).
fn report(
    slot: &mut Slot,
    request: &UploadRequest,
    effect: Option<ResultEffect>,
    failure: Option<&str>,
) {
    let phase = upload_policy::phase(&request.target);
    match effect {
        Some(ResultEffect::Acknowledged { bytes }) => {
            let now_ms = crate::timing::epoch_ms();
            slot.progress.record_sent(bytes, 1, now_ms);
            slot.progress.record_upload_acknowledged();
            slot.last_failure = None;
        }
        Some(ResultEffect::WillRetry { attempts }) => {
            let error = failure.unwrap_or("upload failed");
            tracing::warn!(
                output_id = %slot.output_id,
                object = %request.file_name,
                attempts,
                error,
                "HLS upload failed; retrying"
            );
            let backoff_ms =
                u64::try_from(upload_policy::backoff(attempts).as_millis()).unwrap_or(u64::MAX);
            slot.progress.record_upload_failure(
                phase,
                error.to_string(),
                Some((attempts, backoff_ms)),
            );
            slot.last_failure = Some(error.to_string());
        }
        Some(ResultEffect::Rejected { status }) => {
            tracing::warn!(output_id = %slot.output_id, status, "HLS ingest rejected the upload");
            slot.progress.record_upload_failure(
                phase,
                upload_policy::rejected_message(&request.file_name, status),
                None,
            );
            slot.progress.clear_upload_retry();
        }
        Some(ResultEffect::EndNotDelivered) => {
            tracing::info!(
                output_id = %slot.output_id,
                error = failure.unwrap_or("upload failed"),
                "HLS end playlist not delivered"
            );
        }
        None => {}
    }
}

/// Report segments the policy dropped since the last report: by the backlog
/// bound, or after failing for their duration (with the last failure's
/// cause), as the Tokio uploader does.
fn report_drops(slot: &mut Slot) {
    let dropped = slot.policy.dropped_segments();
    if dropped <= slot.dropped_seen {
        return;
    }
    slot.dropped_seen = dropped;
    let backlog = slot.policy.backlog_dropped_segments();
    let message = if backlog > slot.backlog_dropped_seen {
        slot.backlog_dropped_seen = backlog;
        tracing::warn!(
            output_id = %slot.output_id,
            total = dropped,
            "HLS upload backlog over its bound; oldest waiting segment dropped"
        );
        upload_policy::backlog_dropped_message(dropped)
    } else {
        let cause = slot.last_failure.as_deref().unwrap_or("upload failed");
        tracing::warn!(
            output_id = %slot.output_id,
            total = dropped,
            cause,
            "HLS segment still failing after its duration; dropped"
        );
        upload_policy::dropped_message(cause, dropped)
    };
    slot.progress
        .record_upload_failure("upload_segment", message, None);
}

impl<P: RtmpReadinessPoller + 'static> EgressShardBackend for HlsPutShardBackend<P> {
    fn on_command(&mut self, command: EgressCommand) -> EgressShardCommandEffect {
        match command {
            EgressCommand::Add(spec) | EgressCommand::Update(spec) => self.add(spec),
            EgressCommand::Remove(output_id) => {
                if let Some(key) = self.by_output.get(&output_id).copied()
                    && let Some(slot) = self.slots.get_mut(key)
                {
                    slot.policy.finish();
                    slot.wake_at = None;
                    self.enqueue(key);
                }
            }
            // The stage ended under a running output: drop the session
            // without the end playlist, so the destination keeps the stream
            // open for the next attempt.
            EgressCommand::Abandon(output_id) => {
                if let Some(key) = self.by_output.get(&output_id).copied() {
                    self.close_slot(key);
                }
            }
            EgressCommand::FeedWake => {
                if let Some(snapshot) = self.store.snapshot() {
                    let now = Instant::now();
                    for (key, slot) in self.slots.iter_mut() {
                        slot.policy.on_publish(&snapshot, now);
                        self.ready.push(key);
                    }
                }
            }
            EgressCommand::DrainShard(_) | EgressCommand::Shutdown => {
                self.draining = true;
                let keys: Vec<LeafKey> = self.by_output.values().copied().collect();
                for key in keys {
                    if let Some(slot) = self.slots.get_mut(key) {
                        slot.policy.finish();
                        slot.wake_at = None;
                    }
                    self.enqueue(key);
                }
            }
        }
        self.drive_ready();
        self.after_work()
    }

    fn timer_generation(&self, output_id: &OutputId) -> Option<u64> {
        let key = self.by_output.get(output_id)?;
        self.slots.get(*key).map(|slot| slot.generation)
    }

    fn on_timer(&mut self, _output_id: OutputId, _generation: u64) -> EgressShardCommandEffect {
        self.scheduled = None;
        self.drive_due(Instant::now());
        self.after_work()
    }

    fn on_ready(&mut self) -> EgressShardCommandEffect {
        self.poll();
        self.drive_ready();
        self.after_work()
    }

    fn on_media_tick(&mut self) -> EgressShardCommandEffect {
        let mut resolved_any = false;
        while let Ok(resolved) = self.resolved_rx.try_recv() {
            self.resolved(resolved);
            resolved_any = true;
        }
        if resolved_any {
            self.drive_ready();
        }
        let now = Instant::now();
        self.drive_due(now);
        let slots = &mut self.slots;
        self.sweep.run(now, |key| {
            slots.get_mut(key).map(|slot| {
                let (on_time, due) = slot.policy.delivery_totals(now);
                slot.delivery
                    .sample_over(DELIVERY_RATE_WINDOW, on_time, due, now)
            })
        });
        self.after_work()
    }

    fn wait_idle(
        &mut self,
        commands: &flume::Receiver<EgressCommand>,
        max_wait: Duration,
    ) -> EgressShardIdleWake {
        if let Some(wake) = self.poller.wait_idle(commands, max_wait) {
            return wake;
        }
        match commands.recv_timeout(max_wait) {
            Ok(command) => EgressShardIdleWake::Command(command),
            Err(flume::RecvTimeoutError::Timeout) => EgressShardIdleWake::Timeout,
            Err(flume::RecvTimeoutError::Disconnected) => EgressShardIdleWake::Disconnected,
        }
    }

    fn observe_metrics(&self, metrics: &mut ShardMetrics) {
        let (completions, stale_completions) = self.poller.completion_counts();
        metrics.tx_packets = self.tx_units;
        metrics.tx_bytes = self.tx_bytes;
        metrics.cqes = completions;
        metrics.stale_completions = stale_completions;
        metrics.service = self.sweep.service();
    }

    fn on_shutdown(&mut self) {
        let keys: Vec<LeafKey> = self.by_output.values().copied().collect();
        for key in keys {
            self.close_slot(key);
        }
    }
}

#[cfg(test)]
mod tests;
