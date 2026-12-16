# Egress architecture

Every live output runs as a leaf on the egress fabric (`crates/restream-engine/src/egress/`).
A leaf is one output's protocol state. A shard is an OS thread that owns many
leaves and visits them under a finite budget. Each prepared feed gets its own
small pool of shards. No output owns a thread, a Tokio media task or a private
media queue.

This page is the ownership and concurrency contract for that fabric. Protocol
wire details live in [Media pipeline](media-pipeline.md); every runtime
handoff is listed in [Runtime crossings](runtime-crossings.md).

## Contents

- [Outputs on the fabric](#outputs-on-the-fabric)
- [Ownership](#ownership)
- [Feeds and cursors](#feeds-and-cursors)
- [Shard loop](#shard-loop)
- [Commands and wakes](#commands-and-wakes)
- [Leaf lifecycle](#leaf-lifecycle)
- [Protocol engine contract](#protocol-engine-contract)
- [Backpressure, stalls and retries](#backpressure-stalls-and-retries)
- [Shard sizing and placement](#shard-sizing-and-placement)
- [Failure containment](#failure-containment)
- [Transport backends](#transport-backends)
- [Configuration](#configuration)
- [Observability](#observability)
- [Invariants and proofs](#invariants-and-proofs)

## Outputs on the fabric

`EgressTask::run` (`src/infrastructure/bootstrap/egress_task.rs`) picks the
path by URL scheme. Each fabric output becomes an `OutputSpec` with one
`ProtocolSpec` variant (`crates/restream-engine/src/egress/command.rs`).

| Scheme | `ProtocolSpec` | Shard backend | Feed | Transport |
|---|---|---|---|---|
| `rtmp://`, `rtmps://` | `Rtmp` | `RtmpShardBackend` | `RingFeed` | Compio TCP; RTMPS via Rustls then kTLS |
| `srt://` | `Srt` | `SrtShardBackend` | `TsFeed` | `srt-rs` Compio `Owner` per address family |
| `http://`, `https://` HLS PUT | `HlsPut` | `HlsPutShardBackend` | `HlsStore` | Compio TCP; HTTPS needs kTLS |
| `moqt://` | `Moq` | `MoqShardBackend` | `RingFeed` | Compio QUIC (`crates/restream-engine/src/egress/backends/moq/`) |
| `sink://` | `Sink` | `SinkShardBackend` | `RingFeed` | none: discards after accounting |
| `pipeline://` | `Pipeline` | `PipelineShardBackend` | `RingFeed` | in-process publish to another pipeline |

HLS PUT has one exception. It uses the fabric only when
`RESTREAM_HLS_PUT_FABRIC` is on (default) and, for HTTPS, when kernel TLS is
available. Otherwise the output uses the Tokio Reqwest uploader
(`crates/restream-engine/src/hls_upload.rs`).

## Ownership

The diagram shows who owns what, from the Tokio output task down to one leaf.

```mermaid
flowchart TD
    Task["EgressTask (Tokio, one per output attempt)"] --> Registry["MediaEngine fabric registry (engine_*_egress_fabric.rs)"]
    Registry --> Shared["SharedFabricRuntime (one control owner per feed)"]
    Shared -->|"owned guard; blocking pool"| Runtime["EgressFabricRuntime"]
    Runtime --> Manager["EgressManager"]
    Runtime --> Group["EgressShardGroup"]
    Runtime --> Sizer["ShardSizer"]
    Group --> Handle["EgressShardHandle"]
    Handle -->|"bounded flume channel"| Thread["egress-shard-N thread: EgressShardRuntime"]
    Thread --> Backend["EgressShardBackend"]
    Backend --> Arena["LeafArena"]
    Arena --> Leaf["Leaf: LeafCommon + protocol engine"]
    Feed[("RingFeed / TsFeed / HlsStore")] --> Backend
```

| Owner | Owns | Must not |
|---|---|---|
| `EgressTask` (Tokio) | One output attempt: `Add`, wait, `Remove`, retry bookkeeping | Touch media or sockets |
| `SharedFabricRuntime` | One feed's control mutex, last-owner cleanup and read-only observation handles | Wait for the feed mutex on a blocking worker |
| `EgressFabricRuntime` | One feed's manager, shard group, sizer and wake handles | Construct backends or join threads on Tokio or a shard thread |
| `EgressManager` | Desired outputs, output-to-shard placement, generation checks | Move a live output |
| `EgressShardRuntime` | Command batch, ready backlog, `TimerWheel`, drain deadline, snapshot | Know protocol state |
| `EgressShardBackend` | Leaves, `ReadyQueue`, transport runtime, stall sweep | Leave its shard thread |
| `LeafCommon` | Cursor, generation, limits, progress, `EgressProgressSink` | Hold a media backlog |

The backend is built, used and dropped on its shard thread.
`EgressShardBackend` is not `Send`. Only the factory passed to
`EgressShardHandle::spawn_with` or `try_spawn_with` crosses threads. This lets
a backend own a per-thread Compio runtime and `Rc` state without locks.
`EgressShardHandle::spawn` (for already-built `Send` backends) is for tests.

All six fabric kinds use the same control ownership rule. Retain first checks
the protocol registry, then builds a candidate on the blocking pool without a
registry guard. RTMP and HLS PUT resolve TLS trust roots during that step
through one bounded, process-shared cache (`egress/tls/client_config.rs`) also
used by the Tokio HLS uploader. Cache entries are keyed by configured PEM
path; a refresh reads the file off-worker, compares the SHA-256 fingerprint of
the bounded bytes, and installs a new Rustls `ClientConfig` only when the
content changed. Each refresh snapshots the installed generation before
reading and commits only if that generation is unchanged; a late observation
of older bytes retries or returns the newer roots instead of replacing them.
A corrupt or missing update retains the last-known-good roots and logs one
warning; an initial malformed path still fails validation. The Tokio HLS
uploader cache also remembers the resolved generation, so a late resolution
cannot replace clients built for a newer PEM.

Shards hold a shared trust-root handle and read its current config through a
lock-free `ArcSwap` load only when creating a new TLS connection
(`HlsPutShardBackend::activate`, RTMP `secure_stream`). An open connection
keeps its negotiated handshake; the reload boundary is the next new connection
made after a refresh. Refreshes run on the blocking pool from fabric runtime
construction, `Add`/`Update` dispatch, periodic `resize_rtmp_fabrics` /
`resize_hls_put_fabrics` housekeeping, and each Tokio HLS upload request. No
Tokio worker or shard thread performs PEM file I/O, and no per-packet visit
path touches the trust-root cache. Before publication retain rechecks the
registry generation and the winning runtime. A competing candidate never
replaces the winner; its last owner shuts down and joins its shards
off-worker.
A whole-registry shutdown advances the generation so an earlier constructor
cannot insert a runtime after the drain.

Commands acquire one feed's owned Tokio mutex asynchronously, then move the
guard into a blocking-pool job. Queued commands on that feed consume no
blocking worker while waiting for the mutex. This includes growth and panic
replacement: backend construction stays on the new shard thread, but its
readiness wait is on the blocking pool. A cancelled caller does not drop the
running job's ownership.

Periodic sizing only schedules eligible idle control owners. It skips a busy
feed instead of waiting for it, and never waits for a scheduled job before
checking other feeds or continuing housekeeping. Read-only shard snapshots
and direct publication wakes do not acquire the control mutex; topology
changes replace the shard snapshot watch and the shared wake handles.

A held control job still occupies one blocking worker and serializes that
feed's other control operations. It does not stop already-running shard media.
The blocking pool is shared, not a per-pipeline resource reservation.

Leaves live in a fixed-capacity `LeafArena` (`leaf_arena.rs`). A `LeafKey`
names a slot and its epoch. Removing a leaf bumps the epoch, so a stale queue
entry, readiness event or I/O completion no longer resolves.

## Feeds and cursors

The fabric reads a bounded, sequence-addressed, immutable feed through the
`EgressFeed` trait (`feed.rs`). Adaptors wrap existing rings
(`journal.rs`):

- `RingFeed` wraps a `RingBuffer`; units are `Arc<MediaPacket>`.
- `TsFeed` wraps the ring inside a `TsChunkRing`; units are `Bytes`.

| Method | Contract |
|---|---|
| `head_sequence`, `oldest_sequence` | Retained window; a cursor below `oldest_sequence` is overrun |
| `read_from` / `read_from_into` | Non-blocking; bounded by `ReadBudget` (default 64 units, 512 KiB); one contiguous run ending at the returned cursor. A slot the producer already lapped is an overrun, checked once per run (`RingBuffer::run_intact`) |
| `latest_sync_point`, `sync_point_at_or_after` | Positions a protocol can start from, such as a keyframe |
| `epoch` | Bumped by `FeedEpoch::advance` on a discontinuity |

A `FeedCursor` holds `epoch`, `next_sequence` and `awaiting_keyframe`. It
does not pin entries. A slow leaf cannot make the feed grow. A cursor
awaiting a keyframe skips the video interframes at its position (they do
not count against the budget), and the run stops before the next one; the
first video keyframe ends the wait. Audio and codec configuration pass: an
FLV sequence header is not flagged a keyframe, but references nothing
(`MediaPacket::is_video_interframe`).

A leaf starts with a placeholder cursor. On its first visit,
`LeafCommon::advance` (`leaf.rs`) primes it with `live_start_cursor`
(`feed.rs`): the latest retained sync
point, or the head when none is retained, awaiting a keyframe there.
`HandshakeComplete` re-anchors the
cursor the same way, because handshake states never read the feed. The
start is never `oldest_sequence`; that would put the leaf a full retention
window behind live.

On `FeedOverrun` the leaf resynchronizes in place. The cursor moves to
`live_start_cursor`, the overrun is counted, and the connection stays up.
`FeedRead::EpochMismatch` reports a cursor from an old epoch.

## Shard loop

`EgressShardRuntime::run` (`shard.rs`) drives one backend. The diagram shows
one loop iteration.

```mermaid
flowchart TD
    Start(["loop iteration"]) --> Cmd["process_command_batch (≤ command_batch_budget)"]
    Cmd --> Ready["process_ready_batch (≤ readiness_batch_budget on_ready calls)"]
    Ready --> Timers["process_timer_batch (≤ timer_batch_budget)"]
    Timers --> Idle{"all three empty?"}
    Idle -->|"yes"| Wait["backend.wait_idle(commands, idle_wait_bound)"]
    Wait --> Poll["ready and timer batches, then one idle on_ready"]
    Idle -->|"no"| Fallback
    Poll --> Fallback["WakeGate::take_full_delivery → FeedWake"]
    Fallback --> Tick["backend.on_media_tick"]
    Tick --> Record["record_iteration → EgressShardSnapshot"]
    Record --> Start
```

- `idle_wait_bound` is the earliest of `RESTREAM_EGRESS_IDLE_WAIT_MS`, the
  next `TimerWheel` deadline and, while draining, the drain deadline.
- `wait_idle` returns `Command`, `BackendActivity`, `Timeout` or
  `Disconnected` (`EgressShardIdleWake`). The default waits on the command
  channel. RTMP, SRT, HLS PUT and MoQ backends override it to wait inside
  their Compio runtime for commands and I/O together.
- `BackendActivity` schedules one ordinary `on_ready` under the shared
  budget. It is not a command.
- The idle `on_ready` gives a quiet shard one real I/O poll per idle cycle,
  so a leaf waiting on a handshake byte is not stranded.
- `on_media_tick` runs every iteration. Backends use it for DNS completions,
  connect sweeps and the once-per-second stall sweep.
- `record_iteration` copies `ShardMetrics` into the shared snapshot. Thread
  CPU time is sampled about once per second.

The ready backlog is a fixed-capacity `VecDeque` sized
`command_channel_capacity + readiness_batch_budget`. Excess `ScheduleReady`
requests are counted in `ready_overflows`, not queued. A full `TimerWheel`
counts `queue_overflows`.

Inside a backend, `ReadyQueue` (`scheduler.rs`) holds each `LeafKey` at most
once and pops in FIFO order. A leaf that wants more work goes to the tail, so
one fast destination cannot hold the head.

## Commands and wakes

Control commands and media wakes share the bounded command channel but have
different rules.

| Command | Sender | Meaning |
|---|---|---|
| `Add(OutputSpec)` / `Update(OutputSpec)` | manager | Start or replace a leaf for this generation |
| `Remove(OutputId)` | manager | Close gracefully: flush, then close |
| `Abandon(OutputId)` | manager | Close without the end marker (no HLS `EXT-X-ENDLIST`) |
| `FeedWake` | feed producer | The feed may have new data |
| `DrainShard(ShardId)` | manager | Close every leaf on that shard |
| `Shutdown` | manager / group | Start the drain window, then stop |

The command path runs on Tokio and never waits for a shard.

```mermaid
sequenceDiagram
    participant Task as EgressTask (Tokio)
    participant Engine as MediaEngine registry
    participant Runtime as EgressFabricRuntime
    participant Manager as EgressManager
    participant Shard as egress-shard-N
    Task->>Engine: retain_*_fabric_runtime(feed)
    Task->>Engine: dispatch_*_fabric_command(Add)
    Engine->>Runtime: rescale(Add), then admit_add
    Runtime->>Manager: dispatch_command(Add)
    Manager->>Manager: generation check, free_slots check
    Manager->>Shard: try_send(Add)
    Shard->>Shard: backend.on_command(Add)
    Task->>Task: poll terminated_unexpectedly every 250 ms
    Task->>Engine: dispatch_*_fabric_command(Remove)
```

`EgressManager` rules (`manager.rs`):

- A spec with a lower generation is `IgnoredStale`. The same generation is
  `AlreadyCurrent`. Each output attempt uses its registration `attempt_id` as
  the generation.
- The manager checks the shard's free command slots before it clones the
  spec. A full channel returns `CommandChannelFull`; the output records the
  error and its retry runs.
- A draining shard refuses new specs with `ShardDraining`.
- `Shutdown` is sent to every shard only if every channel has room.

`SharedFabricRuntime` creates the feed subscription, which the engine
retains. The runtime updates the shared wake list when shards change,
without exposing the list to the engine.

Feed wakes skip the manager. The sequence shows one publication.

```mermaid
sequenceDiagram
    participant Producer as Feed producer thread
    participant Wakers as FabricWakers
    participant Gate as WakeGate (per shard)
    participant Shard as EgressShardRuntime
    participant Backend as EgressShardBackend
    Producer->>Wakers: PublishSubscribers wake (publish, seal, end)
    Wakers->>Gate: FeedWakeHandle::deliver → notify()
    alt clear-to-set
        Gate->>Shard: try_send(FeedWake)
        Note over Gate,Shard: Full → record_full_delivery (one retry bit)
    else already set
        Note over Gate: coalesced, nothing sent
    end
    Shard->>Gate: take() before any head check
    Shard->>Backend: on_command(FeedWake)
    Shard->>Backend: on_ready under the ready budget
```

- `subscribe_fabric_wakes` (`runtime.rs`) registers one `FabricWakers` per
  feed on the ring's `PublishSubscribers`. No watcher task sits between the
  producer and the shards. One wake is sent at subscribe time.
- Per shard, at most one `FeedWake` is queued, plus one fallback bit when the
  channel was full. The loop services the fallback bit without a later
  publication. Neither path allocates per publish.
- The shard clears the gate before the backend reads any head. A publication
  after that read arms a new wake instead of being lost.
- `rescale` stores a new handle list in the shared `ArcSwap`, so shards that
  grow later get wakes from feeds subscribed earlier.
- A closed shard is not woken. Dropping the `FeedWakeSubscription`
  unsubscribes.

## Leaf lifecycle

Each backend tracks its real connection phase; the fabric does not impose
a second lifecycle state machine or retry timer:

| Backend | Phase type |
|---|---|
| RTMP/RTMPS | `pending_connects` → `connecting` → `RtmpFabricState::{Handshaking, Negotiating, Publishing}`; `draining_since` while closing |
| SRT | `PendingStage::{Resolving, …}` until the Owner admits the caller, then an `SrtFabricLeaf` |
| HLS PUT | `Conn::{Idle, Resolving, …}` per request connection |
| MoQ | `LeafLink` state shared with the leaf's Compio connection task |
| Sink, pipeline | Always ready; no connect phase |

The output-level lifecycle that operators see is driven by `EgressTask`, not
by a shard state:

```mermaid
stateDiagram-v2
    [*] --> Dispatched: Add enqueued
    Dispatched --> Sending: phase Sending
    Dispatched --> Failed: dispatch error or capacityRefused
    Sending --> Stopped: cancel_token (Remove sent)
    Sending --> Failed: terminated_unexpectedly or stage ended
    Failed --> Backoff: retries < RESTREAM_OUTPUT_MAX_RETRIES
    Failed --> [*]: retries exhausted
    Backoff --> Dispatched: next attempt (new generation)
    Stopped --> [*]
```

## Protocol engine contract

A protocol engine implements `ProtocolEngine` (`backend.rs`). It owns
connection-local state and advances once per visit.

```rust
fn advance(
    &mut self,
    transport: &mut Self::Transport,
    readiness: Readiness,
    feed: &Self::Feed,
    cursor: &mut FeedCursor,
    budget: WorkBudget,
) -> EngineProgress;
```

An engine must not block, spawn threads or tasks, sleep, implement its own
retry delay, or hold a shared feed or registry lock during I/O. It must stop
when the transport would block and keep any partial wire state it needs to
resume. `WorkBudget` (`policy.rs`) ends a visit when units, bytes or the time
deadline run out; a visit always gets at least one unit.

`LeafCommon::apply_progress` (`leaf.rs`) maps the result to a scheduler decision:

| `EngineProgress` | Effect on the leaf | `VisitDecision` |
|---|---|---|
| `Progress { bytes, units, wait }` | Records progress; publishes to `EgressProgressSink` | `Continue` |
| `Needs(wait)` | Parks until `wait` is satisfied | `Suspend` |
| `HandshakeComplete` | Re-anchors the cursor at the live start | `Continue` |
| `FeedOverrun` | Resynchronizes the cursor in place; counts it | `Continue` |
| `Yield` | Budget spent; requeue at the tail | `Continue` |
| `PeerClosed`, `Failed(_)` | Logged; the backend closes the leaf | `Close` |

`WaitCondition` says what a parked leaf waits for: `Feed`, `Io(Interest)` or
`FeedOrIo(Interest)`. Only `Feed` and `FeedOrIo` leaves are re-queued by a
`FeedWake`. `RecoveryCapability` lets an engine advertise
`InPlaceResync`; the default is `ReconnectOnly`.

`visit_leaf` also rejects a stale generation (`StaleGeneration`), and
`LeafCommon::advance` catches a panic inside the engine's `advance`. A panic
becomes `Failed` with reason `engine_panic`,
so only that output fails.

## Backpressure, stalls and retries

The rule is: a slow leaf stops being runnable; it does not add work or
backlog.

- A leaf retains at most its pending wire state; each backend bounds its own
  send queue. The leaf keeps its output's `LeafPolicy`, whose defaults bound
  feed lag (300 units) and time without progress (15 s).
- RTMP and SRT backends run a stall sweep at most once per second.
  `classify_stall` returns `Idle`, `Backpressured` or `Stalled` from pending
  bytes, progress age and lag. The lag ceiling applies to SRT only; RTMP
  passes 0 because a lagging TCP leaf catches up by reading.
- The sweep also writes feed lag, `backpressureReason` and protocol quality
  (`TCP_INFO` for RTMP, `srt-rs` statistics for SRT) into the output status.
- A `Stalled` leaf, a peer close or a failure closes the leaf. The backend
  sets `terminated_unexpectedly` and removes it. An explicit `Remove` never
  sets that flag.
- `Remove`, `DrainShard` and `Shutdown` drain first. RTMP and SRT leaves with
  queued bytes stay visited until the bytes flush or
  `RESTREAM_EGRESS_DRAIN_TIMEOUT_MS` (default 3 s) passes.

Retries are not a shard concern. `EgressTask` sees the flag within 250 ms,
records the error, sends `Remove` and returns. `EgressTask::run` then applies
the shared output backoff (`RESTREAM_OUTPUT_RETRY_BASE_MS` 5 s,
`RESTREAM_OUTPUT_RETRY_MAX_MS` 300 s, `RESTREAM_OUTPUT_MAX_RETRIES` 10) and
the reconciler starts a new attempt with a new generation. HLS PUT may
retry an individual failed request on a `ScheduleTimer` and reports it
through `UploadStatus`; this does not add another output-reconnect policy.

## Shard sizing and placement

Each feed has its own `EgressFabricRuntime` and shard group. A feed's pool
starts with one shard.

- **Placement.** Every fabric uses `PlacementPolicy::LeastLoaded`: the
  placement shard with the fewest live outputs, ties broken by rendezvous
  score. A live output never moves.
- **Growth.** Before an `Add`, `rescale` asks `ShardSizer` (`sizing.rs`) for
  the shard count that keeps projected busy time at 50%. Demand is measured
  CPU time per delivered bit times the feed's bitrate. Before the first
  healthy measurement it uses a cold prior at 4.8 Mbit/s: 128 outputs per
  shard (`EgressShardProfile::OutputCount`), 64 for SRT
  (`SrtOutputCount`), 10,240 for sink (`SinkOutputCount`: one shard ran
  3,458 sink outputs at 7% busy), 1,024 for pipeline
  (`PipelineOutputCount`: 128 at 2.7%), 320 for HLS PUT
  (`HlsPutOutputCount`: 512 at 34% peak). HLS PUT has no feed-rate
  forecast, so its prior prices at the reference rate. An Add also grows the
  pool until its leaf tables (`RESTREAM_EGRESS_MAX_LEAVES_PER_SHARD`, 4,096)
  hold every output. New shards serve only new outputs.
- **Admission.** For every fabric, `admit_add` refuses an `Add` if the
  chosen shard has no free leaf (`Saturated::Full`) or would run above 60%
  busy (`ADMIT_CEILING`, `Saturated::Busy`). The output reports
  `capacityRefused` and retries on its backoff; a refused pipeline output
  releases its claimed target input. Admitted outputs are never shed. A sink
  shard fills its leaf table long before its CPU.
- **Delivery.** Each shard rates its outputs once a second over a 5 s window
  (`DeliveryTracker`): RTMP by TCP-acknowledged bytes, SRT by
  SRT-acknowledged bytes, sink by the payload bytes each leaf consumed,
  pipeline by the bytes each leaf forwarded into its target, each against
  what the feed published. HLS PUT is rated by segment instead
  (`upload_policy/delivery.rs`) over 30 s: a segment the destination
  acknowledges within 6 s of its publish counts as delivered, any other as
  missed, both at the moment it resolves, so a segment in flight at a
  window's edge is no shortfall. Only windows with every output at 95% or
  more teach `ShardSizer` a demand. A pipeline output into a standby target
  input forwards nothing until that input is promoted, so its pool keeps the
  prior meanwhile.
- **Shrink.** On each reconciler tick, `resize_*_fabrics` (`Observe`) runs
  for every fabric; a runtime observes at most every 5 s. After 60 healthy
  low-load windows, a 5-minute dwell, and projected load under 40% on one
  shard fewer, new outputs stop going to the tail shard. Its thread stops
  once its last output leaves.
- **Ceiling.** The pool never exceeds `clamp(effective CPUs, 2, 8)` or
  `RESTREAM_EGRESS_SHARDS`, whichever is lower.

The SRT prior and the 60% ceiling come from a delivery-checked single-shard
test (see [SRT shard capacity](runtime-crossings.md#srt-shard-capacity)).

## Failure containment

| Failure | Blast radius | Mechanism |
|---|---|---|
| Engine panic | One output | `catch_unwind` in `LeafCommon::advance`; output closes and retries |
| Slow or dead destination | One output | Budgets, parking, `LeafPolicy` stall ceilings, stall sweep |
| Stale event after removal | None | `LeafKey` epoch; generation check in `visit_leaf` |
| Shard panic outside a visit | Outputs on that shard | `EgressShardSnapshot::panicked`; health `Panicked`; critical alert |
| Native call that blocks | Outputs on that shard | Not contained; other shards and feeds keep running |

Shards share no mutable leaf state and take no process-wide lock on the hot
path. Cross-shard contact is feed reads, wake gates, the command channel and
the snapshot mutex written once per loop iteration.

The shard thread catches panics and publishes a panicked snapshot;
commands to that dead instance fail. The next fabric resize check:

1. Releases that shard's desired outputs and marks only their shared
   progress sinks unexpectedly terminated.
2. Excludes the dead shard from placement until a replacement starts.
3. Constructs the backend on its new shard thread and refreshes feed wake
   handles.
4. Lets affected `EgressTask`s retry through the ordinary backoff path.

Reconciliation invokes recovery for every fabric kind, including fixed
pools and quiet sink, pipeline and HLS PUT feeds. Failed replacement
construction is reported and retried on the next check. Healthy siblings
are unchanged. There is no desired-output replay or socket migration.
A stalled but live shard is reported, not replaced: it still owns resources
that cannot safely be taken by another thread.

## Transport backends

### RTMP and RTMPS

- Each shard owns one Compio io_uring runtime in `CompioTcpPoller`. Shard
  construction fails if io_uring is unavailable.
- DNS runs on the process resolver (`crates/restream-engine/src/resolver.rs`),
  never on the shard thread: the backend submits each admitted `Add`/`Update`
  with the output's `resolve_timeout` as its deadline
  (`rtmp_shard_connect.rs`), and the answer (or timeout, or a full resolver
  queue) fails or completes that output's pending connect on the next media
  tick.
- Each peer starts with one non-blocking `connect(2)`. Only `EINPROGRESS`
  sockets are registered with `PollFd`. A rotating scan visits at most half
  of `RESTREAM_EGRESS_TCP_POLLER_MAX_EVENTS` pending connects per poll.
- Established sockets never enter the `PollFd` set. One receive worker and one
  transmit worker per connection use one-shot Compio operations and send
  generation-tagged completions. Read and write flags are ORed before the
  next visit.
- RTMPS uses Rustls with AWS-LC for the handshake, then requires kTLS. TLS
  1.3 prefers hybrid `X25519MLKEM768` key exchange, while the TLS 1.2/1.3
  AES-GCM cipher suites and kTLS handoff stay the same. An unsupported suite
  or missing kTLS fails the output; there is no userspace fallback. TLS 1.3
  session tickets are discarded, so session resumption is not used. Post-kTLS
  TLS 1.3 KeyUpdate is supported: rustls' kernel connection derives the next
  traffic secrets, the RX kernel key is replaced before the next record is
  read, and an `update_requested` response is sent under the old TX key before
  the new TX key is installed. Complete post-handshake frames before a
  KeyUpdate in an old-key record are processed first, while the KeyUpdate
  must be the final handshake frame and end its record (RFC 9846 sections 5.1
  and 4.7.3); any complete or partial bytes after it, a KeyUpdate that does
  not end its record, more than one received KeyUpdate per record, more than
  32 received KeyUpdates per application-data interval (the rustls
  `TemperCounters` cap), or a failed key install closes the output without
  accepting records under stale keys. TX record accounting proactively sends a
  local KeyUpdate at a conservative 2^20-record threshold, far below RFC
  9846's 2^24.5 AES-GCM limit, and gates application writes until the new key
  is installed. TLS 1.2 has no KeyUpdate, so its AES-GCM kTLS transmit
  accounting uses the same conservative 2^20-record budget (below rustls'
  2^24 limit) and closes the output before the budget can be exceeded.
  Extra trust roots are bounded by the shared PEM limits (16 certificates,
  64 KiB DER each, 256 KiB PEM).
- Raw-to-FLV payload conversion is memoized per shard
  (`SharedRtmpPayloadCache`), so outputs on one shard share converted
  `Bytes`.

Per-leaf transport buffers (`compio_tcp/stream.rs`):

| Buffer | Bound |
|---|---:|
| Queued RX (`TRANSPORT_BUFFER_CAPACITY`) | 4 KiB |
| Receive buffer (`IO_CHUNK`) | 4 KiB |
| TX staged plus in flight (`TRANSMIT_BUFFER_CAPACITY`) | 64 KiB |
| Copied-run buffer (`COPIED_RUN_CAPACITY`) | 4 KiB |

Media payload in TX staging is mostly shared `Bytes` from the feed; the
private copy is usually headers and control messages. Capacity planning must
still assume the full bound per leaf. It excludes engine, TLS and kernel
socket buffers.

### SRT

- Each shard runs one Compio runtime on its thread and at most one
  `srt_transport::compio::Owner` per address family. Each Owner owns one
  caller UDP socket, a caller pool and a fixed TX pool. No output has its own
  runtime, task, socket or Owner.
- DNS runs on the process resolver as for RTMP; a bond's hosts resolve
  concurrently under one deadline and answer as one completion: every
  address, or the first failing leg at once, without waiting for the rest.
- `Owner::connect` and `connect_bonded` return `Admitted`, `Queued` or `Full`.
  The caller pool (`RESTREAM_SRT_EGRESS_CONNECT_CONCURRENCY`, default 64,
  with an equal queue) bounds in-flight handshakes. Each output's
  `connect_timeout` (`RESTREAM_SRT_CONNECT_TIMEOUT_MS`, default 10 s) starts
  at pool admission. A late admission for an old generation is retired.
- A bonded output is one leaf and one logical caller. All legs must resolve
  to one address family. A `PeerGroupCollision` fails only that output.
- A ready batch services each Owner once under `OwnerServiceBudget`, drains
  bounded Owner event queues, then visits leaves. Each batch starts with one
  non-blocking driver poll, so a shard that never idles still reaps TX
  completions (`a_shard_that_never_parks_still_reaps_tx_completions`).
- SRT protocol timers stay inside the Owner. `wait_idle` parks in the Compio
  runtime until a command, Owner activity or the earliest Owner deadline.
- A peer or transient TX failure affects one caller. A structural Owner fault
  retires that family's leaves and keeps admission closed for the shard's
  life; the other family keeps running.
- The leaf is installed at pool admission, before the handshake. While its
  caller is `Connecting`, a visit reads no feed data and parks on write
  (`Needs(Io)`), so a handshaking leaf holds no pending bytes: the stall
  sweep reports it idle with lag 0, and it never counts toward
  `shard_saturated`. The connect deadline, not the stall bound, ends a
  handshake that does not finish. The first visit after `Connected` returns
  `HandshakeComplete`, which anchors the cursor at the live start.

The SRT shard needs a working io_uring runtime. Receive mode is chosen per
Owner under `RxModePolicy::ManagedPreferred`:

| Runtime state | Result |
|---|---|
| io_uring denied or unavailable | Shard fails: `SrtFabricShardGroupError::Backend`; no fallback runtime |
| io_uring works, no provided-buffer ring or multishot | `OwnerRxMode::RawReadiness` |
| io_uring, provided-buffer ring and `recvmsg` multishot | `OwnerRxMode::ManagedMultishot` |

Startup logs `srt egress shard runtime ready` per shard and
`srt egress owner attached` per family, with `substrate_diagnosis`
(`buffer-ring-denied-by-policy` for `EPERM`/`EACCES`,
`buffer-ring-unsupported-by-kernel` for `EINVAL`). Shutdown logs
`srt egress owner final counters`. Docker needs the shipped seccomp profile
([distribution/docker/README.md](../distribution/docker/README.md)).

### HLS PUT, MoQ, sink and pipeline

- **HLS PUT** reads segments and playlists from the pipeline's `HlsStore`.
  It uses the same `CompioTcpPoller` as RTMP and issues HTTP/1.1 requests
  (`http1.rs`). Failed requests retry on a shard timer; a rejection such as
  401 ends the output without retry.
- **MoQ** opens one Compio QUIC connection task per output on the shard's
  runtime. The engine reads the `RingFeed` and writes the hang catalog and
  media tracks. See [Runtime crossings](runtime-crossings.md#moq-crossings).
- **Sink** discards units after recording progress. It exercises the same
  manager, scheduler, cursor and status paths without a network.
- **Pipeline** publishes units into another pipeline's input in the same
  process through `RecirculationInputPublisher`. It shares
  `Arc<MediaPacket>`; nothing is serialized.

### Backend module layers

Dependencies point from higher to lower layers:

1. leaf contract: `egress::leaf`, `egress::visit`, feeds and wire helpers.
   These own cursors, progress, clocks and the end-of-visit report.
2. protocol backends: `egress::backends::*`. A backend may
   use the leaf contract and its feed; it must not import `engine` or
   `engine_*`.
3. shard runtime: `egress::shard`, `egress::manager`, `egress::runtime`.
   It owns backends and calls their visits.
4. composition: `engine_*_egress_fabric` and the factory build a backend
   with the context it needs.

Composition passes the progress sink, upload reporting and audio-routing
context to the backends at construction. A backend does not look up those
dependencies through `MediaEngine`.

## Configuration

`EgressFabricConfig::from_env` (`crates/restream-engine/src/config.rs`) parses and clamps the
`RESTREAM_EGRESS_*` variables; `validate` logs warnings for risky
combinations but never stops startup. Variables, defaults, ranges and the
warnings are listed in [Configuration](configuration.md#egress-fabric).

## Observability

Each shard publishes an `EgressShardSnapshot` once per loop iteration.
`EgressFabricRuntime::heartbeat` turns it into `EgressShardHeartbeat`, and
`MediaEngine::egress_fabric_shard_statuses`
(`engine_egress_fabric_diagnostics.rs`) merges every protocol's shards.

| Consumer | Source |
|---|---|
| `GET /metrics/system` | `src/api/telemetry/system.rs` |
| Status and resource map | `src/api/runtime_views/status.rs`, `resource_map.rs` |
| Runtime state, capacity | `src/application/runtime_state/`, `src/application/capacity.rs` |

Heartbeat health is `Healthy`, `Stalled` (no loop progress for
`SHARD_STALL_AFTER`, 10 s), `Stopped` or `Panicked`. Fields include loop
iterations, command depth and capacity, ready depth and high-water mark,
ready visits, budget exhaustions, feed resyncs, TX/RX counters, completion
counters and, for SRT, per-family Owner metrics.

Alerts (`crates/restream-health/src/alerts.rs`), keyed
`engine:egress_fabric:{protocol}:{feed}:{shard}:…`:

| Alert | Severity | Condition |
|---|---|---|
| `panicked` | Critical | Shard thread panicked |
| `stalled` | Warning | Shard state `stalled` |
| `stopped` | Warning | Shard stopped with outputs assigned |
| `command_overload` | Warning | Command depth ≥ 80% of capacity |
| `repeated_resync` | Warning | `resyncCount` ≥ 5 |

Per output, the shard writes through `EgressProgressSink` with relaxed
atomics: bytes and units sent, last progress time, resync count, feed lag,
backpressure reason, quality and the termination flag.

## Invariants and proofs

1. Each leaf is in its backend's `ReadyQueue` at most once
   (`scheduler.rs` Kani proofs).
2. A removed leaf's key never resolves again (`leaf_arena.rs` Kani proofs).
3. A visit never takes more than its unit or byte limit (`policy.rs` Kani
   proofs).
4. A stale generation cannot mutate a leaf (`visit_leaf`); the manager
   ignores stale and duplicate specs.
5. A publication after the shard reads heads is never lost
   (`tests/egress_feed_wake_loom.rs`, `shard/tests/feed_wake.rs`).
6. An engine panic fails only its output
   (`panicking_leaf_fails_alone_and_its_shard_keeps_serving_the_others`).
7. A blocked leaf does not starve a ready one on the same shard
   (`shard/tests/leaf_isolation.rs`).
8. Publication never waits for a shard; a full channel leaves one fallback
   bit, not a blocked producer.
9. A cursor never pins feed entries; overrun moves the leaf to the live
   start.
10. A live output never changes shard; resizing affects new outputs only.
11. Backends are built, used and dropped on their shard thread (`!Send`).

The visit cost has a micro-benchmark, `crates/restream-engine/benches/egress_visit.rs`. Proof
selection is described in [Concurrency proofing](concurrency-proofing.md).
