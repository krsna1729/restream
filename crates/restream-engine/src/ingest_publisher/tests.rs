//! The shared publish path on the input it must ride out. File ingest reads
//! FFmpeg's stdout and propagates whatever `publish` returns, so a corrupt
//! stretch of that pipe must never fail the publisher: before the fMP4 work
//! `publish` returned `()`, and the TS demux still has no rejection to give.

mod rendition;

use std::sync::Arc;

use super::*;
use crate::engine::MediaEngine;
use restream_sync::RingBuffer;

/// The publication harness file ingest uses: an engine, a registered input
/// attempt, its ring and the target over them, and the attempt's lease.
pub(super) async fn harness(
    name: &str,
) -> (
    Arc<MediaEngine>,
    PublishTarget,
    Arc<RingBuffer>,
    crate::ingest_lease::IngestLease,
) {
    let engine = Arc::new(MediaEngine::new());
    let ring = engine.get_or_create_pipeline(name).await;
    let lease = engine
        .try_register_ingest(name, name, "file")
        .await
        .expect("the ingest attempt registers");
    let target = PublishTarget::open(
        engine.ingests.clone(),
        name.to_string(),
        lease.registration,
        ring.clone(),
    )
    .await
    .expect("the publish target opens");
    (engine, target, ring, lease.lease)
}

/// Deterministic bytes, so a failure is replayable.
fn pseudo_random(count: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    (0..count)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u8
        })
        .collect()
}

/// What the publisher put on the ring since `start`: video is Annex B, and
/// no track's packets may go backwards in time (the tracks interleave).
fn published_since(ring: &RingBuffer, start: usize) -> Vec<Arc<MediaPacket>> {
    let packets: Vec<Arc<MediaPacket>> = (start..ring.get_write_idx())
        .filter_map(|index| ring.read_at(index))
        .collect();
    for packet in &packets {
        if packet.media_type == MediaType::Video {
            assert!(
                packet.payload.starts_with(&[0, 0, 0, 1]),
                "a published video packet is not Annex B: {:02x?}",
                &packet.payload[..packet.payload.len().min(8)]
            );
        }
        assert!(!packet.payload.is_empty(), "an empty packet was published");
    }
    for media_type in [MediaType::Video, MediaType::Audio] {
        let track: Vec<i64> = packets
            .iter()
            .filter(|packet| packet.media_type == media_type)
            .map(|packet| packet.dts)
            .collect();
        assert!(
            track.windows(2).all(|pair| pair[0] <= pair[1]),
            "published {media_type:?} packets go backwards in time"
        );
    }
    packets
}

fn fixture() -> Vec<u8> {
    let path = crate::test_fixtures::canonical_h264_ts_fixture().expect("the TS fixture");
    std::fs::read(path).expect("the fixture reads")
}

/// Garbage of every shape file ingest can read off a broken pipe: the
/// publish path answers `Ok` for all of it, and nothing bogus is published.
#[tokio::test]
async fn garbage_never_fails_the_ts_publish_path() {
    let (_engine, mut target, ring, _lease) = harness("publish-garbage").await;
    let fixture = fixture();

    let mut truncated = fixture[..188 * 40].to_vec();
    truncated.truncate(truncated.len() - 100);
    let mut broken_header = vec![0x47u8; 188];
    broken_header[3] = 0xF0;

    // `true`: nothing in the case can be decoded, so nothing may be
    // published at all. `false`: real TS cut short, which may publish what
    // it can decode, but only well-formed packets.
    let cases: [(&str, Vec<u8>, bool); 6] = [
        ("random bytes", pseudo_random(4096, 1), true),
        (
            "random bytes with sync bytes",
            {
                let mut bytes = pseudo_random(4096, 2);
                for packet in bytes.chunks_mut(188) {
                    packet[0] = 0x47;
                }
                bytes
            },
            true,
        ),
        ("a truncated TS stretch", truncated, false),
        ("a bare sync byte", vec![0x47], true),
        ("an empty chunk", Vec::new(), true),
        ("a sync byte with a broken header", broken_header, true),
    ];
    for (name, bytes, undecodable) in cases {
        let case_start = ring.get_write_idx();
        for chunk in bytes.chunks(PUBLISH_CHUNK_BYTES) {
            let start = ring.get_write_idx();
            let mut publisher =
                SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
            publisher
                .publish(&mut target, chunk)
                .await
                .unwrap_or_else(|error| panic!("{name}: publish refused the chunk: {error}"));
            publisher.flush(&mut target);
            published_since(&ring, start);
        }
        // Several chunks at once, and an object end, as file ingest ends a
        // read loop.
        let mut publisher =
            SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
        for chunk in bytes.chunks(1024) {
            publisher
                .publish(&mut target, chunk)
                .await
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        publisher
            .end_object(&mut target)
            .unwrap_or_else(|error| panic!("{name}: end_object refused: {error}"));
        publisher.flush(&mut target);
        if undecodable {
            let published = published_since(&ring, case_start);
            assert!(
                published.is_empty(),
                "{name} published {} packets",
                published.len()
            );
        }
    }
}

/// The guarantee a reviewer asked for: a corrupt stretch of the pipe does
/// not stop the rest of the stream from publishing.
#[tokio::test]
async fn a_corrupt_stretch_still_publishes_the_rest() {
    let (_engine, mut target, ring, _lease) = harness("publish-corrupt-stretch").await;
    let fixture = fixture();
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    let start = ring.get_write_idx();

    for chunk in pseudo_random(PUBLISH_CHUNK_BYTES, 3).chunks(4096) {
        publisher
            .publish(&mut target, chunk)
            .await
            .expect("garbage does not fail the publisher");
    }
    for chunk in fixture.chunks(PUBLISH_CHUNK_BYTES) {
        publisher
            .publish(&mut target, chunk)
            .await
            .expect("the fixture does not fail the publisher");
    }
    publisher.flush(&mut target);

    let packets = published_since(&ring, start);
    let video = packets
        .iter()
        .filter(|packet| packet.media_type == MediaType::Video)
        .count();
    assert!(
        video > 200,
        "only {video} video packets published after the corrupt stretch"
    );
    assert!(
        packets.iter().any(|packet| packet.is_keyframe),
        "no keyframe published after the corrupt stretch"
    );
}

/// The publisher records the in-band parameter sets of the TS it publishes:
/// a keyframe carries the configuration generation its sets started.
#[tokio::test]
async fn published_keyframes_carry_the_in_band_configuration() {
    let (_engine, mut target, ring, _lease) = harness("publish-records-config").await;
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    let start = ring.get_write_idx();
    for chunk in fixture().chunks(PUBLISH_CHUNK_BYTES) {
        publisher
            .publish(&mut target, chunk)
            .await
            .expect("fixture publishes");
    }
    publisher.flush(&mut target);

    let last_keyframe = (start..ring.get_write_idx())
        .rev()
        .find(|&sequence| {
            ring.read_at(sequence)
                .is_some_and(|packet| packet.media_type == MediaType::Video && packet.is_keyframe)
        })
        .expect("the fixture has a keyframe");
    let config = ring
        .track_config_at(last_keyframe, MediaType::Video, 0)
        .expect("retained")
        .expect("the keyframe's parameter sets were recorded");
    assert!(!config.bytes.is_empty());
}

fn raw_packet(media_type: MediaType, dts: i64, is_keyframe: bool) -> MediaPacket {
    MediaPacket {
        media_type,
        track_index: 0,
        pts: dts,
        dts,
        is_keyframe,
        format: restream_core::PayloadFormat::Raw,
        payload: bytes::Bytes::from_static(&[1, 2, 3]),
    }
}

fn raw_packet_with_payload(
    media_type: MediaType,
    dts: i64,
    is_keyframe: bool,
    payload: &'static [u8],
) -> MediaPacket {
    MediaPacket {
        payload: bytes::Bytes::from_static(payload),
        ..raw_packet(media_type, dts, is_keyframe)
    }
}

fn ring_dts(ring: &RingBuffer, start: usize) -> Vec<i64> {
    (start..ring.get_write_idx())
        .filter_map(|index| ring.read_at(index))
        .map(|packet| packet.dts)
        .collect()
}

/// A standby ingest publisher caches its newest complete GOP without
/// forwarding; promotion replays it once before the triggering media, and the
/// next active packets forward directly without duplicating the cache.
#[tokio::test]
async fn standby_publisher_replays_its_cached_gop_once_on_promotion() {
    let (_engine, mut target, ring, _lease) = harness("publish-standby-replay").await;
    let registration = target.registration().clone();
    registration.gate.demote();
    registration
        .last_forwarded_dts
        .store(1_000, std::sync::atomic::Ordering::Release);
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    let start = ring.get_write_idx();

    publisher.packets.extend([
        raw_packet(MediaType::Video, 100, true),
        raw_packet(MediaType::Audio, 105, false),
        raw_packet(MediaType::Video, 110, false),
    ]);
    publisher.forward_batch(&mut target);
    assert_eq!(ring.get_write_idx(), start, "standby forwards nothing");
    assert!(publisher.standby_gop.is_replay_ready());
    assert_eq!(publisher.standby_gop.packet_count(), 3);

    registration.gate.arm_for_promotion();
    publisher
        .packets
        .push(raw_packet(MediaType::Audio, 115, false));
    publisher.forward_batch(&mut target);
    assert_eq!(ring_dts(&ring, start), [1_001, 1_006, 1_011, 1_016]);
    assert_eq!(publisher.standby_gop.packet_count(), 0);
    assert_eq!(
        registration.gate.state(),
        crate::input_gate::InputForwardState::Active
    );

    publisher
        .packets
        .push(raw_packet(MediaType::Video, 120, false));
    publisher.forward_batch(&mut target);
    assert_eq!(ring_dts(&ring, start), [1_001, 1_006, 1_011, 1_016, 1_021]);
    assert_eq!(publisher.standby_gop.packet_count(), 0);
}

/// While a source stays standby, a newer keyframe replaces the cached GOP;
/// an armed gate without a replayable GOP still refuses non-keyframes and
/// activates on the next video keyframe.
#[tokio::test]
async fn standby_cache_keeps_the_newest_gop_and_refuses_without_a_keyframe() {
    let (_engine, mut target, ring, _lease) = harness("publish-standby-newest").await;
    let registration = target.registration().clone();
    registration.gate.demote();
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    let start = ring.get_write_idx();

    publisher.packets.extend([
        raw_packet(MediaType::Video, 10, true),
        raw_packet(MediaType::Video, 20, false),
    ]);
    publisher.forward_batch(&mut target);
    publisher.packets.extend([
        raw_packet(MediaType::Video, 30, true),
        raw_packet(MediaType::Audio, 35, false),
    ]);
    publisher.forward_batch(&mut target);
    assert_eq!(ring.get_write_idx(), start);
    assert_eq!(
        publisher
            .standby_gop
            .packets()
            .iter()
            .map(|packet| packet.dts)
            .collect::<Vec<_>>(),
        [30, 35]
    );

    let mut fresh = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    fresh.packets.extend([
        raw_packet(MediaType::Audio, 100, false),
        raw_packet(MediaType::Video, 110, false),
    ]);
    fresh.forward_batch(&mut target);
    registration.gate.arm_for_promotion();
    fresh
        .packets
        .extend([raw_packet(MediaType::Video, 120, false)]);
    fresh.forward_batch(&mut target);
    assert_eq!(
        ring.get_write_idx(),
        start,
        "non-keyframes wait for a keyframe"
    );
    assert_eq!(fresh.packets.len(), 0);
    assert!(!fresh.standby_gop.is_replay_ready());
    assert_eq!(
        registration.gate.state(),
        crate::input_gate::InputForwardState::AwaitingKeyframe
    );

    fresh.packets.extend([
        raw_packet(MediaType::Video, 130, true),
        raw_packet(MediaType::Video, 140, false),
    ]);
    fresh.forward_batch(&mut target);
    assert_eq!(ring_dts(&ring, start), [130, 140]);
    assert_eq!(
        registration.gate.state(),
        crate::input_gate::InputForwardState::Active
    );
}

/// The cache keeps its own bounded queue: crossing either the packet or byte
/// budget drops the whole GOP, and promotion replays only the bounded newest
/// GOP. Pending packets belong to the publisher and are drained when cached.
#[tokio::test]
async fn standby_cache_is_bounded_and_drops_cleared_gops() {
    let (_engine, mut target, ring, _lease) = harness("publish-standby-bounds").await;
    let registration = target.registration().clone();
    registration.gate.demote();
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    publisher.standby_gop = restream_sync::standby_gop::StandbyGopCache::new(12, 3);
    let start = ring.get_write_idx();

    publisher.packets.extend([
        raw_packet(MediaType::Video, 10, true),
        raw_packet(MediaType::Audio, 15, false),
        raw_packet(MediaType::Audio, 20, false),
    ]);
    publisher.forward_batch(&mut target);
    assert_eq!(publisher.standby_gop.packet_count(), 3);
    publisher
        .packets
        .extend([raw_packet(MediaType::Video, 30, false)]);
    publisher.forward_batch(&mut target);
    assert_eq!(
        publisher.standby_gop.packet_count(),
        0,
        "exceeding the packet budget clears the GOP"
    );
    assert!(!publisher.standby_gop.is_replay_ready());
    assert!(publisher.packets.is_empty());

    publisher.packets.extend([
        raw_packet_with_payload(MediaType::Video, 40, true, &[1, 2, 3]),
        raw_packet_with_payload(MediaType::Audio, 45, false, &[4, 5, 6, 7]),
    ]);
    publisher.forward_batch(&mut target);
    assert_eq!(publisher.standby_gop.packet_count(), 2);
    assert_eq!(publisher.standby_gop.payload_bytes(), 7);
    publisher.packets.push(raw_packet_with_payload(
        MediaType::Audio,
        50,
        false,
        &[8, 9],
    ));
    publisher.forward_batch(&mut target);
    assert_eq!(
        publisher.standby_gop.packet_count(),
        3,
        "within both budgets the trigger media joins the GOP"
    );
    assert_eq!(publisher.standby_gop.payload_bytes(), 9);

    registration.gate.arm_for_promotion();
    publisher.packets.push(raw_packet_with_payload(
        MediaType::Video,
        60,
        false,
        &[1, 2, 3, 4],
    ));
    publisher.forward_batch(&mut target);
    assert_eq!(
        publisher.standby_gop.packet_count(),
        0,
        "a byte overflow clears the GOP instead of replaying"
    );
    assert_eq!(ring.get_write_idx(), start);

    publisher
        .packets
        .push(raw_packet(MediaType::Video, 70, true));
    publisher.forward_batch(&mut target);
    assert_eq!(ring.get_write_idx(), start + 1);
    assert!(ring.read_at(start).is_some_and(|packet| packet.is_keyframe));
}

/// A failed object or discontinuity discards unpublished standby media, so
/// stale or partial GOPs cannot replay when the input is promoted later.
#[tokio::test]
async fn failed_object_and_reanchor_clear_the_standby_gop() {
    let (_engine, mut target, ring, _lease) = harness("publish-standby-clear").await;
    let registration = target.registration().clone();
    registration.gate.demote();
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());

    publisher.packets.extend([
        raw_packet(MediaType::Video, 100, true),
        raw_packet(MediaType::Video, 110, false),
    ]);
    publisher.forward_batch(&mut target);
    assert!(publisher.standby_gop.is_replay_ready());
    publisher
        .packets
        .push(raw_packet(MediaType::Audio, 120, false));
    publisher.discard_failed_object();
    assert!(publisher.packets.is_empty());
    assert!(!publisher.standby_gop.is_replay_ready());
    assert_eq!(publisher.standby_gop.packet_count(), 0);

    publisher.packets.extend([
        raw_packet(MediaType::Video, 200, true),
        raw_packet(MediaType::Video, 210, false),
    ]);
    publisher.forward_batch(&mut target);
    assert!(publisher.standby_gop.is_replay_ready());
    publisher.reanchor(&mut target, DiscontinuityKind::Clock);
    assert!(!publisher.standby_gop.is_replay_ready());
    assert_eq!(ring.get_write_idx(), 0);
}

/// Removing a standby ingest target drops its cache with the owner: the cache
/// is not shared across attempts, so a replacement publisher starts clean.
#[tokio::test]
async fn removing_a_standby_target_drops_its_standby_gop() {
    let name = "publish-standby-removed";
    let (engine, mut target, ring, lease) = harness(name).await;
    target.registration().gate.demote();
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    publisher
        .packets
        .push(raw_packet(MediaType::Video, 100, true));
    publisher.forward_batch(&mut target);
    assert!(publisher.standby_gop.is_replay_ready());

    drop(publisher);
    drop(target);
    engine.unregister_ingest(name).await;
    lease.finish(crate::ingest_lease::IngestEnd::Released).await;
    assert_eq!(ring.get_write_idx(), 0);

    let registered = engine
        .try_register_ingest(name, name, "file")
        .await
        .expect("a replacement attempt registers");
    let replacement_ring = engine.get_or_create_pipeline(name).await;
    let mut replacement_target = PublishTarget::open(
        engine.ingests.clone(),
        name.to_string(),
        registered.registration.clone(),
        replacement_ring.clone(),
    )
    .await
    .expect("the replacement target opens");
    let mut replacement = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    replacement
        .packets
        .push(raw_packet(MediaType::Video, 200, true));
    replacement.forward_batch(&mut replacement_target);
    assert_eq!(replacement_ring.get_write_idx(), 1);
    assert_eq!(
        replacement_ring
            .read_at(0)
            .expect("only the replacement's packet")
            .dts,
        200
    );
    registered
        .lease
        .finish(crate::ingest_lease::IngestEnd::Released)
        .await;
}

/// A source promoted mid-stream re-anchors once, on the activation batch's
/// first packet: the rest of that batch keeps its spacing from it rather
/// than collapsing onto the same DTS, which an fMP4 preview cannot mux.
#[tokio::test]
async fn activation_batch_keeps_its_packet_spacing() {
    let (_engine, mut target, ring, _lease) = harness("publish-activation-spacing").await;
    let registration = target.registration().clone();
    registration
        .last_forwarded_dts
        .store(5_000, std::sync::atomic::Ordering::Release);
    registration.gate.arm_for_promotion();
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());
    publisher.packets.extend([
        raw_packet(MediaType::Audio, 90, false),
        raw_packet(MediaType::Video, 100, true),
        raw_packet(MediaType::Audio, 110, false),
        raw_packet(MediaType::Video, 133, false),
        raw_packet(MediaType::Video, 166, false),
    ]);
    let start = ring.get_write_idx();

    publisher.forward_batch(&mut target);

    let dts: Vec<i64> = (start..ring.get_write_idx())
        .filter_map(|index| ring.read_at(index))
        .map(|packet| packet.dts)
        .collect();
    assert_eq!(dts, [5_001, 5_011, 5_034, 5_067]);
    assert_eq!(
        registration.gate.state(),
        crate::input_gate::InputForwardState::Active
    );
}

/// Another selected producer's probe resized the shared ring while this
/// source was standby: the batch that promotes it, and what follows, go to
/// the ring that replaced the one its target opened with, not the sealed
/// ring no reader follows anymore.
#[tokio::test]
async fn activation_publishes_into_the_ring_resized_while_standby() {
    let name = "publish-activation-resized";
    let (engine, mut target, ring, _lease) = harness(name).await;
    let gate = target.registration().gate.clone();
    gate.demote();
    let resized = engine
        .adapt_pipeline_ring(name, 30.0, 16)
        .await
        .expect("sixteen audio tracks resize the ring");
    gate.arm_for_promotion();
    let mut publisher = SegmentPublisher::new(Container::Ts.demux(), IngestTimestamps::default());

    publisher.packets.extend([
        raw_packet(MediaType::Video, 100, true),
        raw_packet(MediaType::Audio, 110, false),
    ]);
    publisher.forward_batch(&mut target);
    publisher
        .packets
        .push(raw_packet(MediaType::Video, 133, false));
    publisher.forward_batch(&mut target);

    assert_eq!(ring.get_write_idx(), 0, "nothing reached the sealed ring");
    assert_eq!(resized.get_write_idx(), 3);
}
