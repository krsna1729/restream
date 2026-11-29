//! Tests for the generalized sink's counters and media clock.

use super::*;

/// The clock the window checks read: the first packet is a baseline (its
/// absolute timestamp is not progress), forward steps accumulate, and a
/// backwards step adds nothing instead of freezing the total.
#[test]
fn media_progress_counts_forward_steps_only() {
    let metrics = GeneralizedSinkMetrics::default();
    assert_eq!(metrics.summary()["mediaProgressMs"], 0);

    metrics.note_video_time(90_000); // an absolute offset, not progress
    assert_eq!(metrics.summary()["mediaProgressMs"], 0);
    assert_eq!(metrics.summary()["mediaTimestampMs"], 90_000);

    metrics.note_video_time(90_040);
    metrics.note_video_time(90_080);
    assert_eq!(metrics.summary()["mediaProgressMs"], 80);

    // A re-anchor: the timeline jumps back, then advances again.
    metrics.note_video_time(1_000);
    assert_eq!(metrics.summary()["mediaProgressMs"], 80);
    metrics.note_video_time(1_040);
    assert_eq!(metrics.summary()["mediaProgressMs"], 120);
}

/// A sequence header is configuration in both tag forms: the legacy
/// second-byte type, and enhanced RTMP's low nibble, where `0x90` is an
/// enhanced keyframe *sequence start* and not media.
#[test]
fn sequence_headers_are_recognized_in_both_tag_forms() {
    assert!(video_is_sequence_header(&[0x17, 0x00, 0x00]));
    assert!(video_is_sequence_header(&[0x90, b'h', b'v', b'c', b'1']));
    assert!(!video_is_sequence_header(&[0x17, 0x01, 0x00]));
    assert!(!video_is_sequence_header(&[0x91, b'h', b'v', b'c', b'1']));
    assert!(!video_is_sequence_header(&[0x27, 0x01, 0x00]));

    assert!(video_is_keyframe(0x17));
    assert!(video_is_keyframe(0x91));
    assert!(!video_is_keyframe(0x27));
    assert!(!video_is_keyframe(0xa1));
}

#[test]
fn generalized_sink_rejects_equal_video_dts() {
    let metrics = GeneralizedSinkMetrics::default();
    metrics.observe_video(&[0x17, 1], 10);
    metrics.observe_video(&[0x27, 1], 10);
    assert!(
        !metrics.dts_monotone(),
        "FFmpeg rejects equal DTS as non-monotonic; harness must too"
    );
}

#[test]
fn generalized_sink_ignores_video_sequence_headers_for_dts() {
    let metrics = GeneralizedSinkMetrics::default();
    metrics.observe_video(&[0x17, 1], 10);
    metrics.observe_video(&[0x17, 0], 10);
    metrics.observe_video(&[0x27, 1], 11);
    let summary = metrics.summary();
    assert_eq!(summary["dtsMonotone"], true);
    assert_eq!(summary["videoCount"], 2);
    assert_eq!(summary["keyframeCount"], 1);
}

#[test]
fn connection_counters_only_sample_live_connections() {
    let metrics = GeneralizedSinkMetrics::counting_only();
    let first = metrics.register_connection();
    let second = metrics.register_connection();
    first.note_read(11);
    second.note_read(29);
    assert_eq!(metrics.per_connection_bytes(), [11, 29]);
    drop(first);
    assert_eq!(metrics.per_connection_bytes(), [29]);
    assert_eq!(metrics.summary()["connections"], 2);
}

#[test]
fn counting_only_keeps_traffic_and_video_progress_without_packet_history() {
    let metrics = GeneralizedSinkMetrics::counting_only();
    metrics.observe_video(&[0x17, 1], 50);
    metrics.observe_audio(&[0xaf, 1, 0xff, 0xf0], 60);
    metrics.observe_video(&[0x27, 1], 90);
    let summary = metrics.summary();
    assert_eq!(summary["messages"], 3);
    assert_eq!(summary["bytes"], 8);
    assert_eq!(summary["mediaProgressMs"], 40);
    assert_eq!(summary["videoCount"], 0);
    assert_eq!(summary["audioRawPackets"], 0);
}
