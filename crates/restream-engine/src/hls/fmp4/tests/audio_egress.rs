use bytes::Bytes;
use restream_core::metadata::AudioMeta;
use restream_core::{MediaPacket, MediaType, PayloadFormat};
use shiguredo_mp4::{TrackKind, boxes::SampleEntry};

use super::super::codec::{
    BufferedSample, VIDEO_TIMESCALE, build_aac_sample_entry, build_mux_samples_at,
    sample_entry_codec_string,
};
use super::super::rendition::MuxedRenditionState;
use super::super::{Fmp4HlsStore, Renditions};
use super::{dummy_avc_sample_entry, high_profile_sequence_header, test_video_meta};

fn test_aac_track() -> AudioMeta {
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

fn test_video_packet(dts_ms: i64, keyframe: bool) -> MediaPacket {
    let payload = if keyframe {
        vec![0x17, 0x01, 0, 0, 0, 0, 0, 0, 1, 0x65]
    } else {
        vec![0x27, 0x01, 0, 0, 0, 0, 0, 0, 1, 0x41]
    };
    MediaPacket {
        media_type: MediaType::Video,
        track_index: 0,
        pts: dts_ms,
        dts: dts_ms,
        is_keyframe: keyframe,
        format: PayloadFormat::Flv,
        payload: Bytes::from(payload),
    }
}

fn test_audio_packet(dts_ms: i64) -> MediaPacket {
    MediaPacket {
        media_type: MediaType::Audio,
        track_index: 0,
        pts: dts_ms,
        dts: dts_ms,
        is_keyframe: false,
        format: PayloadFormat::Flv,
        payload: Bytes::from(vec![0xAF, 0x01, 0x11, 0x22]),
    }
}

fn test_flv_aac_header(asc: &[u8]) -> MediaPacket {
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

fn test_aac_track_at(track_index: u32) -> AudioMeta {
    let mut track = test_aac_track();
    track.track_index = track_index;
    track
}

fn test_audio_packet_for_track(track_index: u32, dts_ms: i64) -> MediaPacket {
    let mut packet = test_audio_packet(dts_ms);
    packet.track_index = track_index;
    packet
}

fn test_flv_aac_header_for_track(track_index: u32, dts_ms: i64, asc: &[u8]) -> MediaPacket {
    let mut packet = test_flv_aac_header(asc);
    packet.track_index = track_index;
    packet.pts = dts_ms;
    packet.dts = dts_ms;
    packet
}

struct TrafDetails {
    tfdt_version: u8,
    tfdt_base: u64,
    data_offset: Option<i32>,
    durations: Vec<u32>,
    sizes: Vec<u32>,
    sample_flags: Vec<u32>,
}

fn box_header(bytes: &[u8]) -> (usize, usize, [u8; 4]) {
    assert!(bytes.len() >= 8, "box header");
    let size32 = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    let kind = bytes[4..8].try_into().unwrap();
    if size32 == 1 {
        assert!(bytes.len() >= 16);
        let size = u64::from_be_bytes(bytes[8..16].try_into().unwrap()) as usize;
        (size, 16, kind)
    } else {
        assert!(size32 >= 8);
        (size32, 8, kind)
    }
}

fn traf_details(media: &[u8]) -> Vec<TrafDetails> {
    let mut details = Vec::new();
    let mut top_offset = 0;
    while top_offset < media.len() {
        let (size, header, kind) = box_header(&media[top_offset..]);
        assert!(
            size >= header && top_offset + size <= media.len(),
            "valid top-level box"
        );
        if kind == *b"moof" {
            let moof_payload = &media[top_offset + header..top_offset + size];
            let mut child_offset = 0;
            while child_offset < moof_payload.len() {
                let (child_size, child_header, child_type) =
                    box_header(&moof_payload[child_offset..]);
                assert!(
                    child_size >= child_header && child_offset + child_size <= moof_payload.len()
                );
                if child_type == *b"traf" {
                    let traf_payload =
                        &moof_payload[child_offset + child_header..child_offset + child_size];
                    let mut tfdt_version = None;
                    let mut tfdt_base = None;
                    let mut data_offset = None;
                    let mut durations = Vec::new();
                    let mut sizes = Vec::new();
                    let mut sample_flags = Vec::new();
                    let mut box_offset = 0;
                    while box_offset < traf_payload.len() {
                        let (box_size, box_header_len, box_kind) =
                            box_header(&traf_payload[box_offset..]);
                        assert!(
                            box_size >= box_header_len
                                && box_offset + box_size <= traf_payload.len()
                        );
                        let body =
                            &traf_payload[box_offset + box_header_len..box_offset + box_size];
                        if box_kind == *b"tfdt" {
                            let version = body[0];
                            let base = match version {
                                0 => u64::from(u32::from_be_bytes(body[4..8].try_into().unwrap())),
                                1 => u64::from_be_bytes(body[4..12].try_into().unwrap()),
                                other => panic!("unexpected tfdt version {other}"),
                            };
                            tfdt_version = Some(version);
                            tfdt_base = Some(base);
                        } else if box_kind == *b"trun" {
                            let flags =
                                u32::from_be_bytes(body[..4].try_into().unwrap()) & 0x00FF_FFFF;
                            let mut pos = 4;
                            let count =
                                u32::from_be_bytes(body[pos..pos + 4].try_into().unwrap()) as usize;
                            pos += 4;
                            if flags & 0x0001 != 0 {
                                data_offset = Some(i32::from_be_bytes(
                                    body[pos..pos + 4].try_into().unwrap(),
                                ));
                                pos += 4;
                            }
                            if flags & 0x0004 != 0 {
                                pos += 4;
                            }
                            for _ in 0..count {
                                if flags & 0x0100 != 0 {
                                    durations.push(u32::from_be_bytes(
                                        body[pos..pos + 4].try_into().unwrap(),
                                    ));
                                    pos += 4;
                                }
                                if flags & 0x0200 != 0 {
                                    sizes.push(u32::from_be_bytes(
                                        body[pos..pos + 4].try_into().unwrap(),
                                    ));
                                    pos += 4;
                                }
                                let mut sample_flag = 0u32;
                                if flags & 0x0400 != 0 {
                                    sample_flag =
                                        u32::from_be_bytes(body[pos..pos + 4].try_into().unwrap());
                                    pos += 4;
                                }
                                sample_flags.push(sample_flag);
                                if flags & 0x0800 != 0 {
                                    pos += 4;
                                }
                            }
                        }
                        box_offset += box_size;
                    }
                    details.push(TrafDetails {
                        tfdt_version: tfdt_version.expect("traf tfdt"),
                        tfdt_base: tfdt_base.expect("traf tfdt base"),
                        data_offset,
                        durations,
                        sizes,
                        sample_flags,
                    });
                }
                child_offset += child_size;
            }
        }
        top_offset += size;
    }
    details
}

fn tfdt_bases(media: &[u8]) -> Vec<u64> {
    traf_details(media)
        .into_iter()
        .map(|traf| traf.tfdt_base)
        .collect()
}

fn mp4a_audio_config(init: &[u8]) -> Option<(u16, u32)> {
    let pos = init.windows(4).position(|kind| kind == b"mp4a")?;
    let channelcount = u16::from_be_bytes(init.get(pos + 20..pos + 22)?.try_into().ok()?);
    let samplerate = u32::from(u16::from_be_bytes(
        init.get(pos + 28..pos + 30)?.try_into().ok()?,
    ));
    Some((channelcount, samplerate))
}

fn muxed_state(
    video_header: &[u8],
    track: &AudioMeta,
    audio_header: Option<&[u8]>,
) -> MuxedRenditionState {
    MuxedRenditionState::new(
        &test_video_meta(),
        Some(video_header),
        Some((track, audio_header)),
    )
}

#[test]
fn aac_sample_entry_preserves_non_lc_raw_asc() {
    let track = test_aac_track();
    for (asc, codec_string) in [
        (&[0x2B, 0x92, 0x08, 0x00][..], "mp4a.40.5"),
        (&[0x0A, 0x10][..], "mp4a.40.1"),
    ] {
        let mut header = vec![0xAF, 0x00];
        header.extend_from_slice(asc);
        let entry = build_aac_sample_entry(&track, Some(&header)).expect("mp4a sample entry");
        assert_eq!(
            sample_entry_codec_string(&entry).as_deref(),
            Some(codec_string)
        );
        let SampleEntry::Mp4a(mp4a) = entry else {
            panic!("expected mp4a sample entry");
        };
        let payload = mp4a
            .esds_box
            .es
            .dec_config_descr
            .dec_specific_info
            .expect("raw ASC payload")
            .payload;
        assert_eq!(payload, asc, "raw ASC bytes must be preserved");
    }
}

#[test]
fn in_band_aac_sequence_header_updates_init_and_marks_discontinuity() {
    let store = crate::hls::HlsStore::new();
    let track = test_aac_track();
    let video_header = high_profile_sequence_header();
    let mut state = muxed_state(&video_header, &track, Some(&[0xAF, 0x00, 0x12, 0x10]));
    state.push_packet(&test_video_packet(0, true), 0).unwrap();
    state.push_packet(&test_audio_packet(0), 0).unwrap();
    state
        .flush_segment(&store, 0, 1.0, None)
        .expect("first segment");
    let first_snapshot = store.snapshot().expect("first snapshot");
    let first_init = first_snapshot
        .init_segment
        .as_ref()
        .expect("first init")
        .clone();
    assert!(first_init.windows(2).any(|bytes| bytes == [0x12, 0x10]));

    state
        .push_packet(&test_video_packet(1_000, true), 0)
        .unwrap();
    state
        .push_packet(&test_flv_aac_header(&[0x2B, 0x92, 0x08, 0x00]), 0)
        .unwrap();
    state.push_packet(&test_audio_packet(1_000), 0).unwrap();
    state
        .flush_segment(&store, 1, 1.0, None)
        .expect("updated segment");

    let snapshot = store.snapshot().expect("snapshot");
    assert_eq!(snapshot.segments.len(), 1, "old init segments are cleared");
    assert_eq!(snapshot.segments[0].index, 1);
    let updated_init = snapshot
        .init_segment
        .as_ref()
        .expect("updated init")
        .clone();
    assert_ne!(updated_init, first_init);
    assert!(
        updated_init
            .windows(4)
            .any(|bytes| bytes == [0x2B, 0x92, 0x08, 0x00]),
        "init must carry the updated raw ASC"
    );
    assert!(
        snapshot
            .playlist
            .contains("#EXT-X-DISCONTINUITY-SEQUENCE:1\n"),
        "{}",
        snapshot.playlist
    );
}

#[test]
fn muxed_audio_tfdt_encodes_nonzero_start_and_boundary_gaps() {
    let store = crate::hls::HlsStore::new();
    let track = test_aac_track();
    let video_header = high_profile_sequence_header();
    let mut state = muxed_state(&video_header, &track, None);

    state.push_packet(&test_video_packet(0, true), 0).unwrap();
    state.push_packet(&test_audio_packet(500), 0).unwrap();
    state
        .flush_segment(&store, 0, 1.0, Some(1_000))
        .expect("first segment");
    let snapshot = store.snapshot().unwrap();
    assert_eq!(
        tfdt_bases(&snapshot.segments[0].data),
        vec![0, 24_000],
        "audio first sample at 500 ms must have tfdt 500ms * 48kHz"
    );
    let first_segment = traf_details(&snapshot.segments[0].data);
    assert_eq!(first_segment.len(), 2);
    assert_eq!(first_segment[0].durations, vec![90_000]);
    assert_eq!(
        first_segment[1].durations,
        vec![1_024],
        "a single 500 ms audio sample keeps its AAC frame duration, not the 1 s video boundary"
    );
    assert_ne!(first_segment[1].durations, vec![24_000]);

    state
        .push_packet(&test_video_packet(1_000, true), 0)
        .unwrap();
    state.push_packet(&test_audio_packet(1_300), 0).unwrap();
    state
        .flush_segment(&store, 1, 1.0, None)
        .expect("second segment");
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.segments.len(), 2);
    assert_eq!(
        tfdt_bases(&snapshot.segments[1].data),
        vec![90_000, 62_400],
        "audio boundary gap must not drift from the absolute relative DTS"
    );
    let second_segment = traf_details(&snapshot.segments[1].data);
    assert_eq!(second_segment.len(), 2);
    assert_eq!(second_segment[1].durations, vec![1_024]);
}

#[test]
fn audio_dts_equal_to_cut_keyframe_uses_default_duration_without_drop() {
    let store = crate::hls::HlsStore::new();
    let track = test_aac_track();
    let video_header = high_profile_sequence_header();
    let mut state = muxed_state(&video_header, &track, None);
    state.push_packet(&test_video_packet(0, true), 0).unwrap();
    state.push_packet(&test_audio_packet(1_000), 0).unwrap();
    state
        .flush_segment(&store, 0, 1.0, Some(1_000))
        .expect("audio at the cutting keyframe DTS must not drop the flush");
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.segments.len(), 1);
    let details = traf_details(&snapshot.segments[0].data);
    assert_eq!(details.len(), 2);
    assert_eq!(details[0].durations, vec![90_000]);
    assert_eq!(
        details[1].durations,
        vec![1_024],
        "zero duration is rejected"
    );
    assert_eq!(tfdt_bases(&snapshot.segments[0].data), vec![0, 48_000]);
}

#[test]
fn split_audio_dts_equal_to_cut_keyframe_keeps_segment() {
    let store = Fmp4HlsStore::new();
    let video_header = high_profile_sequence_header();
    let mut renditions = Renditions::new(
        test_video_meta(),
        Some(&video_header),
        vec![test_aac_track()],
        None,
        "split-audio-cut",
        &store,
    );
    renditions.push(
        &test_video_packet(0, true),
        &store,
        "split-audio-cut",
        1_000,
    );
    renditions.push(&test_audio_packet(1_000), &store, "split-audio-cut", 1_000);
    renditions.push(
        &test_video_packet(1_000, true),
        &store,
        "split-audio-cut",
        1_000,
    );
    let audio_segment = store
        .get_audio_segment(0, 0)
        .expect("split audio segment must not be dropped");
    let details = traf_details(&audio_segment);
    assert_eq!(details.len(), 1);
    assert_eq!(details[0].tfdt_base, 48_000);
    assert_eq!(details[0].durations, vec![1_024]);
}

#[test]
fn patched_base_above_u32_widens_tfdt_to_v1_and_keeps_offsets() {
    let store = crate::hls::HlsStore::new();
    let video_header = high_profile_sequence_header();
    let mut state = MuxedRenditionState::new(&test_video_meta(), Some(&video_header), None);
    state
        .push_packet(&test_video_packet(50_000_000, true), 0)
        .unwrap();
    state
        .flush_segment(&store, 0, 1.0, None)
        .expect("base above u32::MAX must widen tfdt instead of dropping the segment");
    let snapshot = store.snapshot().unwrap();
    let segment = &snapshot.segments[0].data;
    let details = traf_details(segment);
    assert_eq!(details.len(), 1);
    assert_eq!(details[0].tfdt_version, 1);
    assert_eq!(details[0].tfdt_base, 4_500_000_000);
    assert_eq!(details[0].durations, vec![3_000]);
    let (moof_size, _, moof_kind) = box_header(segment);
    assert_eq!(moof_kind, *b"moof");
    let (mdat_size, mdat_header, mdat_kind) = box_header(&segment[moof_size..]);
    assert_eq!(mdat_kind, *b"mdat");
    let payload_start = moof_size + mdat_header;
    assert_eq!(
        details[0].data_offset,
        Some(i32::try_from(payload_start).unwrap()),
        "trun data_offset must include the widened moof size"
    );
    assert_eq!(details[0].sizes, vec![5]);
    assert_eq!(&segment[payload_start..], &[0, 0, 0, 1, 0x65]);
    assert_eq!(mdat_size, mdat_header + 5);
}

#[test]
fn in_band_aac_header_updates_rate_channels_and_init_audio_config() {
    let store = crate::hls::HlsStore::new();
    let track = test_aac_track();
    let video_header = high_profile_sequence_header();
    let mut state = muxed_state(&video_header, &track, None);
    state.push_packet(&test_video_packet(0, true), 0).unwrap();
    state.push_packet(&test_audio_packet(0), 0).unwrap();
    state
        .flush_segment(&store, 0, 1.0, Some(1_000))
        .expect("first segment");
    let first_snapshot = store.snapshot().unwrap();
    let first_init = first_snapshot.init_segment.as_ref().expect("first init");
    assert_eq!(mp4a_audio_config(first_init), Some((2, 48_000)));

    state
        .push_packet(&test_video_packet(1_000, true), 0)
        .unwrap();
    state
        .push_packet(&test_flv_aac_header(&[0x13, 0x08]), 0)
        .unwrap();
    state.push_packet(&test_audio_packet(1_000), 0).unwrap();
    state
        .flush_segment(&store, 1, 1.0, Some(2_000))
        .expect("updated segment");
    let snapshot = store.snapshot().unwrap();
    let updated_init = snapshot.init_segment.as_ref().expect("updated init");
    assert_ne!(updated_init, first_init);
    assert_eq!(
        mp4a_audio_config(updated_init),
        Some((1, 24_000)),
        "in-band ASC must update Mp4aBox channels and sample rate"
    );
    let segment = snapshot
        .segments
        .iter()
        .find(|segment| segment.index == 1)
        .expect("updated segment");
    let details = traf_details(&segment.data);
    assert_eq!(details.len(), 2);
    assert_eq!(details[0].durations, vec![90_000]);
    assert_eq!(
        details[1].tfdt_base, 24_000,
        "audio timestamps use the updated 24 kHz timescale"
    );
    assert_eq!(details[1].durations, vec![1_024]);
}

#[test]
fn mid_segment_aac_header_defers_muxed_config_until_keyframe() {
    let store = crate::hls::HlsStore::new();
    let video_header = high_profile_sequence_header();
    let mut renditions = Renditions::new_muxed(
        test_video_meta(),
        Some(&video_header),
        vec![test_aac_track()],
        None,
        &store,
    );
    assert!(renditions.push(
        &test_video_packet(0, true),
        &store,
        "mid-config-muxed",
        1_000,
    ));
    assert!(renditions.push(&test_audio_packet(200), &store, "mid-config-muxed", 1_000,));
    assert!(
        !renditions.push(
            &test_flv_aac_header(&[0x13, 0x08]),
            &store,
            "mid-config-muxed",
            1_000,
        ),
        "changed AAC config is deferred until the next keyframe"
    );
    assert!(
        store.snapshot().is_none(),
        "old segment must remain open until the keyframe boundary"
    );
    assert!(renditions.push(
        &test_video_packet(500, false),
        &store,
        "mid-config-muxed",
        1_000,
    ));
    assert!(
        !renditions.push(&test_audio_packet(300), &store, "mid-config-muxed", 1_000,),
        "audio between the header and keyframe is dropped while awaiting the boundary"
    );
    assert!(store.snapshot().is_none());

    assert!(renditions.push(
        &test_video_packet(1_000, true),
        &store,
        "mid-config-muxed",
        1_000,
    ));
    let old_snapshot = store
        .snapshot()
        .expect("old segment must close at the keyframe");
    assert_eq!(old_snapshot.segments.len(), 1);
    assert_eq!(old_snapshot.segments[0].index, 0);
    let old_init = old_snapshot.init_segment.as_ref().expect("old init");
    assert_eq!(mp4a_audio_config(old_init), Some((2, 48_000)));
    let old_details = traf_details(&old_snapshot.segments[0].data);
    assert_eq!(old_details.len(), 2);
    assert_eq!(
        old_details[0].sample_flags[0] & 0x0001_0000,
        0,
        "old segment starts with its keyframe"
    );
    assert_ne!(
        old_details[0].sample_flags[1] & 0x0001_0000,
        0,
        "video interframe after the header remains in the old segment"
    );
    assert_eq!(old_details[1].tfdt_base, 9_600);
    assert_eq!(old_details[1].durations, vec![1_024]);

    assert!(renditions.push(&test_audio_packet(1_100), &store, "mid-config-muxed", 1_000,));
    renditions.flush_final(&store, "mid-config-muxed");
    let new_snapshot = store.snapshot().expect("new segment");
    let new_init = new_snapshot.init_segment.as_ref().expect("new init");
    assert_eq!(mp4a_audio_config(new_init), Some((1, 24_000)));
    let new_segment = new_snapshot
        .segments
        .iter()
        .find(|segment| segment.index == 1)
        .expect("new segment");
    let new_details = traf_details(&new_segment.data);
    assert_eq!(new_details.len(), 2);
    assert_eq!(
        new_details[0].sample_flags[0] & 0x0001_0000,
        0,
        "new-config segment must start with a video keyframe"
    );
    assert_eq!(new_details[1].tfdt_base, 26_400);
    assert_eq!(new_details[1].durations, vec![1_024]);
}

#[test]
fn mid_segment_aac_header_defers_split_config_until_keyframe() {
    let store = Fmp4HlsStore::new();
    let video_header = high_profile_sequence_header();
    let mut renditions = Renditions::new(
        test_video_meta(),
        Some(&video_header),
        vec![test_aac_track()],
        None,
        "mid-config-split",
        &store,
    );
    assert!(renditions.push(
        &test_video_packet(0, true),
        &store,
        "mid-config-split",
        1_000,
    ));
    assert!(renditions.push(&test_audio_packet(200), &store, "mid-config-split", 1_000,));
    assert!(
        !renditions.push(
            &test_flv_aac_header(&[0x13, 0x08]),
            &store,
            "mid-config-split",
            1_000,
        ),
        "changed AAC config is deferred until the next keyframe"
    );
    assert!(store.get_video_segment(0).is_none());
    assert!(store.get_audio_segment(0, 0).is_none());
    assert!(renditions.push(
        &test_video_packet(500, false),
        &store,
        "mid-config-split",
        1_000,
    ));
    assert!(!renditions.push(&test_audio_packet(300), &store, "mid-config-split", 1_000,));
    assert!(store.get_video_segment(0).is_none());
    assert!(store.get_audio_segment(0, 0).is_none());

    assert!(renditions.push(
        &test_video_packet(1_000, true),
        &store,
        "mid-config-split",
        1_000,
    ));
    let old_init = store.get_audio_init_segment(0).expect("old audio init");
    assert_eq!(mp4a_audio_config(&old_init), Some((2, 48_000)));
    let old_video = store.get_video_segment(0).expect("old split video segment");
    let old_video_details = traf_details(&old_video);
    assert_eq!(
        old_video_details[0].sample_flags[0] & 0x0001_0000,
        0,
        "old segment starts with its keyframe"
    );
    assert_ne!(
        old_video_details[0].sample_flags[1] & 0x0001_0000,
        0,
        "video interframe after the header remains in the old segment"
    );
    let old_audio = store
        .get_audio_segment(0, 0)
        .expect("old split audio segment");
    let old_details = traf_details(&old_audio);
    assert_eq!(old_details[0].tfdt_base, 9_600);
    assert_eq!(old_details[0].durations, vec![1_024]);

    assert!(renditions.push(&test_audio_packet(1_100), &store, "mid-config-split", 1_000,));
    renditions.flush_final(&store, "mid-config-split");
    let new_init = store.get_audio_init_segment(0).expect("new audio init");
    assert_eq!(mp4a_audio_config(&new_init), Some((1, 24_000)));
    let new_video = store.get_video_segment(1).expect("new split video segment");
    let new_video_details = traf_details(&new_video);
    assert_eq!(
        new_video_details[0].sample_flags[0] & 0x0001_0000,
        0,
        "new-config segment must start with a video keyframe"
    );
    let new_audio = store
        .get_audio_segment(0, 1)
        .expect("new split audio segment");
    let new_details = traf_details(&new_audio);
    assert_eq!(new_details[0].tfdt_base, 26_400);
    assert_eq!(new_details[0].durations, vec![1_024]);
}

#[test]
fn split_pending_audio_configs_are_per_track_and_applied_together() {
    let store = Fmp4HlsStore::new();
    let video_header = high_profile_sequence_header();
    let mut renditions = Renditions::new(
        test_video_meta(),
        Some(&video_header),
        vec![test_aac_track_at(0), test_aac_track_at(1)],
        None,
        "multi-track-config",
        &store,
    );
    assert!(renditions.push(
        &test_video_packet(0, true),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(renditions.push(
        &test_audio_packet_for_track(0, 200),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(renditions.push(
        &test_audio_packet_for_track(1, 200),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(!renditions.push(
        &test_flv_aac_header_for_track(0, 250, &[0x13, 0x08]),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(
        renditions.push(
            &test_audio_packet_for_track(1, 300),
            &store,
            "multi-track-config",
            1_000,
        ),
        "track A pending must not drop track B audio"
    );
    assert!(!renditions.push(
        &test_audio_packet_for_track(0, 300),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(!renditions.push(
        &test_flv_aac_header_for_track(1, 350, &[0x12, 0x10]),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(!renditions.push(
        &test_audio_packet_for_track(1, 400),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(renditions.push(
        &test_video_packet(1_000, true),
        &store,
        "multi-track-config",
        1_000,
    ));

    assert_eq!(
        mp4a_audio_config(&store.get_audio_init_segment(0).expect("old track 0 init")),
        Some((2, 48_000))
    );
    assert_eq!(
        mp4a_audio_config(&store.get_audio_init_segment(1).expect("old track 1 init")),
        Some((2, 48_000))
    );
    let old_a = store.get_audio_segment(0, 0).expect("old track 0 segment");
    let old_a_details = traf_details(&old_a);
    assert_eq!(old_a_details[0].tfdt_base, 9_600);
    assert_eq!(old_a_details[0].durations, vec![1_024]);
    let old_b = store.get_audio_segment(1, 0).expect("old track 1 segment");
    let old_b_details = traf_details(&old_b);
    assert_eq!(old_b_details[0].tfdt_base, 9_600);
    assert_eq!(old_b_details[0].durations, vec![4_800, 1_024]);

    assert!(renditions.push(
        &test_audio_packet_for_track(0, 1_100),
        &store,
        "multi-track-config",
        1_000,
    ));
    assert!(renditions.push(
        &test_audio_packet_for_track(1, 1_100),
        &store,
        "multi-track-config",
        1_000,
    ));
    renditions.flush_final(&store, "multi-track-config");

    assert_eq!(
        mp4a_audio_config(&store.get_audio_init_segment(0).expect("new track 0 init")),
        Some((1, 24_000))
    );
    assert_eq!(
        mp4a_audio_config(&store.get_audio_init_segment(1).expect("new track 1 init")),
        Some((2, 44_100))
    );
    let new_a = store.get_audio_segment(0, 1).expect("new track 0 segment");
    let new_a_details = traf_details(&new_a);
    assert_eq!(new_a_details[0].tfdt_base, 26_400);
    assert_eq!(new_a_details[0].durations, vec![1_024]);
    let new_b = store.get_audio_segment(1, 1).expect("new track 1 segment");
    let new_b_details = traf_details(&new_b);
    assert_eq!(new_b_details[0].tfdt_base, 48_510);
    assert_eq!(new_b_details[0].durations, vec![1_024]);
}

#[test]
fn early_dated_aac_header_is_rejected_without_side_effects() {
    let store = crate::hls::HlsStore::new();
    let video_header = high_profile_sequence_header();
    let mut renditions = Renditions::new_muxed(
        test_video_meta(),
        Some(&video_header),
        vec![test_aac_track()],
        None,
        &store,
    );
    assert!(renditions.push(
        &test_video_packet(1_000, true),
        &store,
        "early-header",
        1_000,
    ));
    assert!(renditions.push(&test_audio_packet(2_000), &store, "early-header", 1_000,));
    let mut early_header = test_flv_aac_header(&[0x13, 0x08]);
    early_header.pts = 500;
    early_header.dts = 500;
    assert!(
        !renditions.push(&early_header, &store, "early-header", 1_000),
        "an AAC header before the stream DTS zero must be rejected"
    );
    assert!(
        store.snapshot().is_none(),
        "early-dated header must not flush the open segment"
    );
    assert!(renditions.push(&test_audio_packet(3_000), &store, "early-header", 1_000,));
    renditions.flush_final(&store, "early-header");
    let snapshot = store.snapshot().expect("old-config segment");
    assert_eq!(snapshot.segments.len(), 1);
    assert_eq!(snapshot.segments[0].index, 0);
    let init = snapshot.init_segment.as_ref().expect("old init");
    assert_eq!(mp4a_audio_config(init), Some((2, 48_000)));
    let details = traf_details(&snapshot.segments[0].data);
    assert_eq!(details.len(), 2);
    assert_eq!(details[1].tfdt_base, 48_000);
    assert_eq!(details[1].durations, vec![48_000, 1_024]);
}

#[test]
fn late_audio_addition_starts_at_its_absolute_dts() {
    let store = crate::hls::HlsStore::new();
    let track = test_aac_track();
    let video_header = high_profile_sequence_header();
    let mut state = muxed_state(&video_header, &track, None);

    state.push_packet(&test_video_packet(0, true), 0).unwrap();
    state
        .flush_segment(&store, 0, 1.0, Some(1_000))
        .expect("video-only segment");
    assert!(
        !store
            .snapshot()
            .unwrap()
            .init_segment
            .as_ref()
            .unwrap()
            .windows(4)
            .any(|bytes| bytes == b"mp4a"),
        "video-only init must not advertise an audio track"
    );

    state
        .push_packet(&test_video_packet(1_000, true), 0)
        .unwrap();
    state.push_packet(&test_audio_packet(1_200), 0).unwrap();
    state
        .flush_segment(&store, 1, 1.0, None)
        .expect("late-audio segment");
    let snapshot = store.snapshot().unwrap();
    assert!(
        snapshot
            .init_segment
            .as_ref()
            .unwrap()
            .windows(4)
            .any(|bytes| bytes == b"mp4a"),
        "new audio track must be advertised in the new init"
    );
    assert_eq!(tfdt_bases(&snapshot.segments[0].data), vec![90_000, 57_600]);
}

#[test]
fn build_mux_samples_announces_sample_entry_once() {
    let buffered = vec![
        BufferedSample {
            pts: 0,
            dts: 0,
            keyframe: true,
            data_offset: 0,
            data_size: 4,
            default_duration: 3_000,
        },
        BufferedSample {
            pts: 3_000,
            dts: 3_000,
            keyframe: false,
            data_offset: 4,
            data_size: 4,
            default_duration: 3_000,
        },
    ];
    let samples = build_mux_samples_at(
        &buffered,
        TrackKind::Video,
        VIDEO_TIMESCALE,
        Some(&dummy_avc_sample_entry()),
        Some(6_000),
        0,
    )
    .expect("samples");
    assert!(samples[0].sample_entry.is_some());
    assert!(
        samples[1..]
            .iter()
            .all(|sample| sample.sample_entry.is_none()),
        "the muxer reuses its current sample entry after the first sample"
    );
}
