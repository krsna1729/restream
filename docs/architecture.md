# Architecture

Restream is one Rust process. It owns the control plane (API, dashboard,
SQLite state, reconciler) and the production media path (ingest, packet rings,
shared stages, egress). FFmpeg runs as child processes for codec work.
MediaMTX is a peer in the live test harness only; Restream does not need it.

## Contents

- [Restream at a glance](#restream-at-a-glance)
- [Workspace layout](#workspace-layout)
- [Runtime ownership](#runtime-ownership)
- [Input selection](#input-selection)
- [Packets, rings and containers](#packets-rings-and-containers)
- [Engine module layers](#engine-module-layers)
- [Shared processing stages](#shared-processing-stages)
- [Lifecycle and recovery](#lifecycle-and-recovery)
- [State and authentication](#state-and-authentication)
- [Dataplane invariants](#dataplane-invariants)
- [Layer ownership](#layer-ownership)
- [Key source areas](#key-source-areas)

## Restream at a glance

The data plane moves media from ingest listeners to outputs. Each pipeline
has one source `RingBuffer`. Shared stages read it and write their own rings.
The egress fabric reads rings and sends to destinations.

This diagram shows the media path from each ingest protocol to each output
kind.

```mermaid
flowchart LR
    subgraph Ingest
        Rtmp["RTMP<br/>RtmpPublisherMedia"]
        Srt["SRT<br/>srt::ingress_owner"]
        HlsPush["HLS push<br/>HlsIngest session"]
        HlsPull["HLS pull<br/>HlsPullTask"]
        Moq["MoQ<br/>MoqIngestServer"]
        File["File<br/>external_file_ingest"]
    end
    HlsPull --> HlsPush
    Gate["Input gate<br/>InputPacketGate"]
    Rtmp & Srt & HlsPush & Moq & File --> Gate
    Gate --> Source[("Source RingBuffer")]
    subgraph Stages["Shared stages"]
        Ffmpeg["FFmpeg transcode<br/>external_transcoder"]
        Audio["Audio router<br/>audio_router"]
        TsMux["Shared TS mux<br/>TsMuxer to TsChunkRing"]
    end
    Source --> Ffmpeg & Audio & TsMux
    Source --> Segmenter["HLS segmenter<br/>HlsStore"]
    Ffmpeg & Audio --> StageRing[("Stage RingBuffer")]
    StageRing --> TsMux & Segmenter
    Fabric["Egress fabric<br/>EgressFabricRuntime"]
    Source & StageRing & TsMux & Segmenter --> Fabric
    Fabric --> OutRtmp["RTMP / RTMPS"] & OutSrt["SRT"] & OutHls["HLS PUT"]
    Fabric --> OutMoq["MoQ relay"] & Sink["Sink"] & Pipe["Pipeline<br/>recirculation"]
    Pipe -. "another pipeline's input" .-> Gate
```

| Ingest | Entry | Container in |
|---|---|---|
| RTMP | TCP listener, default port 1935 | FLV tags |
| SRT | UDP listener, default port 10080 | MPEG-TS |
| HLS push | `PUT`/`POST` under `/ingest/hls/{stream_key}/` on the HTTP port | MPEG-TS or fMP4 segments |
| HLS pull | Restream fetches a remote live playlist | MPEG-TS or fMP4 segments |
| MoQ | QUIC or WebTransport listener; off unless `RESTREAM_MOQ_INGEST_LISTEN` is set | moq-lite or IETF MOQT; hang/MSF catalogs, LOC/legacy/CMAF media |
| File | FFmpeg child reads a media-library file | MPEG-TS on a pipe |

Outputs are `ProtocolSpec` values (`crates/restream-engine/src/egress/command.rs`): `Rtmp`
(with `tls` for RTMPS), `Srt`, `HlsPut`, `Moq`, `Sink` (discard, for load
tests) and `Pipeline` (publish into another pipeline's input). Recording and
HLS preview also read the rings; they are not fabric outputs. The MoQ origin
serves pipelines to direct subscribers from a dedicated `moq-origin` Owner
thread (`restream_engine::moq::origin`): viewer transport sessions stay on
`moq-ingest`, reach origin state through a bounded attach command channel and
share immutable payload `Bytes`. A viewer slot is owned by its `OriginGrant`
and released by RAII drop; the last `OriginSession` leaving a generation sets
its retire flag and wakes the owner over the shared one-slot retire wake to
close and remove that generation. `moq-net` drives moq-lite and IETF MOQT sessions on the existing
`!Send` owner. `moq-mux` supplies dual hang/MSF catalogs and write-through
grouping; published LOC frames share one allocation across subscribers and
broadcast cache byte budgets follow recent group sizes.

The control plane decides what runs. It never carries media packets.

This diagram shows how a change travels from a user to the media engine.

```mermaid
flowchart LR
    Ui["Web UI<br/>web/ts/control-room"] -->|"HTTP, SSE"| Api["axum router<br/>api::router"]
    Mcp["restream-mcp sidecar"] -->|HTTP| Api
    Api --> Agent["Agent plane<br/>restream-agent"]
    Api --> App["application services"]
    Agent --> App
    App --> Db[("SQLite<br/>db")]
    App -->|"ReconcileRequests"| Rec["Reconciler"]
    Rec --> Db
    Rec --> Engine["MediaEngine"]
    Engine -->|"lifecycle events"| Hub["StateHub"]
    Hub -->|SSE| Api
```

The API persists desired state in SQLite and asks for a reconcile pass. The
reconciler compares the rows with the engine's runtime state and starts,
stops or retries media work. See
[Lifecycle and recovery](#lifecycle-and-recovery).

## Workspace layout

The root `Cargo.toml` defines sixteen packages: the `restream` application,
thirteen library crates under `crates/restream-*`, and the `test_harness` and
`xtask` command packages. They share one `Cargo.lock`; all are default
workspace members. These are source and compilation boundaries, not separate
services or additional thread families.

Arrows below are direct workspace dependencies from the manifests; dashed
arrows are optional dependencies enabled by a Cargo feature. External
dependencies and runtime interactions are not edges in this graph.

```mermaid
flowchart TD
    Harness["test_harness"] --> App["restream: src/"]
    Harness --> Engine
    Harness --> Domain
    Harness --> Sync
    Harness --> Http
    App --> Engine["restream-engine"]
    App --> Health["restream-health"]
    Health --> Domain
    Health --> Sync
    App -.->|"agent-plane"| Agent["restream-agent"]
    App -.->|"agent-plane"| Contract["restream-agent-contract"]
    Agent --> Contract
    Agent --> Health
    Agent --> Domain
    Agent --> Sync
    App -.->|"mcp-core"| Mcp["restream-mcp"]
    Mcp --> Contract
    Mcp --> Http
    Contract --> Domain
    App --> Core["restream-core"]
    App --> Domain["restream-domain"]
    App --> Sync["restream-sync"]
    App --> Ts["restream-mpegts"]
    App --> Rtmp["restream-rtmp"]
    App --> Srt["restream-srt"]
    App --> Moq["restream-moq"]
    App --> Http["restream-http"]
    Engine --> Core
    Engine --> Domain
    Engine --> Sync
    Engine --> Ts
    Engine --> Rtmp
    Engine --> Srt
    Engine --> Moq
    Engine --> Http
    Domain --> Core
    Sync --> Core
    Ts --> Core
    Rtmp --> Core
    Rtmp --> Sync
    Srt --> Sync
    Moq --> Core
    Xtask["xtask: no workspace dependencies"]
```

The harness imports the root library and the engine plus the domain
vocabulary, the poison-tolerant lock helpers and the HTTP client constructor;
it does not directly depend on the core package. `xtask` invokes repository
commands and tools rather than linking the application. The root application
depends on the engine, the health crate and the eight libraries below them
(and, by Cargo feature, on the agent contract and MCP crates), so checking a
leaf package does not validate its downstream integration.

### Package boundaries and runtime seams

- **Media vocabulary:** `restream-core` owns `MediaPacket`, metadata, frame
  units, `VideoCodecKind` and canonical codec parsers/converters. Its external
  dependencies are `bytes`, `serde` and `memchr`; it has no network runtime.
- **Domain and planning:** `restream-domain` owns the `domain` vocabulary
  (IDs, desired state, output specs, stage identity), the persisted catalog
  records in `models` (`Pipeline`, `Output`, `Job`, `Ingest`), the `runtime`
  state contracts and the pure `planner`. It depends on core, `serde` and
  `url`; its `ts` feature adds the dashboard TypeScript export derives.
- **Shared transport:** `restream-sync` owns the packet `RingBuffer`, readers,
  subscriber wakes and recording `MemoryQueue`. It depends on core types,
  ArcSwap and Tokio synchronization utilities; its package boundary is not a
  dedicated runtime.
- **Protocol utilities:** `restream-mpegts` owns container mux/demux.
  `restream-rtmp` owns RTMP session/encoding state, FLV handling and payload
  caches; listener admission and the Compio socket drivers stay in the engine.
  `restream-srt` owns call/connect specifications, address-family helpers,
  send outcomes and statistics; it depends on the Compio-enabled `srt-transport`.
  The engine owns the SRT listeners, admission and egress Owner lifecycle.
- **MoQ helpers:** `restream-moq` owns catalog/media conversion, budgets,
  tokens, URLs and TLS/QUIC configuration builders. It has Compio/QUIC,
  `moq-net`, `hang`, Reqwest and Rustls dependencies; it is not
  a dependency-free wire codec. The actual endpoints, transport/session drivers,
  ingest, origin and egress lifecycle remain in the engine:
  `crates/restream-engine/src/moq/` (ingest, origin),
  `crates/restream-engine/src/moq_transport/` and
  `crates/restream-engine/src/egress/backends/moq/` (egress).
- **HTTP clients:** `restream-http` is the one constructor of `reqwest`
  clients (`client`, `client_builder`, `client_builder_with_pem_roots`,
  `client_builder_with_tls`). Each hands reqwest a finished rustls config
  (AWS-LC; webpki-roots plus any caller roots), so no client needs a
  process-default crypto provider or reads the platform trust store.
  `clippy.toml` bans reqwest's own constructors and its root and TLS-backend
  builder methods elsewhere.
- **TLS provider:** Outbound HTTPS, RTMPS, and MoQ/QUIC use explicit AWS-LC
  providers. TLS 1.3 prefers hybrid `X25519MLKEM768` key exchange and still
  interoperates with classical-only peers. This changes key exchange, not
  certificate authentication, and keeps TLS 1.2 available where it was
  already supported. Certificate chains and PEM root bundles share the
  `restream_core::pem_limits` bounds (16 certificates for a chain, 512 for a
  CA trust bundle, 64 KiB DER each, 2 MiB PEM) before parsing. Compio 0.19 still needs its `ring` feature for QUIC
  endpoint helpers, ALPN inspection and token crypto; it does not choose the
  TLS session provider. `ring` also remains for Web Push, webhook HMAC and
  Reqwest's unused platform-verifier path.
  The Axum dashboard serves HTTP; any external HTTPS reverse proxy owns its
  own TLS and needs a separate provider policy.
- **Media engine:** `restream-engine` (`crates/restream-engine/src/`, library
  `restream_engine`) owns `MediaEngine`, pipeline admission, stages, input
  selection, shard lifecycle, thread-affine transport integration, the
  engine's `EngineConfig`, and the checked-in test fixtures. It depends on
  every library above and on no HTTP or persistence crate (`axum` is a
  test-only dependency; no `sqlx`). Its `test-support` feature builds the
  media test helpers for dependents' tests, `ts` the TypeScript export
  derives, and `egress-test-driver` / `srt-shard-bench` the benchmark seams.
- **Health assessment:** `restream-health` owns the typed alerts derived from
  the health snapshot (`alerts`, `AlertTracker`), the per-output `diagnosis`
  shared by alerts and the runtime state, and per-destination
  `destination_baselines`. It is pure derivation and owns its alert
  thresholds; it depends on `restream-domain` for the egress staleness rule
  (`EGRESS_PROGRESS_STALE_MS`) and on `restream-sync` for lock helpers. Its
  `ts` feature adds the TypeScript export derives for `Diagnosis`.
- **Agent contract and MCP sidecar:** `restream-agent-contract` owns the agent
  request types, `AgentBackend`, errors and the agent tool list; it depends on
  the domain vocabulary, `serde` and `serde_json` only. `restream-mcp` owns
  the MCP tool catalog, handlers, transports, the HTTP backend and the
  `restream-mcp` binary; it reaches the product over HTTP and does not depend
  on `restream` (its build-identity test uses it as a dev-dependency). The
  root `mcp-*` features enable it so one build produces both binaries.
- **Agent plane:** `restream-agent` owns redacted context, investigation,
  planning, validation, graph/topology previews and verification gates
  (`plane`) and, with its `agent-execution` feature, the approval-gated
  operation store (`execution`). It depends on the contract, domain, health
  and sync crates, never on `restream` or `restream-engine`; the authenticated
  handlers, apply/verify against persistence and the runtime stay in
  `src/api/agent/`. The product's `agent-plane` feature links it and
  `agent-execution` enables its execution feature, so `--no-default-features`
  still compiles it out.
- **Application integration:** `src/api/` owns HTTP/authentication and SSE.
  `src/application/` owns orchestration and `reconcile.rs`; `src/db/` owns SQL.
  `src/infrastructure/` owns bootstrap, service wiring and adapters.

Application callers, benchmarks and fuzz targets import shared types and
protocol helpers directly from their owning crates. There are no forwarding
`restream_engine::packet`, `ring_buffer`, `byte_queue` or `mpegts`
modules. `crates/restream-engine/src/codec/` retains application TS conversion and caption
adapters; the RTMP, SRT and MoQ engine modules retain endpoint admission,
transport ownership and lifecycle integration.
Implementation tests live with their owning crates; application and live
consumer tests remain in the root. [Testing](testing.md#rust-test-suite)
lists the package and consumer-suite distinction.

The frontend remains React/TypeScript under `web/ts/`, built with Node/Vite
into generated `public/` assets. Repository workflows (harness, release,
qualification, containers, setup, fetches, fixtures, Git hooks)
are `cargo xtask` commands in `crates/xtask`. Three shell entrypoints remain
because they run before Rust exists or in the compilerless runtime image:
`scripts/dev/bootstrap.sh`, `scripts/dev/bootstrap-runtime.sh` and
`scripts/ci/install-system-deps.sh`.

## Runtime ownership

Each kind of work has one execution class. Ingest media never takes a
per-packet hop through Tokio. Codec work never runs on an I/O reactor.

This diagram shows which thread family runs which component.

```mermaid
flowchart TD
    subgraph Control["CONTROL: Tokio, restream-tokio"]
        C1["axum API, Reconciler"]
        C2["Ingest auth and lifecycle actors"]
        C3["HlsPullTask, FFmpeg and ffprobe child supervision"]
        C4["Blocking pool: password hashing"]
    end
    subgraph Media["MEDIA: Tokio, restream-media"]
        M1["Shared TS mux, HLS segmenters"]
        M2["Recording mux, audio router"]
        M3["HLS push sessions, file-ingest demux"]
    end
    subgraph Compio["Compio owner threads"]
        O1["restream-rtmp-compio-owner-N"]
        O2["srt-in-PORT"]
        O3["moq-ingest"]
        O4["egress-shard-N fabric shards"]
        O5["moq-origin"]
    end
    subgraph Os["Dedicated OS threads"]
        T1["restream-ffin, restream-ffout"]
        T2["Recording TS writer"]
        T3["dns-resolve pool, dns-deadline"]
    end
    Child["FFmpeg child processes"]
    T1 <-->|pipes| Child
    C3 -.->|supervises| Child
```

| Class | Threads | Default size | Override | Owns |
|---|---|---|---|---|
| CONTROL | `restream-tokio` | all CPUs up to 2, else `ceil(C/3)` in `[2, 8]` | `RESTREAM_TOKIO_WORKER_THREADS` | API, reconciler, database, auth, ingest lifecycle, HLS pull fetches, child supervision |
| MEDIA | `restream-media` | `clamp(C, 1, 4)` | `RESTREAM_MEDIA_WORKERS` | continuous container work (`MediaServiceClass`): shared TS mux, HLS TS and fMP4 segmenters, recording, audio router, file-ingest demux, HLS push sessions |
| RTMP ingress | `restream-rtmp-compio-owner-<i>` | 1 | `RESTREAM_RTMP_INGRESS_OWNERS` (1–64, one `SO_REUSEPORT` listener each) | sockets, handshake, chunk parsing, AMF, and inline ingest media |
| SRT ingress | `srt-in-<port>[-<i>]` | 1 | `RESTREAM_SRT_INGRESS_OWNERS` | one srt-rs Compio `Owner` each; demux and ring publish inline |
| MoQ ingest | `moq-ingest` | 1 when enabled | `RESTREAM_MOQ_INGEST_LISTEN` | QUIC endpoint, publisher and viewer transport sessions, handshake, frame conversion, ring push |
| MoQ origin | `moq-origin` | 1 when MoQ ingest is enabled | `RESTREAM_MOQ_INGEST_LISTEN` | served generations, source-ring pumps, track-set watchers and shared-`Bytes` fanout to viewer sessions |
| Egress fabric | `egress-shard-<n>` | grows with load, at most `clamp(C, 2, 8)` per fabric | `RESTREAM_EGRESS_SHARDS` (ceiling) | one fabric per feed and protocol (per HLS store for HLS PUT); RTMP/RTMPS, SRT, HLS PUT and MoQ shards each run a Compio runtime |
| OS threads | `restream-ffin`, `restream-ffout`, recording writer, `dns-resolve` (16 available, one replaced when its lookup passes the 500 ms slow threshold, at most 128) and `dns-deadline` | per stage; one resolver pool per process | — | blocking FFmpeg pipes, disk writes, every hostname lookup (`crates/restream-engine/src/resolver.rs`) |

`C` is the host's CPU count from `HostCapacity` (`crates/restream-engine/src/host_capacity.rs`): the
affinity mask and root cgroup `cpu.max` quota, read once at boot.
`/metrics/system` reports it as `hostCapacity`. The full list of runtime
variables is in [Configuration](configuration.md).

Ownership rules:

- **Transport stays on its owner.** Each SRT, RTMP, RTMPS and MoQ connection
  keeps its socket, protocol state, timers, buffers, I/O completions and
  teardown on one Compio thread. RTMPS keeps that owner through the rustls
  handshake and kernel TLS. The MoQ listener keeps viewer transport sessions
  on `moq-ingest`; served origin generations, pumps and watchers live on
  `moq-origin`. Only bounded attach commands, viewer slots/retire wakes and
  shared `Bytes` cross between those owners.
- **Only typed messages cross to Tokio.** Bounded control and lifecycle
  messages, snapshots and shared media buffers may cross. Raw sockets, borrowed
  file descriptors, Tokio network wrappers and Tokio duplex streams must not.
- **Ingest media runs inline.** RTMP, SRT and MoQ owners run classification,
  timestamp mapping, standby GOP, input gate and ring publication themselves.
  Tokio handles authentication, registration, the one-time media probe and
  disconnect bookkeeping.
- **io_uring is required.** The RTMP ingress, SRT ingress and egress-fabric
  runtimes force the io_uring driver and fail at startup without it. There
  is no fallback to Tokio or epoll.
- **HLS PUT** runs on egress-fabric shards by default.
  `RESTREAM_HLS_PUT_FABRIC=0` uploads from Tokio with Reqwest instead. Both
  use one upload policy (`crates/restream-engine/src/hls/upload_policy.rs`).
- **No pinning.** Restream does not pin thread families to CPUs. CPU and
  NUMA placement is a deployment choice.

Thread and child-process entry points catch panics or child failure, report
status and cancel their stage. They do not stop the server.

[Runtime crossings](runtime-crossings.md) lists every Compio, Tokio and FFmpeg
crossing with its bound. [Media pipeline](media-pipeline.md) shows the
per-protocol thread and memory path.

## Input selection

A pipeline has up to four inputs (`MAX_PIPELINE_INPUTS`). An input is either
`Keyed` or `HlsPull` (`PipelineInputSourceKind`). A keyed input waits for a
publisher that presents its stream key over RTMP, SRT, HLS push or MoQ. An
HLS pull input fetches a remote origin.

Only the selected input reaches the source ring. Standby inputs still
receive, parse, probe and collect metadata, and can feed an input-scoped HLS
preview. Outputs and stages see one source.

Promotion is serialized per pipeline:

1. The current gate rejects new packets and drains its packet lease.
2. The target gate is armed.
3. RTMP, SRT, MoQ and recirculation inputs replay their retained GOP from the
   cached keyframe (`StandbyGopCache`, default 16 MiB and 2,048 packets).
   Without a complete cached GOP, the input starts at its next video keyframe.
4. One timestamp offset (`InputTimestampMapper`) makes the first DTS follow
   the previous writer's last DTS. Composition offsets are kept.

The ring stays single-writer, and timestamps never go backwards across
handoffs.

## Packets, rings and containers

`MediaPacket` (`crates/restream-core/src/lib.rs`) carries media type, track, PTS, DTS,
keyframe flag, payload format and reference-counted bytes. Producers set
`PayloadFormat` explicitly:

| Producer | Format | Payload |
|---|---|---|
| RTMP ingest | `Flv` | FLV audio or video tag body |
| MPEG-TS demux (SRT, file ingest, FFmpeg stage output, HLS TS segments) | `Raw` | Elementary audio, Annex B video |
| fMP4 demux (HLS fMP4 segments) | `Raw` | Elementary payload |
| MoQ ingest | `Raw` | Elementary payload from hang frames |

Consumers branch on the format. They never guess from the bytes. MPEG-TS
packaging strips FLV framing. RTMP egress passes `Flv` payloads through and
wraps `Raw` payloads into FLV tags (`rtmp::egress_payload_cache`).

This diagram shows how packets flow through a ring to independent readers.

```mermaid
flowchart LR
    RtmpParse["RTMP owner<br/>FLV parse"] --> Flv["MediaPacket Flv"]
    TsDemux["TsDemuxer"] --> Raw["MediaPacket Raw"]
    Flv & Raw --> Ring[("RingBuffer")]
    Ring --> R1["Reader: egress leaf"]
    Ring --> R2["Reader: stage input"]
    Ring --> R3["Reader: HLS segmenter"]
    R1 --> Socket["Destination socket"]
```

Ring rules:

- Each `RingBuffer` is single-producer, multi-consumer.
- Each reader has its own cursor. One destination never consumes another
  destination's packets.
- A lagging reader that overflows resumes at a keyframe.
- Capacity and overflow are owned by `crates/restream-sync/src/ring_buffer.rs`
  and `crates/restream-engine/src/config.rs`.

SRT outputs share one MPEG-TS packaging per feed: the shared TS mux writes
`TsChunkRing`, and each SRT leaf keeps only its cursor and socket state.
Async-to-blocking boundaries, such as the recording writer, use a bounded
`MemoryQueue` (`crates/restream-sync/src/byte_queue.rs`).

Timestamp rules:

- Media PTS and DTS stay separate from wall-clock time.
- RTMP video timestamps are DTS; the signed FLV composition offset gives PTS.
- MPEG-TS muxing keeps DTS monotonic in container time bases.
- A transcoder starts a new packet timeline. Source packet identity does not
  continue through it.

Protocol details are in [Media pipeline](media-pipeline.md).

## Engine module layers

The engine builds dependencies in this order:

1. Protocol vocabulary, configuration, timing and executor utilities.
2. Ingest and stage registries, and their attempt and stage leases.
3. Media workers and protocol primitives: stage runtime, audio routing,
   transcoders, the shared TS mux, HLS segmentation and egress backends.
4. `MediaEngine` and its composition modules, then protocol servers.

Dedicated stage and media workers receive the registry, event log, budget
or ring they need at construction rather than looking it up on
`MediaEngine`. The composition layer joins observations across owners.
Its stage callbacks can read registry maps under a scoped read guard;
the caller cannot retain the guard.
See [Backend module layers](egress-architecture.md#backend-module-layers)
and the [architecture lint baseline](testing.md#architecture-lint-baseline).

## Shared processing stages

Outputs with the same typed stage identity share one stage. A stage owns its
output ring and lifecycle token. Each destination owns its own connection and
sender state.

Stage kinds are `StageKind` values (`crates/restream-domain/src/domain/stage.rs`).
`planner::select_backend` picks how each one runs:

| Stage | Runs as |
|---|---|
| `VideoPreset` | FFmpeg child (`external_transcoder`) |
| `CodecEdge` (HEVC to H.264) | FFmpeg child |
| `AudioRoute`, track selection or passthrough | Native packet routing on MEDIA (`audio_router`) |
| `AudioRoute`, remap or downmix | FFmpeg child |
| `HlsSegmenter`, `Hls` | MEDIA (`hls::segmenter` writes `HlsStore`; `hls::fmp4` writes `Fmp4HlsStore`) |
| `Recording` | MEDIA mux, then a dedicated writer thread |
| Shared TS mux (keyed per feed, not a `StageKind`) | MEDIA (`shared_ts_muxer`), writes `TsChunkRing` |

HLS preview reads the source ring. For HEVC input it reads the shared
HEVC-to-H.264 `CodecEdge` instead of starting its own transcoder.

For an FFmpeg stage, the `restream-ffin` thread reads the input ring, muxes
MPEG-TS (`TsMuxer`) and writes FFmpeg's stdin. The `restream-ffout` thread
demuxes stdout (`TsDemuxer`) into the stage ring.

Each consumer (egress, HLS preview, SRT player) holds a `StageLease` on every
stage it reads. The last lease to drop stops the stage
(`crates/restream-engine/src/stage_registry.rs`). Stage identity is owned by
`crates/restream-domain/src/domain/stage.rs`; do not rebuild its keys in another layer.

`IngestRegistry` owns the input admission, selection, and release
transactions. File-ingest updates check the attempt and keep the session
guard until the update finishes, so a replacement cannot be cleared by
an older attempt.
An accepted registration returns publication data and an `IngestLease`
separately. The lease owns cancellation and release of that attempt; it
does not carry the packet publication state.

`StageRegistry` owns ring-stage admission and cleanup. It checks for reuse
and publishes a replacement under one runtime write guard.
`StageRuntimeManager` prepares the newly admitted output ring and starts
the worker after that guard is released.

## Lifecycle and recovery

Every mutation takes one path:

1. An API or agent handler persists the change.
2. It requests a pass (`application::topology::ReconcileRequests`).
3. The reconciler (`src/infrastructure/bootstrap/reconcile.rs`) converges.

Handlers never tear down or switch runtime state themselves. A crash between
steps is fixed by the next pass, because the rows stay authoritative.

Each output pass (`converge_topology` plus egress start, stop and retry):

- applies a requested input promotion first, from its persisted row;
- stops egresses whose output row is gone;
- tears down the ingest sessions, file-ingest children, ring, stages and HLS
  state of a deleted pipeline.

The output pass runs only when something asks for it:

- a successful mutating HTTP request (one middleware covers every handler);
- an engine lifecycle event (ingest connect or disconnect, egress stop);
- a deadline the pass set itself (retry backoff end, ingest-disconnect grace
  end, a step that could not read its rows);
- the end of an output's start or retries-exhausted task;
- a backstop every 10 reconcile intervals.

Passes are at least one interval apart (`RESTREAM_RECONCILE_INTERVAL_MS`).
A request after a quiet interval runs at once. A deadline only wakes the
pass, which re-reads current state, so a stale deadline cannot act on old
state. An egress error is not a trigger; the egress's stop is.

One slow dependency stalls only the entity that needs it:

- Each output's start (rings, stages, the MoQ `ca` file, the egress task)
  and retries-exhausted mark run in that output's own task. The pass skips
  an output while its task runs; the task's end wakes the next pass. Only a
  pass that reads the marked row clears the output's failures, so a pass
  deciding from rows read before the mark cannot restart it. The job row is
  written off the start path.
- Each output is planned behind a panic boundary of its own. A panic in the
  pass's decision for one output, or in its start or mark task, skips that
  output for the output retry backoff (growing per panic until it runs or is
  no longer wanted); the pass goes on to the other outputs.
- The pass and the other shared loops (housekeeping, scheduler, recording
  catalog writer, catalog reload) reach SQLite only through `db::DeadlineDb`
  on a lifecycle pool of their own, which API load cannot exhaust. A read's
  acquire, statements and busy retries share one 3 s deadline and it is
  dropped there. A deadline bounds a caller's wait, never a write's outcome:
  a write runs as its own task and is awaited to its outcome by a task that
  may stall on it (an output's task, housekeeping, a scheduled occurrence,
  the recording catalog writer), never by the pass; at most two writes hold
  a connection, so writes queued behind another writer's lock leave the
  loops' read connections free. API handlers and on-demand projections reach
  the main pool through their own `DeadlineDb` with a 30 s read deadline
  (`API_READ_DEADLINE`); authenticated mutations run under a 64-permit
  admission bound (`API_MUTATION_PERMITS`) so post-commit work and audit
  logging complete across a client disconnect without an unbounded queue. The
  startup catalog load retries with
  backoff until it succeeds. A step that cannot read skips its convergence
  and the pass is retried after the gap, while the other steps (input
  selection, HLS pulls, SRT calls, key state, topology, egress) still run.
- Each schedule's due occurrence runs in a task of its own, so a slow
  action or record delays only its own schedule.
- Recorders report catalog updates into a queue holding one entry per
  recording (its start and latest end); one supervised writer drains it, so
  a stalled SQLite grows no queue and a writer panic loses no update.
- RTMP/SRT/MoQ listener restarts and the dashboard listener's exit are handled
  by a supervision task of their own, never between passes.
  The supervisor reports each restart to `MediaEngine`; health reads
  listener snapshots without reaching into runtime counters.

Housekeeping that reads no outputs runs every interval in its own supervised
task: sessions, log retention (in batches of at most 1000 rows per write),
fabric sizing, recordings, stream checks, idle HLS and file-ingest reaping.
A tick reads the pipelines and every pipeline's recording and stream-check
switches in two statements; when either read fails, no recording or stream
check changes that tick. The pass does not manage shared stages; leases
do.

Failure isolation rules:

- Malformed media or a destination failure must not crash the engine.
- A child process, blocking sender or codec thread reports failure to its
  owning stage.
- Teardown cancels dependents before it removes shared state.
- File-ingest children are tracked and reaped.
- HLS state is in memory. The MPEG-TS `HlsStore` keeps `max_segments`
  (default 20) and drops matching variant-cache entries. fMP4 preview keeps
  `max_segments + 6` and advertises `max_segments`. Segment count is bounded;
  segment size is not: the MPEG-TS accumulator grows until the next keyframe
  splits the segment.

### Fault domains

One publisher or destination must never affect another. One thread serves
many entities, so each entity has a panic boundary where its bytes enter:

| Entity | Boundary | On panic |
|---|---|---|
| Egress output | `egress::leaf::LeafCommon::advance` | That output fails (`engine_panic`, retryable). The shard keeps serving the rest |
| HLS PUT output on the egress fabric | Slot visit in `egress::backends::hls_put_shard::HlsPutShardBackend::drive` | That output closes, its upload status records the panic and its task retries it. The shard keeps uploading the other outputs |
| RTMP ingest connection | Connection future in `rtmp::listener::run_compio_owner` | That connection closes. Its parser charge and gate lease drop with it |
| SRT ingest peer | `srt::ingress_owner::OwnerLoop::contain_peer_media` | That peer's media state is discarded without flush and the peer is disconnected. Its Owner byte budget share returns |
| MoQ connection (handshake, publisher or origin viewer) | Connection task in `moq::ingest::listener::accept_loop` | That connection closes (`restream.moq.ingest.connection_panicked`). Its connection and per-client slots, its viewer slot and generation attachment drop with it; an admitted publisher's attempt ends as `abandoned`. The listener thread keeps serving the rest, and the origin owner drops that viewer's attachment |
| MoQ origin owner | Per-attach task in `moq::origin::owner::serve_origin`; the thread entry in `run_origin_thread` | A panic while attaching one viewer is counted and refuses only that viewer (`restream.moq.origin.attach_panicked`); the owner keeps serving its other generations and viewers. Any other origin-owner panic is counted at the thread entry (`restream.moq.origin.faulted`), ends `moq-origin`, cancels the paired listener run and lets the supervisor restart both |
| HLS push session | The MEDIA task its supervisor awaits (`hls_ingest::registry::supervise_session` through `executor::run_with_class`) | That session ends as failed (`media-executor`) and is counted. Its attempt is released; the key's next object starts a new session. Other keys' sessions keep running |
| HLS push object | The upload's connection task (`api::http_server::serve`); its playlist parse on the blocking pool (`hls_ingest::registry::parse_playlist_off_worker`) | That connection closes, or that playlist is refused with `503` and counted. Its upload slot and buffer claims drop with it |
| RTMP, SRT and MoQ listener | `bootstrap::listener_supervisor` (a MoQ listener thread panic is first caught at its thread entry, `restream.moq.ingest.faulted`, and an origin-owner panic at `restream.moq.origin.faulted`) | A listener that ends without shutdown, either MoQ owner ends, or it fails to start again: both MoQ threads are stopped and joined, then the listener restarts after 1 s, doubling to 30 s; the delay resets after 60 s of healthy running |
| Ingest attempt, any protocol | `ingest_lease::IngestLease` drop | The attempt ends as `abandoned` and its stream key is free for the next publisher. Other attempts on the pipeline keep running |

This diagram shows what a contained panic ends and what keeps running.

```mermaid
flowchart LR
    Bytes["Bytes from one peer"] --> Boundary{"Per-entity boundary"}
    Boundary -- ok --> Work["Normal work"]
    Boundary -- panic --> End["That entity ends"]
    End --> Count["containedPanics + 1"]
    Shared["Shared owner thread"] -. keeps serving .-> Others["Every other entity"]
    Listener["Listener task ends"] --> Supervisor["listener_supervisor restarts it"]
```

Rules for code behind a boundary:

- Shared state must stay valid after an unwind: atomics, poison-tolerant
  locks, RAII guards, per-entity state dropped with the entity. Insert
  per-entity state into its owning map before work that can unwind.
- An input attempt's registration is an `IngestLease` (`ingest_lease`), held
  by that attempt's session state. Orderly teardown calls `finish`; any other
  end (a panic, a cancelled task, an early return) drops it, and the ingest
  registry's release task ends that attempt as `abandoned`. Releases are
  attempt-checked, and the release queue is owned by the ingest registry, so
  no exit path leaves a stream key locked as a duplicate publisher. Never
  unregister an attempt by hand.
- Never drop a pending Compio I/O future in a losing `select!` branch. Its
  completion (an accepted socket, received bytes) is lost with it. Keep the
  operation in flight until it completes.
- Keep counters outside `tracing` macros. Their fields are not evaluated when
  the level is disabled.

`/api/v1/engine/health` reports `containedPanics`, `rtmpListener.restarts`,
`srtListener.restarts`, `moqListener.restarts`, `rtmpListener.ingressOwners` and
`srtListener.ingressOwner.owners` (0 while a listener is stopped). Shared
resources and their per-entity bounds are in the
[isolation audit](isolation-audit.md). Proof expectations are in
[Concurrency proofing](concurrency-proofing.md) and the
[stage boundary proof map](testing.md#stage-boundary-proof-map).

## State and authentication

SQLite (`src/db/`, sqlx) stores pipelines, inputs, outputs, file ingests,
settings, recordings, sessions, jobs and logs. It never carries media. The
dashboard and API use cookie sessions. The initial admin password comes from
`RESTREAM_INITIAL_ADMIN_PASSWORD`, or is generated into
`restream-initial-admin-password.txt` (mode 0600) beside the database. SQLite
stores only its scrypt hash.

Ingest admission never reads SQLite. Every connect (RTMP publish and play,
SRT publish and read, HLS push including its per-object credential check, MoQ
publish) reads an immutable stream-key index, `CatalogAuthSnapshot` in
`src/application/catalog_auth.rs`, held in an `ArcSwap`. Startup loads it
before any listener starts and exits if it cannot. `PipelineService` and
`PipelineInputService` run each write (pipeline create, update and delete;
input create, update, delete and promote) and the reload after it as one task
(`CatalogAuth::commit`) that the request awaits but cannot cancel. The write
returns after the reload, so a rotated, disabled or deleted key is refused on
the next connect, and a request dropped after SQLite committed still lands
its write. Reloads run one at a time and a refresh already covered by a
running reload does not load again. A failed reload keeps the previous index,
logs `restream.catalog_auth.reload_failed`, and one background task retries
with backoff (100 ms doubling to 5 s) until it succeeds
(`restream.catalog_auth.reload_recovered`). A periodic reload every 30 s
(`PERIODIC_RELOAD_INTERVAL`, stopped at shutdown) bounds every other change,
such as a row edited outside the services or a write task that panicked, to
30 s plus one reload while SQLite answers. A stalled database therefore
delays catalog writes, never connects. While it stays stalled, the last loaded
index stays in force. The index belongs to one process; a second process
writing the same database file is seen only at the next periodic reload.
An enabled input whose stored row does not decode (for example a malformed
push credential) stays in the index as a known key that is refused without
counting a failure against the client: RTMP rejects it, SRT drops it, MoQ
answers unavailable and HLS push returns 503. Each reload logs the row's input
id. A broken row therefore cannot get the client's address banned from its
healthy keys.

The HTTP listener binds `127.0.0.1` by default. A deployment that exposes it
must supply TLS and the network boundary. See [Configuration](configuration.md).

## Dataplane invariants

These are constraints, not suggestions.

| Area | Invariant |
|---|---|
| Ownership | Fixed shard ownership. No OS thread, task, UDP socket or runtime per connection, SRT caller or output. One Compio runtime per SRT shard, with at most one SRT `Owner` per address family |
| Media | Bounded shared feeds read by cursor. No per-output media queue. A slow output cannot pin shared retention forever. Media buffers are immutable and shared where possible |
| Scheduling | Bounded work budgets. Explicit ready and deadline scheduling. No population scans or run-to-quiescence loops on hot scheduler paths. Each `Owner` is serviced once per ready batch, not once per leaf. Completions and events carry exact identity and are generation-safe |
| Protocol | Preserve SRT wire behavior, protocol deadlines (separate from scheduling deadlines), stream-id admission, encryption, bonding and exact peer and group identity |
| Runtime | The io_uring production path fails closed. No hidden fallback to Tokio or poll. `RawReadiness` is a receive mode inside a working Compio io_uring runtime, not an alternative to it. `ManagedPreferred` stays the production policy |
| Replacement | When a replacement path lands, delete the old one in the same change. Keep behavioral contracts, not old structure. No dual runtimes |

[High-performance data path](high-performance-data-path.md) explains how to
measure them, and [Egress architecture](egress-architecture.md) applies them
to the fabric.

## Layer ownership

Move behavior to its owner before adding an abstraction.

This diagram shows which layers each layer imports. Imports point down;
none point back up.

```mermaid
flowchart TD
    Boot["lib.rs, infrastructure::bootstrap"] --> Api["api"]
    Boot --> Infra["infrastructure adapters"]
    Api --> App["application"]
    Api --> Media
    Infra --> App
    Infra --> Db["db"]
    App --> Media["media: restream-engine"]
    App --> Db
    Media --> Planner["planner"]
    Media --> Runtime["runtime"]
    Media --> Domain["domain"]
    Planner --> Runtime
    Planner --> Domain
    Runtime --> Domain
    Db --> Domain
```

| Layer | Owns | Does not own |
|---|---|---|
| `domain` | IDs, validation, typed configuration, shared vocabulary | SQL, HTTP shapes, sockets, runtime registries |
| `application` | Workflows across persistence and runtime; ports (`application::ports`) | HTTP transport, packet processing |
| `db` | Schema-aware queries and row mapping | Runtime policy, orchestration |
| `media` (`restream-engine`) | Protocols, packet transforms, hot-path storage, media lifecycle | API JSON, persistence |
| `api` | Authentication, request validation, HTTP and SSE responses | Persistence policy, media internals |
| `infrastructure` | External adapters, service wiring, bootstrap tasks | Domain policy |
| `restream-agent-contract` | Agent contracts shared by the agent plane and MCP | Transport, persistence, runtime |

`infrastructure::service_wiring::ControlPlane` is the control plane's one
composition root. It builds every API service once from the API `DeadlineDb`,
the lifecycle `DeadlineDb`, one `CatalogAuth` and one recording metadata
reporter. Startup hands its services to `AppState` and its admission index and
reporter to the listeners and housekeeping.

Ownership rule: a workflow that persists holds a `DeadlineDb` and calls
`crate::db` directly. `AuthService`, `TeamService`, `NotifyService`,
`SettingsService`, `MediaLibraryService`, `RecirculationService`,
`application::outputs`, `application::topology`, the pipeline, ingest and
input catalogs, `CatalogAuth` and the meta-backed settings modules all follow
it, and their row mapping lives in `db`. The catalog, input and admission
traits that once sat in front of SQLite each had one production
implementation. Their tests now run against real SQLite: triggers inject
write faults and races, held or closed pools model exhaustion and shutdown,
and a dropped index models legacy duplicates. Seams that remain:

- `application::ports::NotifyTransport`: the external HTTP and Web Push sends
  that notification tests script. A local database cannot reproduce a remote
  endpoint's answers.
- `Housekeeping::run_ticks` takes its tick as a closure, so a test can inject a
  panic into the real loop. No database fault produces that panic.
- `CatalogAuth`'s `#[cfg(test)]` reload probe observes a real query after it
  returns. The coalescing test uses it to interleave a write; it never
  substitutes for SQLite.

This is a review rule, not a lint: a new trait needs an effect that tests must
script and that real SQLite cannot produce.

### Layering rules

- `domain` depends only on itself, std, serde and URL parsing, plus the neutral
  `restream_core::VideoCodecKind` value descriptor re-export. It does not depend
  on core parsers, protocol utilities or media lifecycle.
- `planner` does not import `application`, `media`, `api`, `db`, `config`,
  axum, sqlx, Tokio or the environment.
- `runtime/graph.rs`, `runtime/output.rs` and `runtime/stage.rs` do not import
  `media`, `application`, `api`, sqlx, axum or `serde_json`.
- `media` is the `restream-engine` crate: it depends on no root module, so
  it cannot import `api`, `application`, `db` or `config` (Cargo enforces it).
  `db` does not import `application`. `application` does not use axum.
- `restream-agent-contract` depends on no product, engine, Reqwest, axum,
  sqlx or Tokio crate, and `restream-mcp` on no product or engine crate
  (`tests/architecture/compliance.rs`).
- Only `restream-engine` may directly depend on `shiguredo_mp4` (`deny.toml`).
  Socket-level HTTP/1 egress parses responses through `egress::http1` so
  every caller gets the same header and body limits and framing checks
  (`clippy.toml`).
- API handlers stay thin. Agent orchestration lives in
  `application::services::agent_service`. API modules do not start FFmpeg or
  transcoder stages.
- Only approved owners read environment variables (mainly `src/config/mod.rs` and
  `crates/restream-engine/src/config/env.rs`).
- Split files by ownership, not by size. Functions fail above 150 code lines
  or cognitive complexity 25 (clippy `too_many_lines`, `cognitive_complexity`)
  and above cyclomatic complexity 20 (`cargo xtask reportcard`, which records
  pre-existing offenders in a shrink-only baseline); files have no line
  limit. For a file of 800+ lines, apply the
  [file-growth policy](agent-guidance/skills/layering-audit/SKILL.md#file-growth)
  rather than mechanically splitting it.
- Measure rebuild, reuse or isolation value before proposing a new crate.

`cargo xtask source-audit` (`crates/xtask/src/source_audit.rs`) enforces
orphaned sources, environment readers, API stage starts and media-to-API
imports. The architecture tests (`cargo test --test architecture`) enforce
the import rules: one module per boundary under `tests/architecture/`
(compliance, domain layering, media core, runtime contract, service wiring,
transport).
To change a boundary, update the check, its test and this page in one change.
The [layering audit skill](agent-guidance/skills/layering-audit/SKILL.md)
owns the audit procedure.

## Key source areas

This table locates implementation owners. The [workspace graph](#workspace-layout)
shows compile-time dependencies; [runtime ownership](#runtime-ownership)
describes where their callers execute.

| Source area | Responsibility |
|---|---|
| `src/main.rs`, `src/lib.rs`, `src/infrastructure/bootstrap/` | Process bootstrap and runtime construction |
| `src/infrastructure/` | Service wiring, SQLite adapters and notification transports |
| `src/api/` | Router, authentication, REST and SSE handlers, HLS push upload, embedded assets |
| `src/application/` | Control-plane workflows, `reconcile.rs`, persistence ports and topology requests |
| `crates/restream-health/src/` | Alerts, output diagnosis and destination baselines derived from health snapshots |
| `crates/restream-domain/src/domain/` | IDs, `state.rs`, pipeline inputs, output specs, stage identity and validation |
| `src/db/` | SQLite schema and repositories |
| `crates/restream-domain/src/planner/` | Pure stage-graph planning |
| `crates/restream-domain/src/runtime/`, `src/api/runtime_views/` | Runtime contracts and operator snapshots |
| `crates/restream-engine/src/engine*.rs` | `MediaEngine`: media lifecycle, registries, fabric retention, snapshots |
| `crates/restream-core/src/` | Shared packet/metadata descriptors and canonical codec parsing/conversion |
| `crates/restream-sync/src/`, `crates/restream-engine/src/ts_chunk_ring.rs` | Bounded packet and byte transport |
| `crates/restream-mpegts/src/` | MPEG-TS mux/demux, tables, audio framing and probing |
| `crates/restream-rtmp/src/` | RTMP session/encoding state, FLV helpers, payload caches and URL parsing |
| `crates/restream-srt/src/` | SRT call/connect specifications, address-family helpers, send outcomes and statistics |
| `crates/restream-moq/src/` | MoQ media/catalog helpers, budgets, tokens, URLs and TLS/QUIC configuration builders |
| `crates/restream-engine/src/rtmp.rs`, `crates/restream-engine/src/rtmp/`, `crates/restream-engine/src/srt/` | Ingest owners, control/lifecycle integration and engine adapters |
| `crates/restream-engine/src/hls_ingest/`, `crates/restream-engine/src/hls_pull/`, `crates/restream-engine/src/ingest_publisher/` | HLS push and pull ingest, byte-stream ingest publishing |
| `crates/restream-engine/src/moq/`, `crates/restream-engine/src/moq_transport/` | MoQ endpoints, Compio transport/session drivers, ingest, origin, and the engine query that starts an egress broadcast (the `moqt://` backend is under `egress/backends/moq/`) |
| `crates/restream-engine/src/egress/` | Egress fabric: shards, scheduler, leaf lifecycle, protocol backends. See [Egress architecture](egress-architecture.md) |
| `crates/restream-engine/src/hls/`, `crates/restream-engine/src/recording/` | HLS segmenting, preview, HLS PUT upload policy, recording |
| `crates/restream-engine/src/external_transcoder/`, `crates/restream-engine/src/ffmpeg/`, `crates/restream-engine/src/audio_router.rs` | FFmpeg child stages, native audio track selection |
| `crates/restream-engine/src/executor.rs` | MEDIA executor |
| `crates/restream-agent/`, `crates/restream-agent-contract/`, `crates/restream-mcp/` | Agent planning and approval-gated execution, contracts, MCP server |
| `web/ts/` | Dashboard and control room source; `public/` is generated |
| `crates/test_harness/src/` | Integration scenarios, peers and live qualification |
| `crates/xtask/src/` | Build helpers, local gates, source/fixture audits and qualification commands |
| `tests/`, `src/**/*tests*`, `crates/**/src/**/*tests*` | Integration, architecture and owner/consumer unit tests |
| `test/` | Fixtures, frontend tests, MoQ browser tools and harness definitions |
| `fuzz/`, `benches/` | Parser fuzz entrypoints and performance benchmarks |
| `scripts/`, `.githooks/` | Existing bootstrap, build, release, harness and hook entrypoints |
