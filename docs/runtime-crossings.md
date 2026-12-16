# Runtime crossings

This page lists every place media or protocol work crosses between execution
contexts: Tokio CONTROL, the Compio owners, the media executor, egress shards
and FFmpeg threads. Each row gives the mechanism, rate, bound and a verdict.
Row IDs are stable; source comments cite them.

Verdicts:

- **Justified**: the crossing buys ownership, isolation or backpressure that
  is worth its cost.
- **No media crossing**: media stays on one context; only lifecycle or
  telemetry crosses.
- **Open**: plausibly material at scale; the measurement that decides it is
  named.

## Contents

- [Execution contexts](#execution-contexts)
- [Media crossings](#media-crossings)
- [MoQ crossings](#moq-crossings)
- [Control and wake crossings](#control-and-wake-crossings)
- [Observability crossings](#observability-crossings)
- [Measurements](#measurements)

## Execution contexts

| Context | Threads | Runs |
|---|---|---|
| Tokio CONTROL | `restream-tokio` workers | API, DB, reconciler, pipeline and session lifecycle, HTTP HLS serving and push requests, Reqwest HLS PUT fallback, diagnostic RTMP play reader |
| RTMP ingress | `restream-rtmp-compio-owner-N` (`RESTREAM_RTMP_INGRESS_OWNERS`, default 1) | RTMP parse and publish to completion; direct RTMP play sockets |
| SRT ingress | `srt-in-PORT[-N]` (`RESTREAM_SRT_INGRESS_OWNERS`, default 1) | SRT receive, TS demux and publish to completion; direct SRT play |
| MoQ ingest | `moq-ingest` (one Compio runtime) | MoQ/QUIC and WebTransport sessions, handshake, CMAF demux, publish, listener-side viewer sessions |
| MoQ origin | `moq-origin` (one Compio runtime) | served generations, source-ring pumps, track-set watchers and shared-`Bytes` fanout to listener-side viewer sessions |
| Media executor | `restream-media` (fixed pool, `RESTREAM_MEDIA_WORKERS`) | Shared SRT TS muxing, audio routers, HLS segmenting, recording feed, file ingest demux, HLS push/pull assembly |
| Egress shards | `egress-shard-N` (one Compio runtime each) | RTMP/RTMPS, SRT, HLS PUT, MoQ, sink and pipeline leaves ([Egress architecture](egress-architecture.md)) |
| Name resolution | `dns-resolve` (16 available, one replaced when its lookup passes the 500 ms slow threshold, at most 128; one process pool) and `dns-deadline` (`crates/restream-engine/src/resolver.rs`) | Blocking `getaddrinfo` for every hostname: egress (RTMP, SRT, HLS PUT, MoQ), HLS pull, SRT caller |
| FFmpeg | `restream-ffin`, `restream-ffout` per child | Child stdin writes and stdout demux |
| Disk | Guarded writer threads | Recording file writes |

The diagram shows where media enters a ring and how it leaves. Labels are row
IDs.

```mermaid
flowchart LR
    RtmpIn["restream-rtmp-compio-owner-N"] -->|C1| Ring[("RingBuffer")]
    SrtIn["srt-in-PORT"] -->|C3| Ring
    MoqIn["moq-ingest"] -->|MQ3| Ring
    Ring -->|MQ5| MoqOrigin["moq-origin"]
    Media["restream-media"] -->|C11, C14| Ring
    Ring -->|C4| Mux["SharedTsMux on restream-media"]
    Mux --> Ts[("TsChunkRing")]
    Ring -->|C8| Ff["restream-ffin / restream-ffout"]
    Ff --> Ring
    Ring -->|C9| Store[("HlsStore")]
    Ring -->|C5, W1| Shards["egress-shard-N"]
    Ts -->|W1| Shards
    Store -->|C13| Shards
    Control["Tokio CONTROL"] -->|W2| Shards
    Shards -->|W3| Control
```

"Off Tokio" on this page means off CONTROL. The media executor is a separate
Tokio runtime with a fixed worker count (`crates/restream-engine/src/executor.rs`).

## Media crossings

| # | Crossing | Mechanism | Rate | Bound | Verdict |
|---|---|---|---|---|---|
| C1 | RTMP publish: ingress owner → ring | The owner parses each message and runs `RtmpPublisherMedia` inline: sequence-header cache, timestamp mapping, input gate, GOP cache, ring publish. The CONTROL session receives lifecycle commands, the one-time `RtmpControlCommand::MediaProbe` and quality reports | lifecycle per session | no media on the control channel | **No media crossing.** |
| C2 | Direct RTMP play: CONTROL session ↔ ingress owner | `PlayNext` request; oneshot reply with ≤ 32 `Arc<MediaPacket>` (`MEDIA_PULL_BURST_PACKETS`) in a recycled `Vec` | one round trip per burst; a burst can be one packet at the live edge | one outstanding burst per player | **Justified.** Diagnostic path, not production fan-out. It must play with ffplay/ffmpeg and must not disturb the publish path. |
| C3 | SRT publish: ingress Owner → ring | Each payload is demuxed, gated, timestamp-mapped, GOP-cached and published on the Owner thread (`crates/restream-engine/src/srt/ingress_media.rs`). Owner↔CONTROL bridges carry connect/auth, the one-time probe, disconnect, and a lossy quality feed | lifecycle per session | no media on the bridges | **No media crossing.** Avoid unnecessary allocations on the Owner thread; ring publication currently wraps each packet in a new `Arc<MediaPacket>`. |
| C4 | Ring → SRT egress: shared TS muxer | `start_shared_ts_muxer` runs as `MediaServiceClass::SharedTsMux` on `restream-media`. It reads the ring in bounded bursts, writes `TsChunkRing` and yields. One muxer per `(pipeline, stage key)`; with `RESTREAM_SRT_EGRESS_MUXER_MAX_OUTPUTS_PER_SHARD` > 0 a feed's outputs split across up to `RESTREAM_SRT_EGRESS_MUXER_MAX_SHARDS` (64) muxers | per packet, once per muxer, not per output | TS ring capacity | **Justified.** Mux cost scales with feeds, not outputs. |
| C5 | Ring → RTMP/RTMPS egress | Shards read `RingFeed` by cursor. Raw→FLV conversion is memoized per shard (`SharedRtmpPayloadCache`, 64 entries); a lagging output may reconvert after eviction | no per-packet crossing; wakes only (W1) | ring capacity; per-leaf cursor | **Justified.** |
| C7 | Direct SRT play | The SRT ingress Owner refills each reader's `TsChunkReader` and sends through the peer; window pressure defers (≤ 32 per peer) or disconnects | per TS chunk per player | per-peer deferral bound | **No media crossing** on CONTROL. Diagnostic only; checked by the `direct-play` CI shard. |
| C8 | Ring ↔ FFmpeg stage | `restream-ffin` pulls the source ring through `StageInputPump::into_queue_refill` (`StageInputRefill::refill`) and writes the child's stdin. `restream-ffout` demuxes stdout with `TsDemuxer` into the output ring | per packet | pipe backpressure | **No media crossing** on CONTROL. The CONTROL stage task only waits for cancel or end. |
| C9 | Ring → HLS segmenter | TS and fMP4 segmenting run on `restream-media`. CONTROL registers the lifecycle and observes failure; dropping CONTROL cancels but lets media flush the last segment | per packet, once per pipeline or rendition | packet bursts; one open segment; store limits retained segments | **Justified.** HTTP serving stays on CONTROL. |
| C10 | Ring → recording | `feed_recording` (`MediaServiceClass::Recording`) pulls the ring into a bounded `MemoryQueue`, yielding per burst; a guarded OS thread writes the file | per packet, once per recording | `MemoryQueue` capacity | **Justified.** Benchmarked by `crates/restream-engine/benches/byte_queue_throughput.rs`. |
| C11 | External file ingest: child stdout → ring | The stdout pipe is detached from CONTROL and pumped as `MediaServiceClass::FileIngest`; `TsDemuxer`, timestamp continuity, gate and publish stay on `restream-media` | per read burst | 64 KiB read buffer; ring capacity | **No media crossing** on CONTROL. |
| C12 | Source ring → audio router → output ring | `start_audio_router` runs as `MediaServiceClass::AudioRouter` on `restream-media` (`crates/restream-engine/src/stage_runtime.rs`) | per audio packet | ring capacity | **No media crossing** on CONTROL. |
| C13 | HLS store → HLS PUT egress | The segmenter publishes to `HlsStore`; a publication subscription wakes the HLS PUT shards directly (`engine_hls_egress_fabric.rs`). Fallback: the CONTROL Reqwest uploader (`crates/restream-engine/src/hls_upload.rs`) when `RESTREAM_HLS_PUT_FABRIC` is off or HTTPS lacks kTLS | per segment and playlist | store retention; shard leaf capacity | **Justified.** |
| C14 | HTTP HLS push ingest → ring | CONTROL accepts each PUT/POST and queues the object on a two-slot channel (`OBJECT_QUEUE`) to the session's `MediaServiceClass::HlsIngest` assembler on `restream-media`, which demuxes and publishes. Playlist parsing runs on `spawn_blocking` | per object | 2 queued objects per session; per-key upload slots | **Justified.** |
| C15 | HLS pull ingest → ring | A CONTROL fetch task downloads playlists and segments; parsing runs on `spawn_blocking`; segments feed the same assembler path as C14 | per playlist and segment | as C14 | **Justified.** |
| C16 | Pipeline recirculation: source ring → target ring | A pipeline shard reads `RingFeed` and calls `RecirculationInputPublisher::publish` into the target pipeline's ring, sharing `Arc<MediaPacket>` | per packet, on the shard | ring capacity; shard budgets | **Justified.** No serialization. |

## MoQ crossings

MoQ (moq-lite and IETF MOQT via `moq-net`, hang and MSF catalogs) runs over
Compio QUIC: the leaf transport in `crates/restream-engine/src/moq_transport/`,
ingest and the local origin in `crates/restream-engine/src/moq/`, and relay
output in `crates/restream-engine/src/egress/backends/moq/`. The ingest
listener's transport sessions and frame conversion run on `moq-ingest`; served
origin generations, source-ring pumps and track-set watchers run on the
dedicated `moq-origin` owner, reached over one bounded attach command channel
and a one-slot last-viewer retire wake. Relay output (`moqt://`) runs on
egress shards. No MoQ media runs on CONTROL.

| # | Crossing | Mechanism | Rate | Bound | Verdict |
|---|---|---|---|---|---|
| MQ1 | Listener start and stop | `listener::start` spawns `moq-origin` and `moq-ingest`, each with its own Compio runtime, and waits for both ready (origin first, then the bound endpoint) on oneshots. A failed start cancels the shared run token, awaits both sentinels and joins both threads before returning. Shutdown cancels one shared `CancellationToken`; the listener drains sessions for up to 1 s and the origin drains viewer grants and in-flight attaches for up to 1 s. Either thread ending cancels the other; `MoqListener::run` returns only after both threads end | once per process | — | **Justified.** |
| MQ2 | Publisher admission and probe: `moq-ingest` → CONTROL → `moq-ingest` | `TokioLifecycle::admit` and `apply_probe` spawn CONTROL tasks and return `Admission` or a replacement ring on a oneshot; `finish` is fire-and-forget at disconnect | once per session; probe at most once | `RESTREAM_MOQ_MAX_CONNECTIONS` (64); probe hold 4 MiB / 2 s | **Justified.** |
| MQ3 | MoQ track → ring | Track pumps run as futures inside the session on `moq-ingest`. `IngestTrack::push` converts hang frames or demuxes CMAF fragments; `PublisherMedia` gates, maps timestamps and publishes | per frame | 16 MiB per frame; CMAF init ≤ 1 MiB; ≤ 1 video and ≤ 8 AAC tracks | **No media crossing.** |
| MQ4 | Origin attach: `moq-ingest` ↔ `moq-origin` (with engine lookups) | The listener admits the token, then sends `OriginCommand::Attach { pipeline_id, reply }` over a bounded `flume` channel (`max_connections.max(1)`). The owner spawns one per-attach task under a panic boundary; `Origin::attach` resolves the pipeline through the runtime-agnostic engine locks (per-pipeline attach lock before selection) and replies with a `Send` `OriginSession` (broadcast `Consumer`, closed token, shared viewer count and retire wake sender). The listener completes the paused handshake on its own transport task | one per viewer; queue bounded by `max_connections`, viewer slots by `origin_max_viewers` | `RESTREAM_MOQ_ORIGIN_MAX_VIEWERS` (64); `RESTREAM_MOQ_MAX_CONNECTIONS` command slots; attach can wait without blocking either owner | **Justified.** |
| MQ5 | Ring → local origin → viewer sessions | The ring's publication subscriber calls `ChannelWake::wake` on the producer thread (`flume::bounded(1)`, `try_send`). One Compio pump per served pipeline on `moq-origin` reads the ring in batches and writes shared-`Bytes` hang frames; moq-net fans those frames to the listener-side viewer sessions without copying payloads | per publication, coalesced; per frame fanout | 1 queued wake per pipeline; 64 units / ~1 MiB per pump batch; broadcast cache about two GOPs (latest group retained) and per-viewer broadcast flow control | **Justified.** Payload bytes cross as immutable shared `Bytes`. |
| MQ6 | Output control: CONTROL → MoQ shard | `run_moq_fabric` installs a `MoqPublishStartup` in `SharedMoqStartupSource`, then dispatches `Add`; `Remove` at the end. Same command channel as W2 | per output attempt | W2 | **Justified.** |
| MQ7 | Ring → MoQ relay egress | Feed wakes as W1. `MoqShardBackend` visits leaves; `MoqEngine` reads `RingFeed` and writes the broadcast. Each output has one Compio connection task on the shard runtime, linked by `LeafLink` | per bounded visit | `RESTREAM_EGRESS_VISIT_MAX_UNITS` and `_BYTES` per visit (the publisher does not check the time budget); one connection task per output | **No media crossing.** |
| MQ8 | MoQ relay DNS | The connection task awaits `Resolver::resolve` (W5); IP literals skip the pool | per connect | 5 s deadline (`DEFAULT_RESOLVE_TIMEOUT`) | **Justified.** As W5. |
| MQ9 | Viewer leave / generation retirement: `moq-ingest` → `moq-origin` | `OriginSession::drop` releases a packed atomic viewer count; the last viewer sets its retire bit and does a non-blocking `try_send(())` on the origin's shared one-slot retire wake (one `flume::bounded(1)` channel for all generations). The owner drains every retired generation in one pass before each command and on the wake, closing and removing them | once per viewer leave; last-viewer leaves coalesce to at most one queued wake process-wide per origin owner | one retire bit per generation and one process-wide queued wake; no media payload | **Justified.** No owner waits on a full channel; a full wake already has a pending signal |

## Control and wake crossings

| # | Crossing | Mechanism | Rate | Verdict |
|---|---|---|---|---|
| W1 | Feed wake: producer → egress shards | The producer calls the ring's `PublishSubscribers` after each publish batch, seal and end of stream. `subscribe_fabric_wakes` registers one `FabricWakers` per feed, which calls `FeedWakeHandle::deliver` per shard: a `WakeGate` swap, then `try_send(FeedWake)` only on clear-to-set. A full channel leaves one fallback bit. The shard clears the gate before reading heads | per publication: two `ArcSwap` loads plus one gate swap per shard; ≤ 1 queued wake + 1 fallback bit per shard | **Justified.** No watcher task between producer and shard. |
| W2 | Egress commands: CONTROL → shard | Bounded flume channel per shard (`RESTREAM_EGRESS_COMMAND_CAPACITY`, default 1024); the manager checks free slots before sending | per add, update, remove | **Justified.** |
| W3 | Egress progress and quality: shard → CONTROL/API | `EgressProgressSink`: relaxed atomics per visit; `Mutex<PublisherQuality>` and backpressure reason written by the stall sweep at most once per second per leaf; `terminated_unexpectedly` polled by `EgressTask` every 250 ms | ≤ 1 Hz per leaf for quality | **Justified.** |
| W4 | SRT Owner events inside a shard | Owner event and failure queues drained per ready batch (`SrtOwners::drain_events`, ≤ 64 per pass). The Owner runs on the shard's own thread and runtime, so this is not a thread crossing; results reach CONTROL through W3 | connection and failure events | **No media crossing.** |
| W5 | Name resolution: shard or task → resolver → caller | One process resolver (`crate::resolver`): 16 available `dns-resolve` threads, a 1024-name queue, concurrent lookups of one `(host, port)` sharing one `getaddrinfo`. Shards call `Resolver::submit` with a completion that pushes into their own unbounded completion queue, drained on the media tick; async callers (HLS pull, SRT caller, MoQ) await `Resolver::resolve`. The `dns-deadline` thread answers each request at its deadline (`LeafPolicy::resolve_timeout` for egress, 5 s otherwise) even while the lookup still runs. It also marks a lookup still running past its slow threshold (500 ms, or half the time its earliest caller had left when it started, if shorter) hung and starts a replacement thread (at most 128 in total); a hung thread exits when its lookup returns if 16 are available without it. A full queue answers `Overflow` at once. No shard owns a resolver thread, and nothing joins one | per connect or retry | **Justified.** Blocking `getaddrinfo` stays off Tokio workers, Owners and shard threads; a hung name holds one thread that is replaced after the slow threshold, so other names keep 16 threads until the 128-thread cap, and fails only its own callers at their deadlines. |
| W6 | Engine lifecycle events → CONTROL | A bounded queue feeds persistence and convergence without waiting for space. A full or closed sink counts the drop; a separate coalescing wake lets the consumer reconcile and refresh from current state even if no later event arrives | per lifecycle event; 1,000 queued events + one pending wake | **Justified.** No media crossing. |

## Observability crossings

| # | Crossing | Current state | Verdict |
|---|---|---|---|
| O1 | API → host and process sampling (`/metrics/system`, status, resource map, agent context) | One long-lived sampler (`system_sampling::sampled_system`) refreshes host CPU (a real delta), memory, and only Restream and its children (`/proc/self/task/*/children`). If child lists cannot be read it refreshes all processes with minimal fields. Sampling runs on the requesting CONTROL worker | **Justified.** |
| O2 | API observation cost (health, telemetry) | `/api/v1/engine/health` serializes typed views with no `Value` tree; `sample_host_settings` is cached for 15 s. Telemetry endpoints and the summary view still build `serde_json::Value` trees (`egress_runtime_json`), so their cost grows with output count. The capacity harness reads one fixed-shape `GET /api/v1/measure` per sample instead. The API reads what shards publish and sends no shard commands | **Open.** Remaining cost is payload size per output; `benches/api_health.rs` measures it. |

## Measurements

Numbers that set a current default or decision. The full data is in the
commit that recorded it.

### SRT ingress Owner cost

One SRT ingress Owner costs about 1.8% of a core per 8 Mbit/s publisher. A
second Owner lifted the per-Owner ceiling about 20%, not 2×, so
`RESTREAM_SRT_INGRESS_OWNERS` defaults to 1.

### SRT shard capacity

One SRT shard (one 4 Mbit/s feed, delivery-checked) delivered every output up
to 64 at 19–51% busy and began losing outputs at 96 (62% busy). This sets the
SRT cold prior (64 outputs per shard) and the 60% admission ceiling in
`crates/restream-engine/src/egress/sizing.rs`. A second-host 4 Mbit/s loopback
check delivered all 64 outputs just below 60% shard CPU. It also delivered
all 96, but above that ceiling. Sender pressure and retransmissions mean
this is delivery evidence, not a loss-free baseline.

On the second host, a separate startup test withheld SRT sink traffic for
four seconds after the first dropped datagram. With 96 destinations on one
shard, the default caller limit of 64 reached 64 in flight and 32 queued.
The comparison limit of 16 reached 16 in flight and 16 queued. Both arms
recovered and delivered to all 96 destinations after traffic resumed. This
checks caller-pool queueing and recovery, not sustained throughput or API
mutation capacity. The defaults are unchanged.

### CPU affinity

Pinning CONTROL, MEDIA and hot threads to separate CPUs doubled shard
run-queue wait for about 10% less process CPU, so threads keep shared affinity
(`cargo xtask harness-segregated` reproduces the split arm).

### Per-feed shard isolation

Each extra SRT feed adds about 5% shard CPU, 2.4 threads and 15 MB, against
about 0.7% shard CPU per extra output on one feed. A host-level shared SRT pool
cut that cost but let one Owner fault fail several feeds, so production keeps
one shard group per feed.
