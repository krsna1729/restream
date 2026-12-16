#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]
use std::cmp::Reverse;
use std::num::NonZeroU32;

use shiguredo_mp4::{
    FixedPointNumber, TrackKind, Uint,
    bitstream::{
        h264::{H264SampleEntryConfig, LengthSize, build_avc1_box, build_avc1_box_from_annexb},
        h265::{H265ConstantFrameRate, H265SampleEntryConfig, build_hvc1_box_from_annexb},
    },
    boxes::{AudioSampleEntryFields, EsdsBox, Mp4aBox, SampleEntry},
    codec_string,
    descriptors::{DecoderConfigDescriptor, DecoderSpecificInfo, EsDescriptor, SlConfigDescriptor},
    mux::Sample,
};

use super::boxes::{read_box_header, write_at, write_box_size};
use restream_core::codec::adts_frame_count;
use restream_core::codec::avcc_record;
use restream_core::codec::build_aac_sequence_header;
use restream_core::metadata::{AudioMeta, VideoMeta};
use restream_core::{MediaPacket, PayloadFormat};
use restream_rtmp::enhanced_rtmp_hevc::EX_CODED_FRAMES;
use restream_rtmp::enhanced_rtmp_hevc::EX_CODED_FRAMES_X;
use restream_rtmp::enhanced_rtmp_hevc::EX_SEQUENCE_START;
use restream_rtmp::enhanced_rtmp_hevc::ex_video_tag;
use restream_rtmp::flv::flv_video_config;

pub(super) const VIDEO_TIMESCALE: u32 = 90_000;

/// One media sample buffered until the segment's muxer consumes it.
pub(super) struct BufferedSample {
    pub(super) pts: i64,
    pub(super) dts: i64,
    pub(super) keyframe: bool,
    pub(super) data_offset: u64,
    pub(super) data_size: usize,
    pub(super) default_duration: u32,
}

/// Build a track's mux samples with its payload placed at `offset_base` in
/// a shared `mdat` (the audio track after the video track of one muxed
/// segment).
pub(super) fn build_mux_samples_at(
    buffered: &[BufferedSample],
    track_kind: TrackKind,
    timescale: u32,
    sample_entry: Option<&SampleEntry>,
    next_segment_first_dts: Option<i64>,
    offset_base: u64,
) -> Result<Vec<Sample>, String> {
    let timescale = NonZeroU32::new(timescale).ok_or_else(|| "zero timescale".to_string())?;
    let mut samples = Vec::with_capacity(buffered.len());
    let mut sample_entry = sample_entry.cloned();
    let mut buffered_iter = buffered.iter().peekable();
    while let Some(sample) = buffered_iter.next() {
        let next_dts = buffered_iter
            .peek()
            .map(|next| next.dts)
            .or(next_segment_first_dts)
            .unwrap_or_else(|| {
                sample
                    .dts
                    .saturating_add(i64::from(sample.default_duration))
            });
        let duration = next_dts.saturating_sub(sample.dts);
        if duration <= 0 || duration > u32::MAX as i64 {
            return Err(format!("invalid sample duration: {duration}"));
        }
        let composition_time_offset = if track_kind == TrackKind::Video {
            let cto = sample.pts.saturating_sub(sample.dts);
            if cto == 0 {
                None
            } else if !(i32::MIN as i64..=i32::MAX as i64).contains(&cto) {
                return Err(format!("composition offset out of i32 range: {cto}"));
            } else {
                Some(cto)
            }
        } else {
            None
        };
        let data_offset = sample
            .data_offset
            .checked_add(offset_base)
            .ok_or_else(|| "sample payload offset overflow".to_string())?;
        samples.push(Sample {
            track_kind,
            sample_entry: sample_entry.take(),
            keyframe: sample.keyframe,
            timescale,
            duration: duration as u32,
            composition_time_offset,
            data_offset,
            data_size: sample.data_size,
        });
    }
    Ok(samples)
}

/// The video codec a preview rendition packages: H.264 as `avc1`, H.265 as
/// `hvc1` (parameter sets out of band, in the sample entry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreviewVideoCodec {
    H264,
    H265,
}

impl PreviewVideoCodec {
    pub(super) fn of(video: &VideoMeta) -> Self {
        if video.codec.eq_ignore_ascii_case("hevc") || video.codec.eq_ignore_ascii_case("h265") {
            Self::H265
        } else {
            Self::H264
        }
    }
}

/// The codec of an FLV video sequence header of any kind the preview reads:
/// classic H.264, legacy H.265 (codec id 12), or an enhanced RTMP sequence
/// start; `None` for any other tag.
pub(super) fn flv_sequence_header_codec(payload: &[u8]) -> Option<PreviewVideoCodec> {
    if let Some(tag) = ex_video_tag(payload) {
        return (tag.packet_type == EX_SEQUENCE_START).then_some(if tag.is_hevc() {
            PreviewVideoCodec::H265
        } else {
            PreviewVideoCodec::H264
        });
    }
    match payload {
        [tag, 0, ..] if tag & 0x0F == 7 => Some(PreviewVideoCodec::H264),
        [tag, 0, ..] if tag & 0x0F == 12 => Some(PreviewVideoCodec::H265),
        _ => None,
    }
}

pub(super) fn is_flv_video_sequence_header(payload: &[u8]) -> bool {
    flv_sequence_header_codec(payload).is_some()
}

/// The sample entry an FLV video sequence header describes: `avc1` for
/// H.264, `hvc1` for H.265.
pub(super) fn build_sample_entry_from_flv_sequence_header(header: &[u8]) -> Option<SampleEntry> {
    if is_flv_avc_sequence_header(header) {
        return build_h264_sample_entry_from_flv_sequence_header(header);
    }
    let hevc = flv_sequence_header_codec(header) == Some(PreviewVideoCodec::H265);
    let (nalu_len_size, annexb) = flv_video_config(header)?;
    let length_size =
        LengthSize::from_length_size_minus_one(u8::try_from(nalu_len_size.checked_sub(1)?).ok()?)
            .ok()?;
    if hevc {
        build_hevc_sample_entry(&annexb, length_size)
    } else {
        build_avc1_box_from_annexb(&annexb, &H264SampleEntryConfig { length_size })
            .ok()
            .map(SampleEntry::Avc1)
    }
}

fn build_hevc_sample_entry(annexb: &[u8], length_size: LengthSize) -> Option<SampleEntry> {
    build_hvc1_box_from_annexb(
        annexb,
        &H265SampleEntryConfig {
            length_size,
            avg_frame_rate: H265SampleEntryConfig::AVG_FRAME_RATE_UNSPECIFIED,
            constant_frame_rate: H265ConstantFrameRate::Unknown,
        },
    )
    .ok()
    .map(SampleEntry::Hvc1)
}

/// The sample entry a video packet carries, if it carries one: an FLV
/// sequence header, or a raw keyframe with its parameter sets in band.
pub(super) fn build_sample_entry_from_video_packet(
    packet: &MediaPacket,
    codec: PreviewVideoCodec,
) -> Option<SampleEntry> {
    match (packet.format, codec) {
        (PayloadFormat::Flv, _) => (flv_sequence_header_codec(&packet.payload) == Some(codec))
            .then(|| build_sample_entry_from_flv_sequence_header(&packet.payload))
            .flatten(),
        (PayloadFormat::Raw, PreviewVideoCodec::H264) => {
            build_h264_sample_entry_from_video_packet(packet)
        }
        (PayloadFormat::Raw, PreviewVideoCodec::H265) => {
            build_hevc_sample_entry(&packet.payload, LengthSize::FourBytes)
        }
    }
}

/// The length-prefixed NAL units of an FLV coded-frame tag (classic or
/// enhanced); `None` for a sequence header or any other tag.
pub(super) fn flv_coded_frame_body(payload: &[u8]) -> Option<&[u8]> {
    if let Some(tag) = ex_video_tag(payload) {
        return matches!(tag.packet_type, EX_CODED_FRAMES | EX_CODED_FRAMES_X)
            .then_some(tag.body)
            .filter(|body| !body.is_empty());
    }
    match payload {
        [_, packet_type, ..] if *packet_type != 0 => {
            payload.get(5..).filter(|body| !body.is_empty())
        }
        _ => None,
    }
}

pub(super) fn is_flv_avc_sequence_header(payload: &[u8]) -> bool {
    matches!(payload, [tag, 0, ..] if tag & 0x0F == 7)
}

pub(super) fn build_h264_sample_entry_from_video_packet(
    packet: &MediaPacket,
) -> Option<SampleEntry> {
    match packet.format {
        PayloadFormat::Flv => {
            if is_flv_avc_sequence_header(&packet.payload) {
                build_h264_sample_entry_from_flv_sequence_header(&packet.payload)
            } else {
                None
            }
        }
        PayloadFormat::Raw => build_avc1_box_from_annexb(
            &packet.payload,
            &H264SampleEntryConfig {
                length_size: LengthSize::FourBytes,
            },
        )
        .ok()
        .map(SampleEntry::Avc1),
    }
}

pub(super) fn build_h264_sample_entry_from_flv_sequence_header(
    sequence_header: &[u8],
) -> Option<SampleEntry> {
    if !is_flv_avc_sequence_header(sequence_header) {
        return None;
    }
    let record = avcc_record(sequence_header.get(5..)?)?;
    let length_size = LengthSize::from_length_size_minus_one(record.length_size_minus_one).ok()?;
    let owned = |list: &[&[u8]]| list.iter().map(|nalu| nalu.to_vec()).collect::<Vec<_>>();
    build_avc1_box(
        &owned(&record.sps),
        &owned(&record.pps),
        &H264SampleEntryConfig { length_size },
    )
    .ok()
    .map(SampleEntry::Avc1)
}

pub(super) fn sample_entry_codec_string(sample_entry: &SampleEntry) -> Option<String> {
    codec_string::from_sample_entry(sample_entry).ok()
}

pub(super) fn build_aac_sample_entry(
    track: &AudioMeta,
    audio_sequence_header: Option<&[u8]>,
) -> Option<SampleEntry> {
    build_aac_sample_entry_for(track.sample_rate, track.channels, audio_sequence_header)
}

pub(super) fn build_aac_sample_entry_for(
    sample_rate: u32,
    channels: u32,
    audio_sequence_header: Option<&[u8]>,
) -> Option<SampleEntry> {
    let asc = audio_sequence_header
        .and_then(flv_aac_sequence_header_asc)
        .filter(|asc| aac_asc_prefix_is_valid(asc))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let header = build_aac_sequence_header(sample_rate, channels);
            flv_aac_sequence_header_asc(header.as_ref())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| vec![0x12, 0x10])
        });
    let samplerate_hz = if sample_rate <= u32::from(u16::MAX) {
        sample_rate as u16
    } else {
        0
    };
    let channelcount = u16::try_from(channels.max(1)).ok()?;
    let esds_box = EsdsBox {
        es: EsDescriptor {
            es_id: EsDescriptor::MIN_ES_ID,
            stream_priority: EsDescriptor::LOWEST_STREAM_PRIORITY,
            depends_on_es_id: None,
            url_string: None,
            ocr_es_id: None,
            dec_config_descr: DecoderConfigDescriptor {
                object_type_indication:
                    DecoderConfigDescriptor::OBJECT_TYPE_INDICATION_AUDIO_ISO_IEC_14496_3,
                stream_type: DecoderConfigDescriptor::STREAM_TYPE_AUDIO,
                up_stream: DecoderConfigDescriptor::UP_STREAM_FALSE,
                buffer_size_db: Uint::new(0),
                max_bitrate: 0,
                avg_bitrate: 0,
                dec_specific_info: Some(DecoderSpecificInfo { payload: asc }),
            },
            sl_config_descr: SlConfigDescriptor,
        },
    };
    Some(SampleEntry::Mp4a(Mp4aBox {
        audio: AudioSampleEntryFields {
            data_reference_index: AudioSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            channelcount,
            samplesize: AudioSampleEntryFields::DEFAULT_SAMPLESIZE,
            samplerate: FixedPointNumber::new(samplerate_hz, 0),
        },
        esds_box,
        unknown_boxes: Vec::new(),
    }))
}

/// The raw AudioSpecificConfig bytes of an FLV AAC sequence header, preserving
/// Main/LTP/HE-AAC (SBR/PS) objects shiguredo_mp4's AAC-LC-only typed parser
/// would reject.
pub(super) fn flv_aac_sequence_header_asc(payload: &[u8]) -> Option<&[u8]> {
    match payload {
        [tag, 0, asc @ ..] if (tag & 0xF0) == 0xA0 && !asc.is_empty() => Some(asc),
        _ => None,
    }
}

pub(crate) fn is_flv_aac_sequence_header(payload: &[u8]) -> bool {
    flv_aac_sequence_header_asc(payload).is_some()
}

/// Validate the fixed prefix every AudioSpecificConfig has, without parsing
/// the codec-specific tail (so SBR/Main/LTP configs stay accepted verbatim).
fn aac_asc_prefix_is_valid(asc: &[u8]) -> bool {
    let mut bits = AscBitReader::new(asc);
    let Some(aot) = bits.read(5) else {
        return false;
    };
    if aot == 31 && bits.read(6).is_none() {
        return false;
    }
    let Some(freq_index) = bits.read(4) else {
        return false;
    };
    if freq_index == 15 && bits.read(24).is_none() {
        return false;
    }
    let Some(channels) = bits.read(4) else {
        return false;
    };
    aot != 0 && channels != 0
}

pub(super) struct AscBitReader<'a> {
    bytes: &'a [u8],
    bit_offset: usize,
}

impl<'a> AscBitReader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            bit_offset: 0,
        }
    }

    pub(super) fn read(&mut self, count: usize) -> Option<u32> {
        let end = self.bit_offset.checked_add(count)?;
        if end > self.bytes.len().checked_mul(8)? {
            return None;
        }
        let mut value = 0u32;
        for bit in self.bit_offset..end {
            let byte = self.bytes.get(bit.checked_div(8)?)?;
            let bit_in_byte = bit.checked_rem(8)?;
            let shift = 7u32.checked_sub(u32::try_from(bit_in_byte).ok()?)?;
            let bit_value = u32::from(*byte).checked_shr(shift)? & 1;
            value = value.checked_mul(2)?.checked_add(bit_value)?;
        }
        self.bit_offset = end;
        Some(value)
    }
}

struct TfdtPatch {
    box_offset: usize,
    size: usize,
    header_len: usize,
    payload: usize,
    time_start: usize,
    version: u8,
    base: u64,
    widen: bool,
}

struct TrafPatch {
    box_offset: usize,
    size: usize,
    header_len: usize,
}

struct TrunPatch {
    field_offset: usize,
    value: i32,
}

struct TfdtInsertion {
    at: usize,
    bytes: [u8; 4],
}

/// Replace every track's `tfdt` base media decode time in a muxed `moof`
/// with the segment's first sample DTS relative to the HLS zero. The muxer
/// only advances its own per-track decode_time from 0 and ignores a track's
/// first-sample offset; audio starting late or after a gap would otherwise
/// lose its timeline position.
struct TfdtPlan {
    moof_size: usize,
    moof_header_len: usize,
    trafs: Vec<TrafPatch>,
    tfdts: Vec<TfdtPatch>,
    truns: Vec<TrunPatch>,
}

pub(super) fn patch_tfdt_base_times(metadata: &mut Vec<u8>, bases: &[u64]) -> Result<(), String> {
    let plan = parse_tfdt_plan(metadata.as_slice(), bases)?;
    apply_tfdt_plan(metadata, plan)
}

fn parse_tfdt_plan(metadata: &[u8], bases: &[u64]) -> Result<TfdtPlan, String> {
    let (moof_size, moof_header_len, moof_type) = read_box_header(metadata, 0)?;
    if moof_type != *b"moof" {
        return Err("fMP4 metadata does not start with moof".to_string());
    }
    let mut plan = TfdtPlan {
        moof_size,
        moof_header_len,
        trafs: Vec::new(),
        tfdts: Vec::new(),
        truns: Vec::new(),
    };
    let mut child = moof_header_len;
    while child < moof_size {
        let (child_size, child_header, child_type) = read_box_header(metadata, child)?;
        let child_end = child
            .checked_add(child_size)
            .ok_or_else(|| "fMP4 child box end overflow".to_string())?;
        if child_end > moof_size {
            return Err("fMP4 child box exceeds moof".to_string());
        }
        if child_type == *b"traf" {
            let base = bases
                .get(plan.trafs.len())
                .copied()
                .ok_or_else(|| format!("unexpected traf {} in moof", plan.trafs.len()))?;
            let (traf, tfdt) = parse_traf_patch(
                metadata,
                child,
                child_size,
                child_header,
                child_end,
                base,
                &mut plan.truns,
            )?;
            plan.trafs.push(traf);
            plan.tfdts.push(tfdt);
        }
        child = child_end;
    }
    if plan.trafs.len() != bases.len() {
        return Err(format!(
            "expected {} traf boxes, found {}",
            bases.len(),
            plan.trafs.len()
        ));
    }
    Ok(plan)
}

fn parse_traf_patch(
    metadata: &[u8],
    box_offset: usize,
    size: usize,
    header_len: usize,
    child_end: usize,
    base: u64,
    truns: &mut Vec<TrunPatch>,
) -> Result<(TrafPatch, TfdtPatch), String> {
    let mut offset = box_offset
        .checked_add(header_len)
        .ok_or_else(|| "traf payload offset overflow".to_string())?;
    let mut tfdt = None;
    while offset < child_end {
        let (box_size, box_header, box_type) = read_box_header(metadata, offset)?;
        let box_end = offset
            .checked_add(box_size)
            .ok_or_else(|| "traf child box end overflow".to_string())?;
        if box_end > child_end {
            return Err("traf child box exceeds traf".to_string());
        }
        let payload = offset
            .checked_add(box_header)
            .ok_or_else(|| "traf child payload offset overflow".to_string())?;
        if box_type == *b"tfdt" && tfdt.is_none() {
            tfdt = Some(parse_tfdt_patch(
                metadata, offset, box_size, box_header, payload, base,
            )?);
        } else if box_type == *b"trun" {
            collect_trun_patch(metadata, payload, truns)?;
        }
        offset = box_end;
    }
    let Some(tfdt) = tfdt else {
        return Err("traf missing tfdt".to_string());
    };
    Ok((
        TrafPatch {
            box_offset,
            size,
            header_len,
        },
        tfdt,
    ))
}

fn parse_tfdt_patch(
    metadata: &[u8],
    box_offset: usize,
    size: usize,
    header_len: usize,
    payload: usize,
    base: u64,
) -> Result<TfdtPatch, String> {
    let version = *metadata
        .get(payload)
        .ok_or_else(|| "tfdt missing full box header".to_string())?;
    let time_start = payload
        .checked_add(4)
        .ok_or_else(|| "tfdt time offset overflow".to_string())?;
    let time_len = match version {
        0 => 4usize,
        1 => 8usize,
        other => return Err(format!("unsupported tfdt version {other}")),
    };
    let time_end = time_start
        .checked_add(time_len)
        .ok_or_else(|| "tfdt end overflow".to_string())?;
    metadata
        .get(time_start..time_end)
        .ok_or_else(|| "tfdt truncated".to_string())?;
    let widen = version == 0 && base > u64::from(u32::MAX);
    Ok(TfdtPatch {
        box_offset,
        size,
        header_len,
        payload,
        time_start,
        version,
        base,
        widen,
    })
}

fn collect_trun_patch(
    metadata: &[u8],
    payload: usize,
    truns: &mut Vec<TrunPatch>,
) -> Result<(), String> {
    let full = metadata
        .get(
            payload
                ..payload
                    .checked_add(4)
                    .ok_or_else(|| "trun flags offset overflow".to_string())?,
        )
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .ok_or_else(|| "trun missing full box header".to_string())?;
    let flags = u32::from_be_bytes(full) & 0x00FF_FFFF;
    if flags & 0x0000_0001 == 0 {
        return Ok(());
    }
    let field_offset = payload
        .checked_add(8)
        .ok_or_else(|| "trun data_offset field overflow".to_string())?;
    let value = metadata
        .get(
            field_offset
                ..field_offset
                    .checked_add(4)
                    .ok_or_else(|| "trun data_offset end overflow".to_string())?,
        )
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(i32::from_be_bytes)
        .ok_or_else(|| "trun data_offset truncated".to_string())?;
    truns.push(TrunPatch {
        field_offset,
        value,
    });
    Ok(())
}

fn apply_tfdt_plan(metadata: &mut Vec<u8>, plan: TfdtPlan) -> Result<(), String> {
    let TfdtPlan {
        moof_size,
        moof_header_len,
        trafs,
        tfdts,
        truns,
    } = plan;
    let widened = tfdts.iter().filter(|tfdt| tfdt.widen).count();
    let growth = widened
        .checked_mul(4)
        .ok_or_else(|| "fMP4 metadata growth overflow".to_string())?;
    if growth > 0 {
        metadata
            .try_reserve(growth)
            .map_err(|_| "fMP4 metadata resize failed".to_string())?;
        let growth_i32 =
            i32::try_from(growth).map_err(|_| "fMP4 metadata growth exceeds i32".to_string())?;
        for trun in &truns {
            let value = trun
                .value
                .checked_add(growth_i32)
                .ok_or_else(|| "trun data_offset overflow".to_string())?;
            write_at(
                metadata.as_mut_slice(),
                trun.field_offset,
                &value.to_be_bytes(),
            )?;
        }
        let new_moof_size = moof_size
            .checked_add(growth)
            .ok_or_else(|| "moof size overflow".to_string())?;
        write_box_size(metadata.as_mut_slice(), 0, moof_header_len, new_moof_size)?;
    }
    let mut insertions = update_tfdts(metadata.as_mut_slice(), &trafs, &tfdts)?;
    insertions.sort_by_key(|insertion| Reverse(insertion.at));
    for insertion in insertions {
        if insertion.at > metadata.len() {
            return Err("tfdt insert offset out of range".to_string());
        }
        for (index, byte) in insertion.bytes.iter().copied().enumerate() {
            let at = insertion
                .at
                .checked_add(index)
                .ok_or_else(|| "tfdt insert byte offset overflow".to_string())?;
            if at > metadata.len() {
                return Err("tfdt insert byte out of range".to_string());
            }
            metadata.insert(at, byte);
        }
    }
    Ok(())
}

fn update_tfdts(
    metadata: &mut [u8],
    trafs: &[TrafPatch],
    tfdts: &[TfdtPatch],
) -> Result<Vec<TfdtInsertion>, String> {
    let mut insertions = Vec::new();
    for (traf, tfdt) in trafs.iter().zip(tfdts.iter()) {
        if tfdt.widen {
            let four = 4usize;
            let new_traf_size = traf
                .size
                .checked_add(four)
                .ok_or_else(|| "traf size overflow".to_string())?;
            write_box_size(metadata, traf.box_offset, traf.header_len, new_traf_size)?;
            let new_tfdt_size = tfdt
                .size
                .checked_add(four)
                .ok_or_else(|| "tfdt size overflow".to_string())?;
            write_box_size(metadata, tfdt.box_offset, tfdt.header_len, new_tfdt_size)?;
            write_at(metadata, tfdt.payload, &[1u8])?;
            let bytes = tfdt.base.to_be_bytes();
            let high = bytes
                .get(..4)
                .ok_or_else(|| "tfdt high word missing".to_string())?;
            let low = bytes
                .get(4..)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| "tfdt low word missing".to_string())?;
            write_at(metadata, tfdt.time_start, high)?;
            insertions.push(TfdtInsertion {
                at: tfdt
                    .time_start
                    .checked_add(four)
                    .ok_or_else(|| "tfdt insert offset overflow".to_string())?,
                bytes: low,
            });
        } else if tfdt.version == 0 {
            let value = u32::try_from(tfdt.base)
                .map_err(|_| "tfdt base exceeds version 0 range".to_string())?;
            write_at(metadata, tfdt.time_start, &value.to_be_bytes())?;
        } else {
            write_at(metadata, tfdt.time_start, &tfdt.base.to_be_bytes())?;
        }
    }
    Ok(insertions)
}

pub(super) fn default_video_duration(video: &VideoMeta) -> u32 {
    if video.fps.is_finite() && video.fps > 0.0 {
        ((VIDEO_TIMESCALE as f64 / video.fps).round() as u32).max(1)
    } else {
        3_000
    }
}

pub(super) fn audio_default_duration(packet: &MediaPacket, sample_rate: u32) -> u32 {
    let frames = match packet.format {
        PayloadFormat::Flv => 1,
        PayloadFormat::Raw => {
            let count = adts_frame_count(&packet.payload);
            if count == 0 { 1 } else { count }
        }
    };
    let frame_samples = 1024u32;
    let duration = frame_samples.saturating_mul(frames as u32);
    duration.min(sample_rate.max(duration)).max(1)
}

pub(super) fn rescale_ms(ms: i64, timescale: u32) -> i64 {
    ms.saturating_mul(timescale as i64) / 1000
}
