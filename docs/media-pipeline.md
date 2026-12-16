# Media pipeline

This page is the protocol and media path reference. It says how media enters
Restream, how shared stages change it, and how each protocol sends it out.
Each protocol section gives a diagram and a short contract: ports and
environment variables, codecs, limits, failure behavior and source paths.

Related pages: [Architecture](architecture.md) owns the layer and runtime
model and the central [workspace/dependency map](architecture.md#workspace-layout),
[Egress architecture](egress-architecture.md) owns the egress fabric,
and [Configuration](configuration.md) lists every environment variable.

## Contents

- [Overview](#overview)
- [Rings and input selection](#rings-and-input-selection)
- [Stages and codecs](#stages-and-codecs)
- [RTMP](#rtmp)
- [SRT](#srt)
- [HLS](#hls)
- [MoQ](#moq)
- [Recirculation and sink outputs](#recirculation-and-sink-outputs)
- [Thread and memory ownership, ingest to egress](#thread-and-memory-ownership-ingest-to-egress)
- [Output start and timestamps](#output-start-and-timestamps)

## Overview

Every ingest publishes `MediaPacket`s into one source ring per pipeline.
Shared stages read a ring and publish into their own output ring. Egress
readers take the ring that matches their output's resolved encoding.

```mermaid
flowchart LR
    Rtmp["RtmpPublisherMedia<br/>(RTMP ingest)"] --> Gate
    Srt["SrtPublisherMedia<br/>(SRT ingest)"] --> Gate
    Hls["hls_ingest session<br/>(HLS push and pull)"] --> Gate
    Moq["moq ingest PublisherMedia<br/>(MoQ ingest)"] --> Gate
    Recirc["RecirculationInputPublisher<br/>(pipeline:// from another pipeline)"] --> Gate
    Gate["InputPacketGate<br/>+ StandbyGopCache"] --> Source[("source RingBuffer")]
    Source --> Stages["shared stages<br/>FFmpeg child or AudioRouter"]
    Stages --> StageRing[("stage output RingBuffer")]
    Source --> Fabric["egress fabric shards<br/>egress-shard-N"]
    StageRing --> Fabric
    Source --> Preview["HLS fMP4 preview"]
    Source --> Origin["MoQ origin pump"]
    Fabric --> Dest["RTMP/RTMPS, SRT, HLS PUT,<br/>moqt://, pipeline://, sink://"]
```

The diagram shows the shared path from each ingest to the egress readers.

| Protocol | Direction | Port or setting | Source |
|---|---|---|---|
| RTMP | ingest | TCP `0.0.0.0:1935` (`RESTREAM_RTMP_PORT`) | `crates/restream-engine/src/rtmp/` |
| RTMP, RTMPS | egress | `rtmp://`, `rtmps://` output URLs | `crates/restream-rtmp/src/`, `crates/restream-engine/src/egress/` |
| SRT | ingest | UDP `0.0.0.0:10080` (`RESTREAM_SRT_PORT`) | `crates/restream-engine/src/srt/` |
| SRT call | ingest | `srtCall` pipeline input: the engine dials a remote listener | `crates/restream-engine/src/srt/calls.rs` |
| SRT | egress | `srt://` output URLs | `crates/restream-srt/src/`, `crates/restream-engine/src/egress/backends/` |
| HLS push | ingest | HTTP port 3030 (`RESTREAM_HTTP_PORT`), `/ingest/hls/` | `crates/restream-engine/src/hls_ingest/` |
| HLS pull | ingest | `hlsPull` pipeline input, no listener | `crates/restream-engine/src/hls_pull.rs` |
| HLS PUT | egress | `http://`, `https://` output URLs | `crates/restream-engine/src/hls/` |
| HLS preview | serving | HTTP port, `/hls/` | `crates/restream-engine/src/hls/` |
| MoQ | ingest and origin | UDP, off unless `RESTREAM_MOQ_INGEST_LISTEN` is set | `crates/restream-engine/src/moq/` |
| MoQ | egress | `moqt://` output URLs | `crates/restream-engine/src/egress/backends/moq/` |
| Recirculation | egress into ingest | `pipeline://` output URLs | `crates/restream-engine/src/recirculation.rs` |
| Sink | egress | `sink://` output URLs | `crates/restream-engine/src/egress/backends/sink.rs` |

File inputs use an FFmpeg child that writes MPEG-TS, which is demuxed into the
same source ring (`crates/restream-engine/src/external_file_ingest.rs`).

All outputs share one retry policy. A failed output is retried with capped
exponential backoff and jitter: `RESTREAM_OUTPUT_MAX_RETRIES` (default 10),
`RESTREAM_OUTPUT_RETRY_BASE_MS` (default 5000) and
`RESTREAM_OUTPUT_RETRY_MAX_MS` (default 300000)
(`src/application/reconcile.rs`). Protocol code reports the failure; the
egress reconciler owns the restart.

## Rings and input selection

### Ring buffers

`RingBuffer` (`crates/restream-sync/src/ring_buffer.rs`) is a fixed-capacity SPMC ring of
`MediaPacket`s. A packet has media type, track index, PTS, DTS, keyframe flag,
payload format (`Flv` or `Raw`) and reference-counted bytes
(`crates/restream-core/src/lib.rs`). Readers pull in bursts of up to 32 packets
(`MEDIA_PULL_BURST_PACKETS`). A reader that falls behind the producer resyncs.

The implementation lives in `restream-sync`. `restream-core` owns the packet,
metadata, frame-unit vocabulary and shared codec helpers. Application
callers import this vocabulary directly from its owning crates. These package
boundaries do not select a runtime: the producer, stage or protocol owner
that calls them determines execution.

| Ring | Default capacity | Setting |
|---|---|---|
| Source ring | 1024 packets, clamp 64–16384 | `RESTREAM_RING_CAPACITY` |
| Source ring after probe | `ceil((fps + audio tracks × 50) × headroom)`, at least the configured capacity, at most 16384 | `RESTREAM_RING_HEADROOM_SECS` (default 6.0, clamp 0.1–60) |
| Stage output ring | 512 packets, clamp 64–16384 | `RESTREAM_TRANSCODER_RING_CAPACITY` |
| SRT `TsChunkRing` | 256 chunks, clamp 32–16384; grows to 5 s of source packets, at most 16384 | `RESTREAM_TS_RING_CAPACITY` |

A resized ring keeps its readable tail, frame units and configurations.

### Frame units

Every ring slot also records the configuration generation of its packet's
track. A reader asks by ring sequence (`RingBuffer::frame_unit`,
`RingBuffer::track_config_at`) without a lock. A sequence that the producer
has overwritten reads as not retained.

The side-band frame-unit word uses preallocated slot storage and adds no
per-packet allocation. Packet ownership is separate: `push` and `push_batch`
store each packet in a new `Arc<MediaPacket>`, sharing its `Bytes` payload
without copying the payload. Ring publication is therefore not allocation-free.

- A track configuration is the codec configuration bytes for one
  `(media type, track index)`. For video it is the raw Annex B parameter
  sets.
- A new generation starts only when the bytes change. The last four
  generations of each track stay readable (`CONFIG_HISTORY`), so a lagging
  reader still gets the bytes its packet was published with.
- `push` and `push_batch` never parse payloads. Each producer records a
  configuration just before the packet that carries it, from what it already
  parses. `push_drained_batch_recording_config` records each Raw video
  packet's in-band sets at publication.
- The audio router and recirculation republish another ring's video. They
  copy its configuration where the generation changes (`VideoConfigFollower`).

RTMP egress uses this to announce a new sequence header before a Raw keyframe
whose generation differs from the last one it sent. A repeated in-band header
sends nothing; any parameter-set change sends a new header.

### Input selection

A pipeline has one primary input and up to three backups, each with its own
stream key (`src/db/pipeline_input_repo.rs`). Only the selected input
publishes into the source ring. Unselected inputs stay connected: they parse,
probe, report metrics and can serve an input-scoped HLS preview.

Each input has an `InputPacketGate` (`crates/restream-engine/src/input_gate.rs`). It stores the
forwarding state and the in-flight publication count in one atomic word.

```mermaid
stateDiagram-v2
    [*] --> Standby
    Standby --> AwaitingKeyframe: arm_for_promotion
    AwaitingKeyframe --> Active: video keyframe or ReplayReady
    Active --> Standby: demote
    AwaitingKeyframe --> Standby: demote
```

The diagram shows the gate states during a promotion.

1. Promotion demotes the old input's gate and waits until its in-flight
   publications drain (`crates/restream-engine/src/engine_ingest.rs`).
2. It arms the target gate (`AwaitingKeyframe`).
3. RTMP, SRT, MoQ, HLS push and pull, file ingest and recirculation standbys
   keep the newest compressed GOP in a `StandbyGopCache`
   (`crates/restream-sync/src/standby_gop.rs`): 16 MiB of payload and 2,048
   packets per input by default. Crossing either limit drops the cache until
   the next keyframe.
4. On the target's next packet, a cache that starts with a video keyframe is
   replayed once and activates the gate. Without one, the target waits for
   its next live video keyframe.
5. `InputTimestampMapper` applies one offset so the first forwarded DTS
   follows the previous input's last DTS. PTS and DTS move by the same
   offset.
6. Every promoted publisher (RTMP, SRT, MoQ, HLS and file ingest,
   recirculation) first follows the source ring's successor chain
   (`RingBuffer::follow_to_current`): an adaptive resize while it was standby
   sealed the ring it was handed, and nothing reads a sealed ring.
7. An RTMP promotion replays the cached FLV sequence headers ahead of the
   GOP and records the video header's parameter sets on the ring, as the
   active path does for each sequence header it forwards.
8. Recirculation restores the promoted input's video configuration before
   publishing its replay, even when the upstream configuration has not
   changed since that input was last selected.

`tests/input_selection_loom.rs` models writer exclusion and one replay
activation.

## Stages and codecs

### Transcoder stages

A stage reads one ring and publishes into its own output ring. Outputs that
resolve to the same stage share it; each output keeps its own connection and
retry state.

```mermaid
flowchart LR
    Source[("source RingBuffer")] --> Pump["StageInputPump<br/>TsPacketFeeder + TsMuxer<br/>(restream-ffin)"]
    Pump -->|"MPEG-TS on pipe:0"| Ffmpeg["FFmpeg child<br/>scale, libx264 or libx265,<br/>or audio filter"]
    Ffmpeg -->|"MPEG-TS on pipe:1"| Demux["TsDemuxer<br/>(restream-ffout)"]
    Demux --> Normalize["StageOutputNormalizer"]
    Normalize --> Out[("stage output RingBuffer")]
    Source --> Router["AudioRouter<br/>(restream-media)"]
    Router --> RouterOut[("routed RingBuffer")]
    Out --> Readers["egress readers"]
    RouterOut --> Readers
```

The diagram shows the two stage backends between rings: the external FFmpeg
child and the in-process audio router.

- **External FFmpeg** (`crates/restream-engine/src/external_transcoder.rs`,
  `crates/restream-engine/src/ffmpeg/`) is the only FFmpeg stage backend. Two OS threads move
  bytes: `restream-ffin` writes MPEG-TS to stdin, `restream-ffout` demuxes
  stdout. Tokio supervises the child only. `RESTREAM_EXTERNAL_FFMPEG_THREADS`
  sets FFmpeg threads (default 2). On stop the child gets 30 s after EOF or
  1 s after cancel, then it is killed.
- **AudioRouter** (`crates/restream-engine/src/audio_router.rs`) runs on the MEDIA executor.
  It copies video and selects and reindexes audio tracks. It never decodes.

The planner (`crates/restream-domain/src/planner/`) picks the stages for each output and
`application::egress::prepare_output_ring` (`src/application/egress.rs`)
wires the ring. A `source` output with no codec or audio change reads the
source ring directly.

### Stage keys

A stage identity is a typed `StageKey { pipeline, kind }`
(`crates/restream-domain/src/domain/stage.rs`). Its display form is the key below.

| Stage | Key | Example |
|---|---|---|
| Video preset | `video:<preset>:codec:<codec>` | `video:720p:codec:h264` |
| Codec edge | `<operation>:from:<upstream>` | `hevc_to_h264:from:source` |
| Audio route | `audio:<operation>:from:<upstream>` | `audio:atrack:0:from:video:720p:codec:h264` |

The audio key embeds its upstream key, so outputs with different presets or
codecs never share audio stages. `same_encoding_outputs_share_one_transcoder_stage`
(`crates/restream-engine/src/engine/tests/stage/transcoder.rs`) checks that equal requests
share one ring.

### Stage lifetime

A stage lives exactly as long as its consumers (`crates/restream-engine/src/stage_registry.rs`).

- Each consumer holds a `StageLease` on every stage it reads: an egress
  attempt (`EgressTask`), an HLS preview, or an SRT play session.
- The registry keeps only a `Weak`. A consumer reuses a stage only while
  another consumer holds it.
- The last lease to drop cancels the stage at once. There is no grace period
  and no sweep.
- A stage that ends on its own (FFmpeg exits) is never reused. An egress
  attempt that reads it ends with error `stage_ended` and retries on a new
  stage. An HLS PUT output then abandons its session without `EXT-X-ENDLIST`
  (`EgressCommand::Abandon`), so the destination keeps the stream open.
- An output that waits out its retry backoff holds no lease.
- The pipeline HLS segmenter holds the leases of the output that started it
  until the segmenter ends (`src/infrastructure/bootstrap/hls_segmenter.rs`).

### Video presets

A preset output scales and re-encodes with the profile of that name
(`crates/restream-engine/src/profiles.rs`). Saved profiles override built-ins of the same
name. An unknown name falls back to the `h264` profile.

| Built-in profile | Size | Use |
|---|---|---|
| `h264` | source size | HEVC to H.264 codec edge |
| `720p` | 1280×720 | preset |
| `1080p` | 1920×1080 | preset |

All built-ins use `ultrafast`, `zerolatency`, CRF 23, GOP 60 and no B-frames.
The encoder follows the resolved output codec: `libx264` for H.264,
`libx265` for H.265. An output with `custom` encoding is rejected on create
and update.

### Audio routes

| Route | Backend | Effect |
|---|---|---|
| `atrack:<n>` | AudioRouter | keep audio track `n` only, reindexed |
| `remap:<l>:<r>` | FFmpeg | `pan=stereo` from two source channels, AAC stereo |
| `downmix:<n>` | FFmpeg | `aresample` to stereo, AAC stereo |

FFmpeg audio routes copy video.

### Codecs by output

`codec:auto` keeps the input codec when the output protocol carries it.
Otherwise it takes the protocol default. An explicit codec the protocol
cannot carry is rejected before it is saved
(`crates/restream-domain/src/domain/output_spec/config.rs`).

| Output | Video codecs | H.265 source with `codec:auto` |
|---|---|---|
| RTMP, legacy mode (default) | H.264 | `hevc_to_h264:from:source` stage (FFmpeg `libx264`, source size) |
| RTMP, enhanced mode | H.264, H.265 | passthrough as Enhanced RTMP `hvc1` |
| SRT | H.264, H.265 | passthrough in MPEG-TS |
| HLS (`http://`, `https://`, `hls://`) | H.264 | `hevc_to_h264` stage |
| HLS preview | H.264, or H.265 for a browser that decodes it | shared `hevc_to_h264:from:source` stage; none for `/hls/{id}.hevc/` |
| `moqt://` | H.264, H.265 | passthrough |
| `pipeline://`, `sink://` | any | passthrough |

Restream's muxers and packagers write AAC audio only. Ingest codecs:

| Ingest | Video | Audio |
|---|---|---|
| RTMP | H.264 (FLV codec ID 7, enhanced `avc1`), H.265 (enhanced `hvc1`, legacy codec ID 12) | AAC |
| SRT, file | H.264 (TS type `0x1B`), H.265 (`0x24`) | AAC ADTS (`0x0F`), AAC LATM (`0x11`) |
| HLS push and pull | H.264, H.265 in MPEG-TS or fMP4 (`avc1`, `hev1`, `hvc1`) | AAC (`mp4a`) |
| MoQ | H.264, H.265 | AAC, up to eight tracks |

Closed captions (CEA-608/708) ride in the video's SEI, so they pass through
every passthrough output untouched. A transcoding stage keeps them: its
FFmpeg decoder hands them to the encoder, which writes them back with
`-a53cc 1` (FFmpeg's libx265 defaults it off). SCTE-35 cues and RTMP
data messages (`onCuePoint`, `onFI`) are not carried.

The MPEG-TS demuxer (`crates/restream-mpegts/src/demux.rs`) ignores other stream types.
It keeps audio track indices, PIDs and languages. It emits one AAC frame per
packet, even when a frame spans PES packets. The MPEG-TS muxer
(`crates/restream-mpegts/src/mux.rs`) assigns PIDs from `0x100`, keeps track index and
language, and writes H.264, H.265 and AAC ADTS.

## RTMP

### RTMP ingest

The RTMP listener accepts publishers on Compio owner threads. The socket,
handshake, chunk parsing and media publication stay on the owner. A Tokio
control session per connection authenticates the publish and handles
lifecycle.

```mermaid
sequenceDiagram
    participant Enc as Encoder
    participant Own as restream-rtmp-compio-owner<br/>(ServerSession)
    participant Ctl as run_rtmp_control_session<br/>(Tokio)
    participant Auth as CatalogIngestAuthenticator
    participant Ring as source RingBuffer
    Enc->>Own: C0 + C1 (version 3, 1536 bytes)
    Own->>Enc: S0 + S1 + S2
    Enc->>Own: C2
    Enc->>Own: connect(app)
    Own->>Enc: connect accepted
    Enc->>Own: createStream
    Own->>Enc: _result(stream id)
    Enc->>Own: publish(stream key)
    Own->>Ctl: RtmpControlCommand::PublishRequested
    Ctl->>Auth: authenticate(RtmpPublish, key, client IP)
    Auth-->>Ctl: enabled input or rejection
    Ctl-->>Own: PublishAuthorization::Accepted(RtmpPublisherMedia)
    Own->>Enc: StreamBegin + onStatus NetStream.Publish.Start
    Enc->>Own: FLV audio and video messages
    Own->>Ring: RtmpPublisherMedia publishes inline
```

The diagram shows a successful publish, from the TCP handshake to the first
media in the ring.

- **Handshake.** `rml_rtmp` (vendored under `vendor/rml_rtmp/`) runs the
  server handshake (`crates/restream-engine/src/rtmp/handshake.rs`). It does not verify the C2
  signature.
- **Stream key.** The key is the first argument of `publish`. The `connect`
  app name is not part of the key. `releaseStream` and `FCPublish` are
  ignored.
- **Authentication.** `authorize_publish` (`crates/restream-engine/src/rtmp/ingest.rs`)
  requires an enabled input whose stream key matches exactly, read from the
  in-memory catalog index (never SQLite). A banned IP, a
  bad key or a second publisher on the same input is rejected with
  `NetStream.Publish.BadName`. Restream then closes the connection; the
  rejection message is not sent to the encoder.
- **Media.** `RtmpPublisherMedia` (`crates/restream-engine/src/rtmp/ingest_media.rs`) classifies
  FLV tags, stores sequence headers, runs the standby GOP cache and the input
  gate, and publishes `Flv` packets to the ring. Video DTS is the RTMP
  timestamp; PTS adds the signed 24-bit composition offset. Probe metadata goes
  to the control session; ordinary packets do not.
- **Enhanced RTMP ingest** (`hvc1` FourCC) is not implemented.
- **Play.** A `play` request with a valid key reads the active ingest's ring
  (`crates/restream-engine/src/rtmp/play.rs`). An invalid key or no active ingest gets
  `NetStream.Play.StreamNotFound`.

| Setting | Default | Range |
|---|---|---|
| `RESTREAM_RTMP_PORT` | 1935 | |
| `RESTREAM_RTMP_INGRESS_OWNERS` | 1 | 1–64; owners share the port with `SO_REUSEPORT` |
| `RESTREAM_RTMP_LISTENER_BACKLOG` | 1024 | |
| `RESTREAM_RTMP_MAX_CONNECTIONS` | 512 | 1–16384 |
| `RESTREAM_RTMP_MAX_CONNECTIONS_PER_IP` | 64 | 1–max connections |
| `RESTREAM_RTMP_HANDSHAKE_TIMEOUT_MS` | 10000 | 100–300000 |
| `RESTREAM_RTMP_PREAUTH_TIMEOUT_MS` | 10000 | 100–300000; time to reach an accepted publish |
| `RESTREAM_RTMP_MAX_MESSAGE_BYTES` | 8 MiB | 64 KiB–16 MiB − 1 |
| `RESTREAM_RTMP_INGEST_PARSER_BUDGET_BYTES` | 256 MiB | max message size–16 GiB; split across owners |
| `RESTREAM_RTMP_PREAUTH_BUFFER_BYTES` | 128 KiB | 16 KiB–1 MiB; socket buffers before auth |
| `RESTREAM_RTMP_STREAM_BUFFER_BYTES` | 8 MiB | 128 KiB–64 MiB; socket buffers after auth |

Failure behavior:

- A connection over the total or per-IP cap is dropped at accept.
- A declared message over the size limit closes the connection before its
  payload is buffered.
- A connection that would push its owner over its share of the parser budget
  is closed. The budget counts buffered input and completed media.
- Socket buffer sizes are requests. A failed `setsockopt` logs a warning and
  keeps the publisher.

### RTMP and RTMPS egress

RTMP outputs are leaves on egress fabric shards. Each shard is one OS thread
with one Compio runtime; the protocol engine and the socket workers share it.

```mermaid
flowchart LR
    Ring[("output RingBuffer")] --> Feed["RingFeed"]
    Feed --> Backend["RtmpShardBackend<br/>(egress-shard-N)"]
    Backend --> Engine["RtmpFabricEngine<br/>Handshaking, Negotiating, Publishing"]
    Engine --> Cache["RtmpPayloadCache<br/>Raw to FLV, shared per shard"]
    Engine --> Tls["TlsTcpConnection<br/>plain, or Rustls then kTLS"]
    Tls --> Poller["CompioTcpPoller"]
    Poller --> Dest["RTMP or RTMPS server"]
```

The diagram shows one RTMP output from its ring to the destination socket.

- **URL.** `rtmp://host[:port]/app/key` or `rtmps://…`. Both default to port
  1935, so an RTMPS destination on 443 must name the port. When the query
  contains `/`, the key is the text after the last `/` of `path?query`
  (`rtmp://host/live2?backup=1/<key>`). App and key are percent-decoded
  (`crates/restream-rtmp/src/egress_transport.rs`).
- **Mode.** Legacy mode (default) sends H.264. Enhanced mode also sends H.265
  as Enhanced RTMP `hvc1` packets
  (`crates/restream-core/src/codec/enhanced_rtmp_hevc.rs`).
  The `connect` command does not advertise a `fourCcList`.
- **Media.** The startup snapshot fixes the tracks once. More than one audio
  track is rejected. Raw audio without an AAC sequence header is dropped.
  Raw video becomes FLV in `RtmpPayloadCache`, shared by the shard's leaves
  (64 entries). Video uses DTS as the RTMP timestamp; audio uses PTS. Each
  type's timestamps are kept strictly increasing.
- **RTMPS.** Rustls completes TLS, then the session keys move to Linux kTLS
  (`crates/restream-engine/src/egress/tls/`). Only AES-GCM suites are offered. An unsupported
  suite or a kTLS install error fails the output; there is no userspace-TLS
  fallback. After the handoff, TLS 1.3 session tickets are discarded, so
  session resumption is not used. Post-kTLS TLS 1.3 `KeyUpdate` is supported:
  rustls' kernel connection derives the next traffic secrets, the RX kernel
  key is replaced before the next record is read, and an `update_requested`
  response is sent under the old TX key before the new TX key is installed.
  Malformed or failed key updates close the output without accepting records
  under stale keys. `RESTREAM_RTMPS_EXTRA_TRUST_ROOTS_PEM` adds
  bounded, reload-aware trust roots to the bundled web roots through the same
  shared cache as HTTPS HLS PUT; new TLS connections use a valid content change
  and keep last-known-good roots on a bad/missing update.
- **Socket.** One shared Compio `TcpStream` per leaf. RX reads are 4 KiB;
  staged and in-flight TX is bounded at 64 KiB by default
  (`crates/restream-engine/src/egress/backends/compio_tcp/stream.rs`).
  `RESTREAM_RTMP_EGRESS_CHUNK_SIZE` sets the chunk size (default 16384,
  clamp 128–1048576).
- **Failure.** A peer close, protocol error or TLS error removes the leaf and
  marks the output as ended unexpectedly. `EgressTask` records
  `rtmp_fabric_leaf` and the retry policy restarts it.

## SRT

SRT uses [srt-rs](configuration.md#srt-transport-configuration)
(`srt-proto`, `srt-transport`) on Compio. An `Owner` owns each UDP socket and
all SRT protocol state.

### SRT ingress owner

The listener runs one owner thread per seat: `srt-in-<port>` by default, or
`srt-in-<port>-<index>` when `RESTREAM_SRT_INGRESS_OWNERS` is above 1 (members
of one `SO_REUSEPORT` group). Each thread has its own Compio runtime (io_uring
only) and one `srt_transport::compio::Owner`.

```mermaid
flowchart LR
    Udp["UDP 0.0.0.0:10080"] --> Owner["srt_transport Owner<br/>(srt-in-port)"]
    Owner --> Resolver["ingress_resolver<br/>SrtIngestPolicyStore"]
    Owner -.->|"Connected, Probe,<br/>Disconnected, Fault"| Tokio["SrtServer<br/>(Tokio)"]
    Tokio -.->|"AttachPublisher, ProbeApplied,<br/>Disconnect"| Owner
    Owner --> Payload["PayloadWork<br/>chunked messages"]
    Payload --> Media["SrtPublisherMedia<br/>TsDemuxer"]
    Media --> Forward["forward_ingest_packets<br/>gate, standby GOP, timestamps"]
    Forward --> Ring[("source RingBuffer")]
```

The diagram shows that media stays on the owner thread; Tokio sees only
lifecycle and probe events (dotted).

- **Admission.** The resolver runs on the owner
  (`crates/restream-engine/src/srt/ingress_admission.rs`).
  A caller IP banned in either SRT scope is `FORBIDDEN` before any lookup
  (a non-blocking check; a contended ban table answers "not banned"). An
  empty key is `BAD_MODE`, an unknown key `UNAUTHORIZED`, a bad crypto or
  group mode `BAD_REQUEST`. An unknown key is a failed guess: the owner
  queues it (256, shared, lossy, `authFailuresDropped`) and Tokio records it
  against the caller IP like any failed SRT authentication. That is safe
  only because srt-rs answers INDUCTION statelessly behind a keyed SYN
  cookie, so a CONCLUSION comes from an address that received the
  listener's reply. It applies the input's latency and encryption.
  Tokio then checks IP bans, pipeline authentication, duplicate publishers and
  read targets; a rejection disconnects that peer. The session loop shared by
  every peer awaits no engine lock. The lookup and the registration run off
  it, one task per connecting peer, and so does an `srt_call` caller's
  registration (`crates/restream-engine/src/srt/tokio_ingress/admission.rs`),
  so a slow lookup or a contended registration delays only that peer's
  admission. An attached publisher's probe applications and its finish run
  in that publisher's own task, in event order
  (`crates/restream-engine/src/srt/tokio_ingress/peer_work.rs`): a stalled
  probe application delays only its own peer. Receive-quality telemetry
  writes the publisher's own ingest state, and the deleted-pipeline check
  skips a tick while the ring map is being written. Ingest selection is
  serialized per pipeline (`ingests.selection`, keyed by pipeline id), so a
  holder stuck on one pipeline delays no other pipeline's registration,
  probe or disconnect.
  The lookup has a 5 s deadline (expiry disconnects the peer); registration
  has none. In flight are at most `RESTREAM_SRT_MAX_PEERS_PER_IP` admissions
  per client IP and the Owner's peer table size (srt-rs `max_peers`, 4096)
  per listener, the Owner's own peer limits, plus 4 publish admissions per
  stream key (one pipeline: its reconnect churn from many IPs; readers are
  not counted, so a viewer burst is admitted). Tasks whose peer already left
  count, which is what the caps bound: a connected peer is already counted
  by the Owner. A peer over any bound is disconnected at once without a
  lookup (logged at warn). A task is never aborted, because registration
  precedes its result. A peer that disconnects meanwhile is marked gone: its
  task registers nothing once its lookup answers and finishes a registration
  that raced the mark itself, and anything that raced even that is finished
  in a task of its own, so a reconnect on the same key is not refused as a
  duplicate.
  Listener exit waits for every in-flight admission and finishes late
  registrations, so a restart on the same engine never finds the key held as
  a duplicate publisher. A panicking admission task is counted as a
  contained panic and its peer disconnected. A reader admitted concurrently
  with its publisher can overtake the publisher's registration; it is
  refused with "no active ingest" and retries.
- **Bridges.** Commands to the owner: `AttachPublisher`, `AttachReader`,
  `ProbeApplied`, `Disconnect`, `Shutdown` (256 per owner). Events to Tokio:
  `Connected`, `Probe`, `Disconnected`, `Fault` (256, shared)
  (`crates/restream-engine/src/srt/ingress_types.rs`). Tokio retains at most one deferred
  command; a full Owner command bridge backpressures event consumption, the
  application of finished admissions and the delivery of probe answers,
  instead of growing a reply queue behind another Owner's topology churn.
  Every `Probe` gets exactly one `ProbeApplied`, in order: a publisher's task
  answers its own (a panicking application is answered with no ring), and
  the loop answers a probe for any other peer at once. At most one answer per
  publisher waits for the command slot, since each publisher has at most one
  probe in flight. Shutdown delivers the accepted command before the native
  Owner's peer drain; listener exit then waits for each publisher task to
  apply what was queued and finish its attempt.
- **Payload work.** Messages stay in packet chunks. A 64-slot owner-local work
  list holds them; a visit consumes at most 64 chunks, 16 per message, and
  retires at most 64 actions. Events keep queue order, so a disconnect never
  overtakes queued media (`crates/restream-engine/src/srt/ingress_owner_payload.rs`).
- **TSBPD readiness.** The pinned srt-rs receiver releases only the circular
  sequence head when its play time is due. A later packet with an earlier
  timestamp cannot bypass it. A duplicate DATA readiness check inspects that
  head, not the retained receive window; pending peer-shutdown scheduling uses
  the head's deadline too. This removes a window-sized scan inside one Owner
  visit rather than adding a second Restream-side delivery scheduler.
- **Probe hold.** Before attach, an owner holds up to 2.5 MB per peer and
  32 MiB in total. After the probe it holds up to 4 MiB per publisher, 64 MiB
  per owner, for 2 s; overflow publishes to the current ring. Each publisher
  has at most one `Probe` in flight to Tokio; a newer probe found meanwhile
  replaces any earlier queued one and is sent when Tokio answers, so PMT
  churn costs Tokio one probe application per round trip, not one per PMT.
- **Reader deferral.** A read peer whose send window is closed defers up to
  32 fragments, 1024 per owner. A peer past its own limit is disconnected as
  overloaded (`overloadDisconnects`); when the owner budget is spent, the peer
  with the largest backlog is, never a newcomer with a short one
  (`crates/restream-engine/src/srt/ingress_owner_send.rs`).
- **Retirement.** A locally closed peer retires after its terminal event or
  500 ms. Stale commands for a retired peer are counted (`staleCommands`).
- **Fault.** An owner fault ends its thread. A panic on the owner thread
  outside per-peer media containment (srt-rs service, the admission resolver,
  command apply) is caught at the thread entry and takes the same path: it is
  counted as a contained panic, sets `ingressOwner.faulted`, sends `Fault` and
  tears the Owner down canonically; if that teardown panics too the Owner is
  leaked rather than dropped. The listener supervisor restarts the whole
  listener with backoff from 1 s to 30 s, reset after 60 s of health
  (`src/infrastructure/bootstrap/listener_supervisor.rs`).
- **Metrics.** `srtListener.ingressOwner` in engine status, with no peer or
  StreamID labels (see [Observability](observability.md)).

| Setting | Default | Notes |
|---|---|---|
| `RESTREAM_SRT_PORT` | 10080 | invalid values fall back to the default |
| `RESTREAM_SRT_INGRESS_OWNERS` | 1 | clamp 1–CPU count |
| `RESTREAM_SRT_UDP_BUF_BYTES` | 8 MiB | socket buffer request, ingress and egress |
| `RESTREAM_SRT_MAX_PEERS_PER_IP` | 64 | clamp 1–4096 |
| `RESTREAM_SRT_INGRESS_WINDOW_MEMORY_BYTES` | available memory / 4 / owners | 0 disables |
| `RESTREAM_SRT_PASSPHRASE`, `RESTREAM_SRT_PBKEYLEN` | unset, 32 | used only when no SRT ingest config is saved |

Ingest latency comes from the saved SRT ingest policy: default 250 ms, valid
20–8000 ms. A passphrase is 10–79 bytes; key length is 16, 24 or 32
(`crates/restream-domain/src/domain/srt_ingest.rs`).

Handshake latency is directional: each receive delay is the maximum of the
local receive request and the peer's send-delay request, not a shared maximum
across both directions. Encrypted sessions keep independent receive and send
keys and refresh state; receiving a peer's key refresh does not rotate local
send keys. The srt-rs Owner rotates each encrypted session's send key itself at
the KM refresh threshold, with a fresh random key, so the engine handles no
`KeyRefreshNeeded` event. A failed rotation closes the session.

The transport bounds repeatable work for packet/control processing and service
visits so a replayed future receive head cannot repeatedly scan the whole
window and starve peers sharing an Owner. This is not a blanket constant-time
guarantee: retirement and expiry work is amortized over retained state.
TLPKTDROP expires only a gap at the unread receive-buffer head. An unread
packet before a loss keeps that loss recoverable; the connection alternates
ready delivery and newly exposed gap expiry within its existing visit budget.

### SRT call inputs

An `srtCall` input reverses the handshake: the engine is the caller.
`converge_srt_call_inputs` writes the enabled rows through
`MediaEngine::converge_srt_calls`; the SRT server's Tokio loop (`CallSupervisor`,
`crates/restream-engine/src/srt/calls.rs`) resolves every listed host on the process
resolver (`crates/restream-engine/src/resolver.rs`, one 5 s deadline) off the loop and sends
`IngressCommand::Call` to Owner 0, whose caller side holds an IPv4 and an
IPv6 socket (each bound on first use) and dials through its caller pool
(`CALLS_IN_FLIGHT` handshakes at once, more queued). The Owner keys sessions
by `SessionId::{Peer, Caller}`, so a call's events, stats, disconnect and
retirement take the same paths as an admitted peer's. On `Connected` Tokio
registers the call as a publisher of its input, without stream-key or IP
checks, and its media runs on the Owner like any publisher's. A failed or
ended call redials with backoff (1 s doubling to 30 s); a call whose row left
or changed is hung up, including one the pool admits late. The supervisor
commands the Owner only when the bridge's one command slot is free.

### SRT Stream ID

`crates/restream-engine/src/srt_stream_id.rs` accepts these shapes (case-sensitive):

```text
publish:<key>   publisher:<key>
read:<key>      play:<key>      subscriber:<key>   request:<key>
<key>
#!::r=<key>,m=publish
#!::r=<key>,m=request    #!::streamid=<key>
```

A bare key publishes. Only `play`, `read`, `subscriber` and `request` select
read; any other prefix publishes. Trailing NULs and whitespace are trimmed and
the query is stripped. A slash stays part of the key.

### SRT bonding

A publisher-created Broadcast or Backup group becomes one logical input.
Restream answers every bonded leg with one receiving-group id, random per
listener lifetime and shared by all owners. A direct caller gets no group
response. Matching Stream IDs on independent sockets do not form a bond.

For egress, `bond=` adds legs to one logical caller:

```text
srt://primary:10080?streamid=publish:key&bond=backup1:10080,backup2:10080&type=broadcast
```

- `type=backup` (default) or `type=broadcast`.
- All legs must reach the same remote receiving group. A leg that answers from
  another group fails the whole output. An unreachable leg is only degradation.
- **Backup failover.** srt-rs keeps the active leg's unacknowledged sends.
  When the active leg breaks, or goes silent for
  `max(60 ms, 2·SRTT + 4·RTTVar)`, the standby takes over and replays that
  flight at the same sequences before new data, so the receiver loses
  nothing. A takeover the standby's window cannot hold, or a flight longer
  than the history bound, is refused; the output then redials.
  `srt.backup-failover` proves this live.
- All legs must use one address family; a mixed bond fails the output.

### SRT egress

SRT outputs share one MPEG-TS muxer per pipeline and stage. Shard leaves send
its chunks through one owner per shard and address family.

```mermaid
flowchart LR
    Ring[("output RingBuffer")] --> Mux["start_shared_ts_muxer<br/>TsMuxer (restream-media)"]
    Mux --> Chunks[("TsChunkRing")]
    Chunks --> Leaf["SrtShardBackend<br/>SrtFabricLeaf (egress-shard-N)"]
    Leaf --> Engine["SrtEgressEngine<br/>1316-byte messages"]
    Engine --> Owners["SrtOwners<br/>one Owner per family"]
    Owners --> Udp["shared caller UDP socket"]
    Udp --> Dest["SRT receiver"]
```

The diagram shows one SRT output from its ring to the remote receiver.

- **URL.** `srt://host:port?streamid=…&passphrase=…&pbkeylen=…&latency=…&bond=…&type=…`.
  `latency` is in milliseconds and proposes the session's TSBPD delay; invalid
  values are rejected at the API boundary (`crates/restream-srt/src/egress_connect.rs`).
  Restream is always the caller.
- **Muxer.** `start_shared_ts_muxer` (`crates/restream-engine/src/shared_ts_muxer.rs`) runs on
  the MEDIA executor. It is keyed by pipeline and stage. With
  `RESTREAM_SRT_EGRESS_MUXER_MAX_OUTPUTS_PER_SHARD` above 0 (max 10000),
  outputs split across up to `RESTREAM_SRT_EGRESS_MUXER_MAX_SHARDS` muxers
  (default 64), keyed with `:srt-mux-shard:<index>`.
- **Owner.** Each `(shard, address family)` has at most one owner, created on
  demand: one caller UDP socket, one caller pool, one TX pool. A full window
  parks the leaf; there is no Restream transport queue
  (`crates/restream-engine/src/egress/backends/srt/owner_set.rs`).
- **Failure.** A peer-group collision or a mixed-family bond fails the output.
  An owner fault fails that family's leaves only. Tokio notices an ended leaf
  within 250 ms, records `srt_fabric_leaf`, and the retry policy restarts it.

| Setting | Default | Range |
|---|---|---|
| `RESTREAM_SRT_CONNECT_TIMEOUT_MS` | 10000 | per leg |
| `RESTREAM_SRT_EGRESS_CONNECT_CONCURRENCY` | 64 | 1–4096 connects in flight per owner |
| `RESTREAM_SRT_EGRESS_TX_CAPACITY` | 16 | 1–4096 TX slots per owner |
| `RESTREAM_SRT_EGRESS_GSO` | true | UDP GSO |

## HLS

### HLS push ingest

Encoders push an MPEG-TS or fMP4 HLS stream over HTTP to the dashboard port,
under the input's stream key:

```text
http://<host>:<httpPort>/ingest/hls/<streamKey>/<playlist>.m3u8
```

```sh
ffmpeg -re -i input.mp4 -c:v libx264 -g 60 -c:a aac \
  -f hls -hls_segment_type fmp4 -method PUT -hls_time 2 \
  http://HOST:3030/ingest/hls/KEY/index.m3u8
```

```mermaid
flowchart LR
    Enc["encoder PUT or POST"] --> Handler["hls_ingest_handler<br/>key check, bounded body"]
    Handler --> Dispatch["HlsIngest::dispatch<br/>playlist parse (blocking pool)"]
    Dispatch -->|"channel, 2 objects"| Session["session task<br/>(restream-media, hlsIngest)"]
    Session --> Ordering["ordering::Session<br/>sequence, gaps, renditions"]
    Ordering --> Publisher["SegmentPublisher<br/>TS or fMP4 demux, pacing"]
    Publisher --> Ring[("source RingBuffer")]
```

The diagram shows one uploaded object from the HTTP handler to the ring.

Sources: `src/api/hls_ingest.rs`, `crates/restream-engine/src/hls_ingest/`,
`crates/restream-engine/src/ingest_publisher.rs`.

- **Objects.** `.m3u8` playlists, `.ts` segments, and fMP4 `.mp4` or `.m4s`
  objects. PUT and POST store; DELETE answers `200` and deletes nothing.
  Segment URIs must be relative to their playlist. The first media object
  fixes the container; a later object of the other container gets `415`.
  To copy ADTS AAC into fMP4, add `-bsf:a aac_adtstoasc`; the harness does
  this (`crates/test_harness/src/test_harness/hls_push_duty/options.rs`).
- **Authorization.** The stream key is checked like an RTMP or SRT key,
  under the `hls-publish` rate-limit scope. A keyed input may additionally
  require HTTP Basic via write-only `pushAuth` configuration. Every PUT,
  POST and DELETE checks both before reading any body byte; missing or wrong
  Basic credentials receive `401`. Salted password verification uses a
  bounded blocking lane, never a Tokio worker or media Owner; saturation
  returns `503`. Generated URLs never contain these credentials. The route
  is outside the dashboard session check. Use HTTPS through a TLS proxy.
- **Session.** The first accepted object registers an `hls` input attempt. It
  ends on `EXT-X-ENDLIST` after the last listed segment, after
  max(3 × target duration, 10 s) without an object, or when the input goes
  away. A panic ends only that session.
- **Ordering.** A segment no playlist lists yet is held (`202`). Segments
  publish in `EXT-X-MEDIA-SEQUENCE` order. A gap is skipped after one target
  duration once later segments are ready. After a skipped segment (a gap, a
  window slide or a missing init) or a segment that failed to demux, that
  rendition's video waits for its next keyframe; audio passes. A master
  playlist selects the
  highest-`BANDWIDTH` variant; other variants get `200` and are dropped.
  Without a master the first media playlist is followed and published at
  once. Encoders such as FFmpeg's `-var_stream_map` write the master after
  every rendition's first segment and playlist, so before a master a
  second media playlist keeps its held segments until the master selects
  it or it lists again; the audio's first segment can therefore reach the
  ring before the video's.
- **Separate audio.** When the variant names an `EXT-X-MEDIA` audio rendition
  (`DEFAULT=YES`, else `AUTOSELECT=YES`, else the first with a `URI`), that
  playlist is followed too. Video and audio merge onto the ring in DTS order.
  A rendition that stalls delays the other by at most three target durations.
  A rendition that re-anchors adopts another's offset only when the two
  crossed the same generation (see Discontinuities), so a shared timeline
  break lands on one new timeline whatever the raw jump; a variant switch or
  init change keeps the clock and uses raw proximity instead.
- **fMP4.** The `EXT-X-MAP` names the init segment. Identical init bytes under
  a new URI change nothing; new bytes rebuild the demuxer and re-anchor on
  the same clock (an init change is not a timeline break). The last applied
  init per rendition stays with the stream key, so a restarted session reuses
  it; `EXT-X-ENDLIST` or a refused init
  clears it, and deleting the input forgets it. Each fragment needs a `tfdt`.
  An HEVC sample is a keyframe only when it is a sync sample and an IRAP
  picture (NAL types 16–23).
- **Discontinuities.** Ordering classifies every mark before the publisher
  sees it. An encoder restart (sequence or names go back) or
  `EXT-X-DISCONTINUITY` is a *timeline break*: it starts a new epoch and
  increments a generation shared by every rendition that crosses the same
  break. Timestamps continue after the last forwarded ones, and a rendition
  on the old generation never lends its offset to one on the new generation,
  so a sub-window forward jump (an SSAI ad) cannot survive as a gap. A
  variant switch (same clock, only rendition 0 marks it) and a changed
  `EXT-X-MAP` init *keep the clock*: the re-anchored rendition may adopt a
  nearby rendition's offset by raw proximity, which keeps A/V aligned.
- **Pacing.** Released media reaches the ring at media pace. Media that is
  behind is published at once, up to one target duration. A session takes
  new objects only while less than two target durations of media, and at most
  128 MiB, wait to publish. A poll applies one object, publishes one
  64 KiB chunk (`PUBLISH_CHUNK_BYTES`), or converts one step of at most 256
  released fMP4 samples (`MAX_SAMPLES_PER_STEP`); an object ends only once
  its released samples are all converted. The TS demuxer reuses its staging
  allocation when joining a partial packet with the next chunk; it still
  copies that join. fMP4 decodes and plans a whole bounded `moof` in the
  poll that first reaches it (about 0.5 ms at 16384 samples on a Zen 1 VM),
  and its box walk counts nested boxes toward the 4096-step bound.
- **Standby.** A push or pull session whose input is not selected caches its
  newest complete GOP in a `StandbyGopCache` without forwarding. Promotion
  replays that GOP once before its next live packet; a failed object, changed
  init or discontinuity clears the cache.
- **Bad segment.** A segment that fails to demux is dropped and counted. The
  timeline re-anchors and publishing continues.
- **Known limit.** An init lost on the wire under the same URI is invisible;
  the next run may build ADTS headers from the old audio config.

| Status | Meaning |
|---|---|
| `200` | stored, or dropped as another variant; any DELETE |
| `202` | held until a playlist lists it |
| `400` | malformed object or invalid path |
| `403` | wrong key, disabled input or banned IP |
| `405` | method other than PUT, POST, DELETE |
| `408` | no upload slot within 10 s; body silent for 10 s; body longer than max(4 × target duration, 40 s) |
| `409` | another publisher holds the input |
| `413` | over a size bound |
| `415` | unsupported extension, container or codec; fMP4 media without `EXT-X-MAP` |
| `503` | session unavailable, shared budget exhausted (`Retry-After: 1`), or the key's stored input configuration is unreadable (not counted toward a ban) |

| Bound | Value |
|---|---|
| Playlist | 1 MiB |
| Segment or fMP4 object | 64 MiB |
| fMP4 init | 4 MiB |
| Uploads in flight per key | 2 |
| Held segments per key | 8 or 128 MiB, oldest evicted |
| Segment bytes per key | 128 MiB; chunked bodies claim it in 4 MiB steps |
| All sessions | 512 MiB, never waited for |
| fMP4 per segment | 4096 box-walk steps, 64 fragments, 256 KiB per `moof`, 16384 samples |

Playlists use only the shared budget and never wait for a per-key share.

### HLS pull ingest

An `hlsPull` input has no listener. `HlsPullTask` (`crates/restream-engine/src/hls_pull.rs`)
fetches a remote live HLS origin and feeds the push session path as protocol
`hls-pull`.

```mermaid
flowchart LR
    Origin["remote HLS origin"] --> Fetch["fetch<br/>guarded resolver, redirects"]
    Fetch --> Task["HlsPullTask<br/>variant choice, refresh"]
    Task --> Namespace["namespace rewrite<br/>pull/sN.ts, pull/m-hash.mp4"]
    Namespace --> Body["ObjectBody"]
    Body --> Dispatch["HlsIngest::dispatch<br/>DispatchOrigin::Pull"]
    Dispatch --> Session["push session path"]
```

The diagram shows a pull feeding the same session code as a push.

- **Source.** An `http` or `https` playlist URL, a variant rule
  (`highestBandwidth`, the default, or `lowestBandwidth`) and optional
  credentials: bearer, cookies, basic or request headers. Credentials are
  write-only. A URL with userinfo is refused.
- **Variant.** The rule applies among variants whose `CODECS` are all
  supported (`avc1`, `avc3`, `hvc1`, `hev1`, `mp4a.40.2`), or among all
  variants when none qualifies. The master is resolved again after a 401,
  403 or 404 on the media playlist, and after a failed retry burst.
- **Audio.** A separate `EXT-X-MEDIA` audio rendition is followed too
  (`pull/a/`). Its failures do not stop video; after six failed cycles in a
  row the pull drops audio and continues video-only. It re-arms the rendition
  at the next master resolution the video itself triggers (an expired video
  variant URL or a failed video retry burst): a fresh six-cycle budget, so a
  rendition that recovered is followed again without restarting the pull.
  An audio 404 also re-resolves the master but never re-arms the rendition,
  so a broken one cannot loop; there is no timer-based retry.
- **Credentials.** They go only to the source's own origin (scheme, host and
  port). Each pull has its own cookie jar.
- **Redirects.** At most 10. `https` to `http` is refused. A cross-origin hop
  is refused when the pull has credentials or the target fails the address
  guard.
- **Address guard.** Loopback, link-local, private, unique-local, CGNAT and
  `localhost` targets are fatal, unless the source itself is private. The
  guard checks every resolved address and connects to those addresses only.
  Names resolve on the process resolver with a 5 s deadline; the source's own
  private-address check also ends at once when the pull is cancelled, so the
  reconciler that cancels and joins a pull never waits on its DNS.
  Proxy environment variables are ignored.
- **Refresh.** Every target duration, or half of it after a reload with
  nothing new, never faster than 500 ms. A live playlist starts at the
  segment at least three target durations from its end; an ended playlist
  starts at its first segment.
- **Refused playlists.** `EXT-X-KEY` or `EXT-X-SESSION-KEY` with a method other
  than `NONE`, and `EXT-X-BYTERANGE`, end the task.
- **Retries.** 200 ms doubling to 5 s. After six failures in a row the pull
  waits 30 s. A segment that fails four times is skipped.
- **Timeouts.** Connect 5 s, request 20 s (`crates/restream-engine/src/hls_pull/fetch.rs`).
- **Logs.** URLs are logged without userinfo, query, or path segments that
  contain `=`.
- **End.** `EXT-X-ENDLIST` ends the task after the last segment. A fatal error
  ends it; the registry may restart it after 30 s. Cancellation stops it at
  the next await and dispatches nothing more.

### HLS PUT egress

An `http://` or `https://` output uploads MPEG-TS segments and a playlist to
the target. The pipeline has one MPEG-TS segmenter. The first HLS output
starts it on its own ring, and later HLS outputs of the pipeline share it.

```mermaid
flowchart LR
    Ring[("output RingBuffer")] --> Seg["run_hls_segmenter<br/>TsPacketFeeder"]
    Seg --> Store[("HlsStore")]
    Store --> Backend["HlsPutShardBackend<br/>UploadPolicy (egress-shard-N)"]
    Backend --> Poller["CompioTcpPoller"]
    Store --> Reqwest["start_hls_put_upload<br/>reqwest (https without kTLS)"]
    Poller --> Dest["HTTP origin"]
    Reqwest --> Dest
```

The diagram shows both upload transports reading the shared segment store.

- **Transport.** With `RESTREAM_HLS_PUT_FABRIC` (default true), `http://` and
  kTLS-capable `https://` outputs run on fabric shards. Other `https://`
  outputs use the Reqwest uploader. An `hls://` output keeps the segmenter
  running and uploads nothing.
- **Segments.** A segment is cut on a keyframe after
  `RESTREAM_HLS_MIN_SEGMENT_MS` (default 1000). The accumulator starts at
  `RESTREAM_HLS_SEGMENT_CAPACITY_BYTES` (default 8 MiB) and grows as needed.
- **Upload.** Each segment is PUT as `video/mp2t`, then the playlist as
  `application/vnd.apple.mpegurl`. The playlist lists the last three
  acknowledged segments. At most five segments wait; the oldest is dropped.
  Restream never sends DELETE (`crates/restream-engine/src/hls/upload_policy.rs`).
- **URL.** A `file=` query value is replaced per segment; otherwise segments
  go next to the playlist path (`crates/restream-engine/src/hls/upload_policy.rs`).
- **Retries.** A `2xx` acknowledges. `408`, `425`, `429`, other non-4xx
  answers and transport errors retry with 200 ms doubling to 5 s. Other `4xx`
  answers end the output. A segment retries for max(segment duration, 1 s);
  the playlist retries with its newest state.
- **Stop.** A removed output sends one final playlist with `EXT-X-ENDLIST`. An
  output whose stage ended abandons without it.

### HLS preview

The dashboard preview is fMP4 HLS, served on the HTTP port. It starts on the
first request and stops after `RESTREAM_HLS_IDLE_TIMEOUT_MS` (default 60000)
without a playlist fetch.

```mermaid
flowchart LR
    Ring[("source or input RingBuffer")] --> Graph["HlsPreviewGraph<br/>hevc_to_h264 lease for HEVC"]
    Graph --> Seg["run_hls_fmp4_segmenter<br/>(restream-media, HlsFmp4)"]
    Seg --> Muxers["VideoRenditionState +<br/>AudioRenditionState"]
    Muxers --> Store[("Fmp4HlsStore")]
    Store --> Api["hls handlers<br/>(src/api/hls.rs)"]
    Api --> Browser["browser"]
```

The diagram shows the preview path from the ring to the browser.

- **Routes.** `/hls/{pipeline_id}/` and `/hls/inputs/{input_id}/`, each with
  `master.m3u8`, `video/index.m3u8`, `video/init.mp4`, `video/segN.m4s`,
  `audio/{track}/index.m3u8`, `audio/{track}/init.mp4` and
  `audio/{track}/segN.m4s` (`src/api/router.rs`). `/hls/{pipeline_id}` and
  `/hls/{pipeline_id}/index.m3u8` return the primary playlist.
- **Codecs.** H.264 `avc1`, H.265 `hvc1` and AAC `mp4a`, with RFC 6381
  `CODECS` from the sample entries. An HEVC program preview has two forms:
  `/hls/{pipeline_id}/` goes through the shared `hevc_to_h264:from:source`
  stage (FFmpeg), and `/hls/{pipeline_id}.hevc/`, which the dashboard asks
  for when the browser reports it decodes H.265, segments the source ring as
  it is, with no stage. Input previews have the same pair
  (`/hls/inputs/{input_id}.hevc/`); both forms read the input's one preview
  ring, which is released only when neither plays. The forms are separate
  preview stores; pipeline and input ids never contain a dot.
- **Window.** The playlist advertises `RESTREAM_HLS_MAX_SEGMENTS` (default
  20) segments and keeps 6 more fetchable. `EXT-X-TARGETDURATION` starts at
  the first segment's duration and never decreases.

## MoQ

MoQ negotiates moq-lite (`moq-lite-03` to `moq-lite-06`) or IETF MOQT
drafts 14–22 using `moq-net` on Compio QUIC. One listener serves publishers
(ingest) and viewers (origin); transport sessions run on `moq-ingest` while
served origin generations, pumps and watchers run on the dedicated
`moq-origin` Compio thread. `moq-mux` publishes both hang `catalog.json`
(plus its compressed form) and MSF `catalog`; media tracks use LOC.
A checked local adapter (`moq_transport::local`) preserves the `!Send`
transport owner while satisfying moq-net's `Send + Sync` transport bounds.

`crates/restream-moq/src/` implements media/catalog conversion helpers,
cache budgets, tokens, URL parsing and TLS configuration builders. It is
not just a serialization package. The root application's
`crates/restream-engine/src/moq/mod.rs` re-exports these helpers; live QUIC/WebTransport
endpoints and session drivers remain in `crates/restream-engine/src/moq_transport/`,
`crates/restream-engine/src/moq/ingest/`, `crates/restream-engine/src/moq/origin/` and
`crates/restream-engine/src/egress/backends/moq/`. Those root owners choose the listener or fabric
runtime; the lower-crate dependency does not imply a task or thread handoff.

| Setting | Default | Notes |
|---|---|---|
| `RESTREAM_MOQ_INGEST_LISTEN` | off | UDP socket address, for example `0.0.0.0:4443` |
| `RESTREAM_MOQ_TLS_CERT` | none | PEM certificate chain; required when listening |
| `RESTREAM_MOQ_TLS_KEY` | none | PEM private key; required when listening |
| `RESTREAM_MOQ_MAX_CONNECTIONS` | 64 | clamp 1–4096; handshakes and publishers |
| `RESTREAM_MOQ_ORIGIN_MAX_VIEWERS` | 64 | clamp 1–4096; viewers across all pipelines |
| `RESTREAM_MOQ_MAX_CONNECTIONS_PER_IP` | 16 | clamp 1–4096; connections of any kind per IPv4 address or IPv6 /64 |

An invalid setting logs `restream.moq.ingest.config_invalid` and the listener
stays off. An unreadable or oversized PEM or a bind error logs
`restream.moq.ingest.start_failed`; the listener supervisor then retries the
start, and restarts a listener whose `moq-ingest` thread panicked
(`restream.moq.ingest.faulted`), whose `moq-origin` owner panicked
(`restream.moq.origin.faulted`), or whose accept loop ended without a shutdown,
after 1 s doubling to 30 s, counted in `moqListener.restarts` on
`/api/v1/engine/health`. `moqt://` egress does not need the
listener.

### MoQ ingest

Two OS threads start with the listener. `moq-ingest` runs a Compio runtime that
owns the QUIC endpoint, every transport connection, publisher frame conversion
and ring publication; `moq-origin` owns served generations, source-ring pumps
and track-set watchers. Tokio only admits the publisher, applies the probe and
records the disconnect.

```mermaid
flowchart LR
    Pub["publisher<br/>native QUIC or WebTransport"] --> Accept["transport::accept<br/>ALPN, CONNECT (moq-ingest)"]
    Accept --> Setup["Server::accept_request<br/>moq-lite or IETF SETUP"]
    Setup --> Route{"token or<br/>subscriber role?"}
    Route -->|yes| Origin["MoQ origin attach<br/>(moq-ingest → moq-origin)"]
    Route -->|no| Session["ingest session<br/>announce, catalog"]
    Session -.->|"admit, probe"| Tokio["TokioLifecycle<br/>(Tokio)"]
    Session --> Tracks["IngestTrack / CmafTrack"]
    Tracks --> Media["PublisherMedia"]
    Media --> Forward["forward_ingest_packets"]
    Forward --> Ring[("source RingBuffer")]
```

The diagram shows a publisher connection from QUIC accept to the ring.

- **Transport.** The ALPN picks the native QUIC wire: moq-lite or
  `moqt-14` through `moqt-22`. `h3` is WebTransport, whose CONNECT must offer
  a supported MoQ subprotocol (else HTTP `400` and close `0x10b`). A CONNECT
  that fails to decode closes with `0x10e`. HTTP/3 frames and capsules are
  bounded to 64 KiB. The transport handshake and SETUP each have 10 s
  (`crates/restream-engine/src/moq_transport/`). Library drivers run on the owner, not Tokio.
- **Routing.** A connection with a non-empty `token` (CONNECT query or SETUP
  path query) or the subscriber role goes to the origin. Any other is a
  publisher.
- **Stream key.** The last segment of the connection path, without the query.
  When the path is empty, the first announced broadcast names it (a trailing
  `.hang` or `.msf` is removed). The key is checked under the `moq-publish` scope and
  registers an input attempt as protocol `moq`. An unknown key or ban closes
  the session as unauthorized; a held input as duplicate.
- **Catalogs.** A `.msf` broadcast prefers MSF, and `.hang` prefers hang;
  other names race both subscriptions on the owner, without spawned tasks.
  A missing profile falls back; malformed catalogs fail promptly. The
  upstream MSF consumer maps to the shared hang model before selection.
  Local `moq-msf` deserializer bounds apply before shared initialization data
  expands: 32 MiB serialized input and 32 MiB aggregate resolved init strings.
  No second hand-written catalog parser is used.
- **Tracks.** The first ranked H.264 or H.265 rendition becomes video; up to
  eight AAC renditions become audio tracks in catalog order. Others are logged
  as `restream.moq.ingest.track_rejected`. A catalog with no usable track ends
  the session. Later catalog versions are read too, but they only add: a
  track name not seen before is subscribed (logged as
  `restream.moq.ingest.track_added`; video only while the session has none,
  AAC up to the same eight) and the session probes again once the previous
  probe was answered. A version that removes or retypes a track changes
  nothing; a publisher that changes renditions must reconnect. An update
  that ends, fails to parse or panics stops the following, not the media.
- **Frames.** LOC carries a property block and codec payload; upstream
  `moq_loc::decode` slices without copying and honors per-frame Timescale.
  Legacy hang timestamps and CMAF remain accepted. Empty duration or
  discontinuity markers are skipped, not counted as malformed. Video becomes
  Raw Annex B with missing keyframe parameter sets restored; AAC gets ADTS.
  LOC/legacy carry presentation time, so DTS uses the catalog `jitter`;
  CMAF uses the HLS fMP4 demuxer and retains real decode times.
- **Publication.** The same path as SRT after demux: input gate, standby GOP,
  timestamp mapping, ring. Packets are held (4 MiB, 2 s) while the probe
  resizes the ring.
- **Limits.** Each ends the session: no announcement, broadcast or catalog
  within 10 s each; no frame for 20 s; a frame over 16 MiB; 64 malformed
  frames in a row (a single bad frame is dropped). A catalog that hang/MSF
  refuses, or whose parser panics, ends the session as a protocol violation.
  Parser panics are counted as contained; the input is released with that
  reason (`crates/restream-engine/src/moq/ingest/session.rs`).
- **Shutdown.** The endpoint closes with code 0, sessions get 1 s, then the
  rest are dropped and their inputs released.

### MoQ origin

The same listener serves a pipeline straight to viewers: the dashboard player
over WebTransport, or a moq-lite/IETF client over native QUIC. The viewer's
transport session stays on `moq-ingest`; admission, generation attach/serving
and retirement live on the dedicated `moq-origin` owner.

```mermaid
sequenceDiagram
    participant UI as MoqPreview (browser)
    participant API as POST /api/v1/pipelines/{id}/moq-token
    participant L as moq-ingest listener
    participant O as moq-origin owner
    participant R as pipeline RingBuffer
    UI->>API: mintMoqPreview(pipelineId)
    API-->>UI: token, url, broadcast, expiresAt, certificateSha256
    UI->>L: WebTransport CONNECT url?token=… (normal TLS checks)
    Note over UI,L: on failure, retry with serverCertificateHashes = certificateSha256
    L->>L: MoQ SETUP (accept_request)
    L->>L: admit: verify token, take ViewerSlots slot
    L->>O: Attach command (bounded channel)
    O->>O: resolve pipeline, join/install generation, start broadcast pump
    R-->>O: RingPublisher reads batches, HangBroadcast writes shared-Bytes groups
    O-->>L: OriginSession (publisher, closed token, viewer count)
    L-->>UI: complete SETUP; subscribe catalog.json and tracks (@moq/watch)
    O-->>L: shared catalog and media Bytes
    L-->>UI: catalog and media groups
```

The diagram shows a dashboard preview subscribing to a pipeline.

- **Token.** `POST /api/v1/pipelines/{id}/moq-token`
  ([API](api-reference.md)) returns `{token, url, broadcast, expiresAt,
  certificateSha256}`, or `409` when the listener is off. The token is
  `v1.<pipeline>.<expiry>.<HMAC-SHA256>` under a random key created on first
  use in this process (`crates/restream-moq/src/token.rs`). It admits only its
  own pipeline and must be used within 60 s. An open session does not expire
  with its token.
- **Admission.** A missing, forged or expired token is refused as
  unauthorized. When `RESTREAM_MOQ_ORIGIN_MAX_VIEWERS` viewers are playing,
  the next gets application error 1. An admitted viewer leaves the connection
  count.
- **Serving.** The first viewer of a pipeline starts a served generation: one
  broadcast, named by the pipeline id. A pump task on `moq-origin` reads the
  ring in batches (64 units or 1 MiB) and sleeps until the ring publishes.
  Viewers of one pipeline share it; the last viewer to leave sets its retire
  flag and coalesces onto the origin's shared one-slot wake, stopping a
  generation that was started for viewers. A pipeline with no usable media is
  refused as not found. An attach
  waiting on a pipeline's locks occupies only its own owner task; the owner
  loop and `moq-ingest` keep serving other viewers and publishers.
- **Generations.** A generation's track set is fixed. A watcher on the
  `moq-origin` runtime re-resolves the pipeline's track set (video/audio presence
  and the codec configuration identity the catalog describes) when the ring's
  track metadata changes and on an absolute one-second deadline that
  publications cannot push back. Presence is the ring's current track set
  (including tracks a pipeline-target backup forwards), so a promoted input
  that reports no probe metadata does not look like media loss; the selected
  ingest and its disconnect record only detect total media loss. Codec
  configuration identity comes from the retained ring/catalog. When the set
  differs, the origin publishes a fresh broadcast as the next generation,
  installs it and closes the old one, ending its viewers. Viewers never move
  between generations; new viewers join the current one, a replacement with no
  viewers stays current until the next replacement or teardown, and a pipeline
  that lost all media is refused with its served generation closed. SRT PMT
  topology changes replace the ingest/ring track snapshot within the same
  session, clearing absent tracks and their current decoder configuration
  while preserving retained track configuration. PMT sections are structurally
  bounded and MPEG-2 CRC-validated before changing stream identities, including
  same-version changes. A first valid empty table is authoritative, unlike an
  unprobed nonempty table or unknown-metadata recirculation. Every PID/kind/index
  boundary invalidates affected completed packets, held media and standby GOP
  state, even if multiple PMTs coalesce into the original final layout in one
  receive. Unchanged identities retain their decoder configuration and partial
  PES. Reappearing tracks are advertised after decoder configuration is probed.
  Owner/control acknowledgements carry the ingest attempt and update revision;
  stale responses cannot redirect a replacement publisher or release a newer
  topology hold. Each accepted response carries the current shared ring even
  without a resize or while deselected; held-media release and standby promotion
  follow sealed ring handoffs. An outstanding hold keeps its first probe's
  absolute timeout across later changes; filtered empty batches free their
  packet-vector allocations before payload credits are returned. No per-packet
  control events or selected-input presence mask are needed.
- **Media.** The same conversion as MoQ egress: video plus the first AAC
  track.
- **Browser.** `MoqPreview` (`web/ts/control-room/moq-preview.tsx`) needs
  `WebTransport` and `VideoDecoder`. It loads `@moq/watch` on demand, connects
  with normal certificate checks, and pins `certificateSha256` only if that
  fails. It reports failure when no frame decodes within 15 s.
- **Loom.** `tests/moq_origin_loom.rs` models the viewer cap, atomic
  attach-vs-retirement, two retiring generations sharing the one-slot retire
  wake and the ring-to-pump wake. `tests/keyed_lock_loom.rs` models the
  per-pipeline attach and selection lock.

### MoQ TLS and certificates

| Side | Trust |
|---|---|
| Listener | TLS 1.3 with `RESTREAM_MOQ_TLS_CERT` and `RESTREAM_MOQ_TLS_KEY`; no client certificates; at most 64 incoming unidirectional streams per connection, and at most 4 MiB a peer has sent that Restream has not read yet across all of a connection's streams (QUIC connection flow-control window) |
| Browser viewer | normal WebPKI validation; on failure, `serverCertificateHashes` with the SHA-256 of the leaf certificate DER (`certificateSha256`, `null` if unreadable). Browsers accept a pinned certificate only when it is valid for at most 14 days |
| `moqt://` egress | TLS 1.3 with bundled web roots plus `ca=` PEM files confined to operator-set `RESTREAM_MOQ_CA_DIR`; `insecure=1` skips chain and name checks but still verifies handshake signatures |

Restream does not generate a certificate. TLS configuration builders live in
`crates/restream-moq/src/tls.rs`; `crates/restream-engine/src/moq/mod.rs` re-exports them for
the root transport and session owners. All certificate loaders share the
bounds in `restream_core::pem_limits`: at most 16 certificates per chain and
512 per CA trust bundle, 64 KiB DER per certificate, and 2 MiB per PEM file or input.
Every certificate in a `ca=` bundle must be usable: a malformed certificate or
one that cannot be a trust anchor rejects the bundle instead of being silently
skipped alongside valid roots. The browser certificate pin is read through the
same bounded file reader at startup; an unreadable, oversized or unusable
certificate leaves the pin unset and logs a warning.

### MoQ egress

A `moqt://` output publishes the pipeline to a moq-lite or IETF relay over
native QUIC. The pinned IETF interop peer is moq-relay 0.17.7 on `moqt-19`;
MediaMTX's incompatible dialect is not planned
([Q-097](backlog.md#q-097-mediamtx-moq-dialect-interoperability)).

```mermaid
flowchart LR
    Ring[("output RingBuffer")] --> Backend["MoqShardBackend<br/>(egress-shard-N)"]
    Backend --> Engine["MoqEngine"]
    Engine --> Convert["MediaConverter<br/>Raw or FLV to LOC payload buffers"]
    Convert --> Publish["RingPublisher<br/>dual catalogs on config change"]
    Publish --> Broadcast["HangBroadcast<br/>moq-mux GOP groups, budgeted cache"]
    Broadcast --> Link["spawn_link<br/>Client::connect"]
    Link --> Relay["moq-lite or IETF relay"]
```

The diagram shows one MoQ output from its ring to the relay.

- **URL.** `moqt://HOST[:PORT][/PATH][?broadcast=NAME&ca=FILE&insecure=1&version=moqt-19]`,
  default port 443, no userinfo (`crates/restream-moq/src/url.rs`). `broadcast`,
  `ca`, `insecure` and `version` are Restream-only keys; other query pairs
  remain in the relay session path. `broadcast` defaults to the pipeline id.
  Without `version`, offer all supported MoQ ALPNs; a known ALPN pins one,
  while an unknown value is rejected.
- **Thread.** Each output is a leaf on a MoQ fabric shard (`egress-shard-N`); its
  Compio runtime owns the connection and the session
  (`crates/restream-engine/src/engine_moq_egress_fabric.rs`). Startup metadata is prepared on
  Tokio; CA canonicalization, confinement checks and reads use its blocking
  pool. Custom CA reads require `RESTREAM_MOQ_CA_DIR`; absolute paths, `..`
  components and symlink escapes are refused (see [configuration](configuration.md#moq)).
- **Media.** Video (H.264 or H.265) and the first AAC track. The startup
  snapshot gives the catalog its `avcC` or `hvcC` record and AAC config. Raw
  video drops in-band parameter sets and gets 4-byte NAL lengths; FLV video is
  copied once into converter headroom. Raw ADTS audio is split per AAC frame.
  A configuration change publishes both catalogs before the next frame.
  Video waits for its first configuration and keyframe.
- **Framing.** Finalize the LOC header in place, including an explicit
  1,000,000 Timescale for application media time (LOC-04 §2.3.1.1–2);
  omitting it would mean Unix wall time. One `Bytes` allocation is shared
  across subscribers. Empty markers follow the same media-time contract.
- **Groups and retention.** `moq-mux::container::Producer` manages GOP video
  groups and roughly 1 s audio groups, with buffer duration zero. A rewind
  behind the closed-group live edge emits a discontinuity on both tracks
  and advances one shared offset; B-frame reordering within a GOP is kept.
  A ring overrun resyncs the leaf at the latest retained keyframe, or at
  the live edge with the feed skipping video interframes until the next
  keyframe, so an open group never gets frames whose references were lost.
  `max_age(0)` makes slow subscribers skip
  old groups; it does not free them. Every broadcast's byte budget follows
  twice its tracks' last complete groups (about two GOPs); moq-net always
  retains each live track's newest group.
- **Failure.** A refused or failed connection or a relay close ends the output
  and the retry policy restarts it. A removed output finishes the broadcast,
  closes the session for a bounded time, then closes QUIC with code 0.

### MoQ protocol verification

Two independent gates read the same delivery path. `moq-dev-interop` runs the
pinned `moq` CLI read-back and the Chromium/Firefox `@moq/watch` E2E against a
live relay and the origin. `moq_subscriber` is the headless protocol peer: it
dials a relay or origin over native QUIC with the production
`transport::connect` and `moq_net::Client`, resolves the broadcast, reads the
hang catalog and both media tracks through `moq-mux`'s LOC consumer, and
prints startup delay (catalog-ready to first media), video frames/keyframes,
audio frames/bytes and A/V arrival skew. Skew is the wall-clock gap between
the two tracks delivering the same media instant (frames matched within
25 ms), taken after a 2 s join warmup. It exits 2 for a rejected invocation
and 3 only for a runtime, connection or protocol failure; low counts stay in
the report for the caller to judge.

The `moq-impairment` harness mode drives that subscriber through the relay
path under a loopback `netem` qdisc (2 % loss and 200 ms delay each way,
about 400 ms RTT, relay QUIC port only) and asserts frames, keyframes, audio
and an empirical 500 ms p95 arrival-skew bound (the maximum is reported, not
gated). It is manual evidence, not a CI job; the browser E2E remains the
product proof. See [testing](testing.md#moq-impairment-moq-impairment).

## Recirculation and sink outputs

### Recirculation

A `pipeline://<target-pipeline-id>/<target-input-id>` output feeds this
pipeline's media into an input of another pipeline. The target input is a
standby: it forwards nothing until an operator promotes it.

```mermaid
flowchart LR
    RingA[("pipeline A RingBuffer")] --> Leaf["PipelineShardBackend<br/>PipelineFabricLeaf (egress-shard-N)"]
    Leaf --> Engine["PipelineEngine"]
    Engine --> Pub["RecirculationInputPublisher"]
    Pub -->|"standby"| Gop["StandbyGopCache"]
    Pub -->|"active"| Gate["InputPacketGate<br/>pipeline B input"]
    Gop -->|"replay on promotion"| Gate
    Gate --> RingB[("pipeline B source RingBuffer")]
```

The diagram shows recirculation holding media until the target input is
promoted.

- **Validation** (`src/application/recirculation.rs`). The target input must
  exist, belong to the target pipeline, be enabled and be unselected. A
  target on the same pipeline, or a chain that leads back to the source
  pipeline, is refused as a cycle. The output must use source video and
  passthrough audio.
- **Claim.** The leaf claims the target input as protocol `pipeline` with
  stream key `pipeline:<output_id>`. If another publisher holds the input,
  the output fails with `recirculation_input_claim`.
- **Standby.** While the target gate is not active, `RecirculationInputPublisher`
  (`crates/restream-engine/src/recirculation.rs`) keeps the newest GOP in a `StandbyGopCache`
  and publishes nothing.
- **Promotion.** The target's promotion replays the cached GOP once, maps
  timestamps after the previous input, and copies video configuration
  (`VideoConfigFollower`). From then on packets forward directly.
- **Failure.** Fabric errors are recorded as `pipeline_fabric_ensure`,
  `pipeline_fabric_dispatch` or `pipeline_fabric_leaf`. A feed overrun
  resyncs in place at the latest retained keyframe, or at the live edge
  with no video interframe forwarded before the next keyframe.

### Sink

A `sink://` output (for example `sink://local/test`) reads its prepared output
ring, including any stages its encoding needs, and discards the media.
`SinkEngine` (`crates/restream-engine/src/egress/backends/sink.rs`) counts payload bytes and
units. It has no socket. Use it to load stages and the fabric without a
destination. Errors are `sink_fabric_ensure`, `sink_fabric_dispatch` and
`sink_fabric_leaf`.

## Thread and memory ownership, ingest to egress

The Compio ingress and fabric egress owners keep RTMP, SRT and MoQ socket
and protocol state thread-affine; their Tokio control tasks carry lifecycle
and probe work rather than per-packet media. Diagnostic direct RTMP play
still runs on CONTROL. HTTP ingest and segment assembly use the contexts
below. MEDIA (`restream-media`) is a separate multi-thread Tokio runtime, implemented
in `crates/restream-engine/src/executor.rs`, not a name for all blocking media threads.
FFmpeg pipes and recording file writes have dedicated blocking I/O threads.
Package boundaries do not change these execution owners. See
[Architecture](architecture.md#runtime-ownership) for the runtime policy and
[Runtime crossings](runtime-crossings.md) for each crossing.

| Path | Thread | Memory owner |
|---|---|---|
| RTMP ingest | `restream-rtmp-compio-owner-<n>` | Compio socket, `ServerSession`, `RtmpPublisherMedia`, owner share of the parser budget |
| SRT ingest | `srt-in-<port>[-<n>]` | srt-rs `Owner` (socket, peers, timers), `SrtPublisherMedia` |
| HLS push ingest | axum handler on Tokio; session on `restream-media` | bounded bodies, per-key and shared budgets, session outbox |
| HLS pull ingest | `HlsPullTask` on Tokio (async HTTP); session on `restream-media` | same as push |
| MoQ ingest | `moq-ingest` | Compio QUIC endpoint, transport sessions, handshake, frame conversion, ring push |
| MoQ origin | `moq-origin` | Compio runtime for served generations, source-ring pumps, track-set watchers; shared-`Bytes` broadcast fanout |
| FFmpeg stage | `restream-ffin`, `restream-ffout`, FFmpeg child | pipe buffers, stage output ring |
| Audio router, SRT TS muxer, HLS segmenters | `restream-media` | output ring, `TsChunkRing`, `HlsStore`, `Fmp4HlsStore` |
| Recording | feed and TS muxing on `restream-media`; file writer on a dedicated OS thread | recording ring reader, TS batches and `MemoryQueue` (`crates/restream-engine/src/recording/mod.rs`) |
| Egress (RTMP, SRT, HLS PUT, MoQ, pipeline, sink) | `egress-shard-<n>` | leaf state; SRT owner per address family |
| HLS PUT over `https` without kTLS | Reqwest uploader on Tokio | upload policy state |
| Picture and sound checks (opt in per pipeline) | an external FFmpeg per checked pipeline; `restream-ffin` feeds it, `stream-qa-pic` and `stream-qa-snd` read it | its own source-ring reader and TS feeder; decoding happens in the child (`crates/restream-engine/src/stream_qa/`) |
| Stream inspector (every pipeline) | `stream-inspector`, one thread for all pipelines, once a second | per-pipeline cursor and a minute of per-track counts; reads packet headers and publish times by sequence, registers no reader, so it never holds the ring back (`crates/restream-engine/src/stream_inspector.rs`) |

Rings are shared: one source ring per pipeline and one output ring per stage,
independent of the output count.

| Buffer | Default | Source |
|---|---|---|
| Standby GOP cache | 16 MiB or 2,048 packets per input | `crates/restream-sync/src/standby_gop.rs` |
| Recording `MemoryQueue` | 512 KiB (`RESTREAM_RECORDING_QUEUE_CAPACITY`, clamp 64 KiB–16 MiB); soft limit, a write can overshoot by one batch | `crates/restream-sync/src/byte_queue.rs` |
| HLS MPEG-TS window | `RESTREAM_HLS_MAX_SEGMENTS` (20); target duration starts at 6 s and never decreases | `crates/restream-engine/src/hls/store.rs` |
| HLS fMP4 window | 20 advertised, 26 kept | `crates/restream-engine/src/hls/fmp4/store.rs` |

## Output start and timestamps

### Output start waits for the probe

A direct egress plans its tracks once, at start. So the reconciler does not
start an output while the pipeline's active ingest has no probe
(`MediaEngine::ingest_tracks_ready`, `OutputStartAction::SkipProbePending`).

- The gate opens when video or audio metadata exists, or 10 s after the first
  media byte (not after registration).
- A completed probe emits `ingest.probed`, which wakes the reconciler. A
  skipped output is also rechecked every reconciler interval.
- Probe recorders write audio tracks and sequence headers before the metadata
  that opens the gate. SRT and MoQ resize the source ring first.
- Known window: the first metadata of either type opens the gate. An output
  that starts before the other type's metadata plans without it. The gate
  does not wait for both, because a source may publish only one.

### Timestamp semantics

RTMP video timestamps are decode timestamps:

```text
DTS = RTMP timestamp
PTS = DTS + signed 24-bit composition offset
```

Audio has `PTS = DTS`. RTMP egress and play send DTS for video and PTS for
audio (`crates/restream-rtmp/src/timestamps.rs`). MPEG-TS and fMP4 ingest keep their
own PTS and DTS. Every ingest passes through `InputTimestampMapper` before
the source ring.
