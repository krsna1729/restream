use super::*;
use crate::hls::HlsConfig;
use bytes::Bytes;
use restream_core::metadata::{AudioMeta, VideoMeta};
use restream_core::{MediaPacket, MediaType, PayloadFormat};

fn test_video_meta() -> VideoMeta {
    VideoMeta {
        codec: "h264".to_string(),
        width: 1920,
        height: 1080,
        fps: 30.0,
        bw: None,
        pid: None,
        language: None,
        title: None,
        profile: None,
        level: None,
        pixel_format: None,
    }
}

fn test_audio_track() -> AudioMeta {
    AudioMeta {
        codec: "aac".to_string(),
        sample_rate: 48_000,
        channels: 2,
        channel_layout: None,
        track_index: 0,
        pid: None,
        language: None,
        title: None,
        profile: None,
    }
}

fn audio_packet(pts: i64, dts: i64) -> MediaPacket {
    MediaPacket {
        media_type: MediaType::Audio,
        track_index: 0,
        pts,
        dts,
        is_keyframe: false,
        format: PayloadFormat::Flv,
        payload: Bytes::from_static(&[0xAF, 0x01, 0x11, 0x22]),
    }
}

fn flv_aac_header(asc: &[u8]) -> MediaPacket {
    let mut payload = vec![0xAF, 0x00];
    payload.extend_from_slice(asc);
    MediaPacket {
        media_type: MediaType::Audio,
        track_index: 0,
        pts: 0,
        dts: 0,
        is_keyframe: false,
        format: PayloadFormat::Flv,
        payload: Bytes::from(payload),
    }
}

fn high_profile_annexb_keyframe() -> Vec<u8> {
    vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01,
        0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x00,
        0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00,
    ]
}

fn test_store() -> Fmp4HlsStore {
    Fmp4HlsStore::with_config(HlsConfig::default())
}

#[test]
fn video_flush_segment_clears_buffers_even_when_dts_rewind_fails_the_flush() {
    // A DTS rewind (e.g. an attacker-influenced FLV composition offset
    // decoupling PTS from DTS) makes build_mux_samples compute a
    // negative sample duration and return Err. If flush_segment
    // returned early on that Err without clearing
    // samples/payload, every future packet would keep accumulating in an
    // unbounded buffer for the rest of the stream.
    let mut state = VideoRenditionState::new(&test_video_meta(), None);
    let packet = MediaPacket {
        media_type: MediaType::Video,
        payload: Bytes::from(high_profile_annexb_keyframe()),
        is_keyframe: true,
        pts: 1_000,
        dts: 1_000,
        format: PayloadFormat::Raw,
        track_index: 0,
    };
    state.push_packet(&packet, 0).expect("push buffered sample");
    assert!(
        !state.buffer.samples.is_empty(),
        "sample must be buffered before flush"
    );

    let store = test_store();
    let result = state.flush_segment(&store, 0, 1.0, Some(-1_000));

    assert!(result.is_err(), "rewound next-DTS must fail the flush");
    assert!(
        state.buffer.samples.is_empty(),
        "samples must be cleared even when the flush fails, or they leak forever"
    );
    assert!(
        state.buffer.payload.is_empty(),
        "payload must be cleared even when the flush fails, or it leaks forever"
    );
    assert!(state.buffer.current_segment_start_ms.is_none());

    // A subsequent flush with no buffered samples must be a cheap no-op,
    // not another attempt to mux the stale (already-cleared) data.
    assert!(state.flush_segment(&store, 1, 1.0, None).is_ok());
}

fn high_profile_sequence_header() -> Vec<u8> {
    vec![
        0x17, 0x00, 0x00, 0x00, 0x00, // FLV video header + AVC sequence header
        0x01, // configurationVersion
        0x64, // profile = High
        0x00, // profile compatibility
        0x1F, // level = 3.1
        0xFF, // lengthSizeMinusOne = 3
        0xE1, // num SPS = 1
        0x00, 0x19, // SPS length = 25
        0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00, 0x00, 0x03,
        0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x62, 0xE4, 0x01, // num PPS = 1
        0x00, 0x04, // PPS length = 4
        0x68, 0xEE, 0x3C, 0x80,
    ]
}

fn flv_packet(payload: Vec<u8>) -> MediaPacket {
    MediaPacket {
        media_type: MediaType::Video,
        payload: Bytes::from(payload),
        is_keyframe: true,
        pts: 0,
        dts: 0,
        format: PayloadFormat::Flv,
        track_index: 0,
    }
}

#[test]
fn video_rendition_ignores_non_avc_sequence_header() {
    let mut hevc_header = high_profile_sequence_header();
    hevc_header[0] = 0x1C; // HEVC codec id 12, still packet type 0
    let state = VideoRenditionState::new(&test_video_meta(), Some(&hevc_header));
    assert!(state.buffer.sample_entry.is_none());
    assert!(
        !state.buffer.logged_missing_sample_entry,
        "HEVC ingest headers must not consume the one-shot avc1 warning"
    );
}

#[test]
fn audio_buffer_uses_next_audio_dts_or_default_frame_duration() {
    let track = test_audio_track();
    let mut buffer = AudioBuffer::new(&track, None).expect("audio buffer");
    buffer
        .push_packet(&audio_packet(900, 900), 0)
        .expect("push audio");
    let samples = buffer.build_samples(0, true).expect("samples");
    assert_eq!(samples.len(), 1);
    assert_eq!(
        samples[0].duration, 1_024,
        "a single audio sample uses the AAC frame duration, not a video segment boundary"
    );
    assert!(samples[0].sample_entry.is_some());

    buffer
        .push_packet(&audio_packet(921, 921), 0)
        .expect("push next audio");
    let samples = buffer.build_samples(0, false).expect("samples");
    assert_eq!(samples.len(), 2);
    assert_eq!(
        samples[0].duration, 1_008,
        "the preceding sample uses the next audio sample's DTS"
    );
    assert_eq!(samples[1].duration, 1_024);
    assert!(
        samples[0].sample_entry.is_none(),
        "unchanged entry must not be cloned or re-announced per sample"
    );
}

#[test]
fn in_band_aac_header_updates_buffer_rate_channels_and_entry() {
    let track = test_audio_track();
    let mut buffer = AudioBuffer::new(&track, None).expect("audio buffer");
    buffer
        .push_packet(&flv_aac_header(&[0x13, 0x08]), 0)
        .expect("push 24kHz mono header");
    assert_eq!(buffer.sample_rate, 24_000);
    assert_eq!(buffer.channels, 1);
    buffer
        .push_packet(&audio_packet(0, 0), 0)
        .expect("push audio at 24kHz");

    let samples = buffer.build_samples(0, true).expect("samples");
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].duration, 1_024);
    assert_eq!(samples[0].timescale.get(), 24_000);
    let entry = buffer.sample_entry.clone();
    let shiguredo_mp4::boxes::SampleEntry::Mp4a(mp4a) = entry else {
        panic!("expected mp4a sample entry");
    };
    assert_eq!(mp4a.audio.channelcount, 1);
    assert_eq!(mp4a.audio.samplerate.integer, 24_000);

    let mut mixed = AudioBuffer::new(&track, None).expect("audio buffer");
    mixed
        .push_packet(&audio_packet(0, 0), 0)
        .expect("buffer old audio");
    assert!(
        mixed
            .push_packet(&flv_aac_header(&[0x13, 0x08]), 0)
            .is_err(),
        "a mid-segment AAC config change must be flushed before mixing entries"
    );
}

#[test]
fn video_rendition_keeps_sample_entry_when_later_sequence_header_fails() {
    let mut state =
        VideoRenditionState::new(&test_video_meta(), Some(&high_profile_sequence_header()));
    let codec = sample_entry_codec_string(state.buffer.sample_entry.as_ref().expect("avc1"))
        .expect("codec string");
    assert_eq!(codec, "avc1.64001f");

    state
        .push_packet(&flv_packet(vec![0x17, 0x00]), 0)
        .expect("malformed AVC sequence header is skipped");
    assert_eq!(
        sample_entry_codec_string(state.buffer.sample_entry.as_ref().expect("kept avc1"))
            .as_deref(),
        Some("avc1.64001f")
    );
}
