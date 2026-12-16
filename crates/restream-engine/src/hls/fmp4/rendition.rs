use bytes::Bytes;
use shiguredo_mp4::{TrackKind, boxes::SampleEntry, mux::Fmp4SegmentMuxer};
use tracing::warn;

use super::Fmp4SegmentSink;
use super::aac_config::aac_sequence_header_config;
use super::codec::{
    BufferedSample, PreviewVideoCodec, VIDEO_TIMESCALE, audio_default_duration,
    build_aac_sample_entry, build_aac_sample_entry_for, build_mux_samples_at,
    build_sample_entry_from_flv_sequence_header, build_sample_entry_from_video_packet,
    default_video_duration, flv_coded_frame_body, flv_sequence_header_codec,
    is_flv_aac_sequence_header, is_flv_video_sequence_header, patch_tfdt_base_times, rescale_ms,
    sample_entry_codec_string,
};
#[cfg(test)]
use super::store::Fmp4HlsStore;
use restream_core::codec::annexb_to_avcc_into;
use restream_core::codec::strip_adts;
use restream_core::metadata::{AudioMeta, VideoMeta};
use restream_core::{MediaPacket, MediaType, PayloadFormat};
use restream_rtmp::enhanced_rtmp_hevc::h265_annexb_to_length_prefixed_into;

#[derive(Default)]
struct MonotonicTimestampState {
    last_dts: Option<i64>,
}

impl MonotonicTimestampState {
    fn enforce(&mut self, pts: i64, dts: i64) -> (i64, i64) {
        let offset = pts.saturating_sub(dts);
        let corrected_dts = match self.last_dts {
            Some(last) if dts <= last => last + 1,
            _ => dts,
        };
        let corrected_pts = corrected_dts.saturating_add(offset);
        self.last_dts = Some(corrected_dts);
        (corrected_pts, corrected_dts)
    }
}

fn rescale_timestamp(value: i64, from_rate: u32, to_rate: u32) -> i64 {
    value
        .saturating_mul(i64::from(to_rate))
        .checked_div(i64::from(from_rate.max(1)))
        .unwrap_or(0)
}

/// One video track's buffered samples and payload for the open segment.
struct VideoBuffer {
    codec: PreviewVideoCodec,
    sample_entry: Option<SampleEntry>,
    entry_dirty: bool,
    payload: Vec<u8>,
    samples: Vec<BufferedSample>,
    timestamps: MonotonicTimestampState,
    default_duration: u32,
    current_segment_start_ms: Option<i64>,
    logged_missing_sample_entry: bool,
}

impl VideoBuffer {
    fn new(video: &VideoMeta, video_sequence_header: Option<&[u8]>) -> Self {
        let codec = PreviewVideoCodec::of(video);
        // A header of another codec (a stale one across a codec change) is
        // not this rendition's.
        let flv_sequence_header = video_sequence_header
            .filter(|payload| flv_sequence_header_codec(payload) == Some(codec));
        let sample_entry =
            flv_sequence_header.and_then(build_sample_entry_from_flv_sequence_header);
        let logged_missing_sample_entry = sample_entry.is_none() && flv_sequence_header.is_some();
        if logged_missing_sample_entry {
            warn!("fMP4 could not build a sample entry from the video sequence header");
        }
        Self {
            codec,
            entry_dirty: sample_entry.is_some(),
            sample_entry,
            payload: Vec::new(),
            samples: Vec::new(),
            timestamps: MonotonicTimestampState::default(),
            default_duration: default_video_duration(video),
            current_segment_start_ms: None,
            logged_missing_sample_entry,
        }
    }

    fn push_packet(&mut self, packet: &MediaPacket, zero_ms: i64) -> Result<(), String> {
        if packet.format == PayloadFormat::Flv && is_flv_video_sequence_header(&packet.payload) {
            if flv_sequence_header_codec(&packet.payload) != Some(self.codec) {
                return Ok(());
            }
            let parsed = build_sample_entry_from_flv_sequence_header(&packet.payload);
            if parsed.is_none() && !self.logged_missing_sample_entry {
                self.logged_missing_sample_entry = true;
                warn!("fMP4 could not parse a sample entry from an FLV sequence header");
            }
            if let Some(parsed) = parsed
                && self.sample_entry.as_ref() != Some(&parsed)
            {
                self.sample_entry = Some(parsed);
                self.entry_dirty = true;
            }
            return Ok(());
        }

        if self.sample_entry.is_none()
            && let Some(sample_entry) = build_sample_entry_from_video_packet(packet, self.codec)
        {
            self.sample_entry = Some(sample_entry);
            self.entry_dirty = true;
        }
        if self.sample_entry.is_none() {
            if !self.logged_missing_sample_entry {
                self.logged_missing_sample_entry = true;
                warn!("fMP4 is dropping packets until a sample entry can be built");
            }
            return Ok(());
        }

        let payload_start = self.payload.len() as u64;
        match packet.format {
            PayloadFormat::Flv => {
                let Some(body) = flv_coded_frame_body(&packet.payload) else {
                    return Ok(());
                };
                self.payload.extend_from_slice(body);
            }
            PayloadFormat::Raw => match self.codec {
                PreviewVideoCodec::H264 => {
                    annexb_to_avcc_into(&packet.payload, &mut self.payload);
                }
                PreviewVideoCodec::H265 => {
                    h265_annexb_to_length_prefixed_into(&packet.payload, &mut self.payload);
                }
            },
        }
        let payload_size = self.payload.len().saturating_sub(payload_start as usize);
        if payload_size == 0 {
            return Ok(());
        }

        let raw_pts = rescale_ms(packet.pts.saturating_sub(zero_ms), VIDEO_TIMESCALE);
        let raw_dts = rescale_ms(packet.dts.saturating_sub(zero_ms), VIDEO_TIMESCALE);
        let (pts, dts) = self.timestamps.enforce(raw_pts, raw_dts);
        self.current_segment_start_ms
            .get_or_insert(packet.pts.saturating_sub(zero_ms));
        self.samples.push(BufferedSample {
            pts,
            dts,
            keyframe: packet.is_keyframe,
            data_offset: payload_start,
            data_size: payload_size,
            default_duration: self.default_duration,
        });
        Ok(())
    }

    fn note_codec<S: Fmp4SegmentSink + ?Sized>(&self, store: &S) {
        if let Some(codec) = self
            .sample_entry
            .as_ref()
            .and_then(sample_entry_codec_string)
        {
            store.note_video_codec(codec);
        }
    }

    fn build_samples(
        &self,
        next_segment_first_relative_dts_ms: Option<i64>,
        offset_base: u64,
        announce_entry: bool,
    ) -> Result<Vec<shiguredo_mp4::mux::Sample>, String> {
        let Some(sample_entry) = self.sample_entry.as_ref() else {
            return Err("missing video sample entry".to_string());
        };
        let next_dts =
            next_segment_first_relative_dts_ms.map(|dts_ms| rescale_ms(dts_ms, VIDEO_TIMESCALE));
        let sample_entry = announce_entry.then_some(sample_entry);
        build_mux_samples_at(
            &self.samples,
            TrackKind::Video,
            VIDEO_TIMESCALE,
            sample_entry,
            next_dts,
            offset_base,
        )
    }

    fn timeline_base(&self) -> u64 {
        self.samples
            .first()
            .and_then(|sample| u64::try_from(sample.dts).ok())
            .unwrap_or(0)
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.payload.clear();
        self.current_segment_start_ms = None;
    }

    fn current_segment_duration_secs(&self) -> f64 {
        self.current_segment_start_ms
            .zip(self.samples.last())
            .map(|(start_ms, last)| ((last.pts / 90) as f64 - start_ms as f64).max(1.0) / 1000.0)
            .unwrap_or(1.0)
    }
}

struct AacHeaderUpdate {
    sample_rate: u32,
    channels: u32,
    sample_entry: Option<SampleEntry>,
}

/// One audio track's buffered samples and payload for the open segment.
struct AudioBuffer {
    track_index: u32,
    sample_rate: u32,
    channels: u32,
    sample_entry: SampleEntry,
    entry_dirty: bool,
    payload: Vec<u8>,
    samples: Vec<BufferedSample>,
    timestamps: MonotonicTimestampState,
    current_segment_start_ms: Option<i64>,
}

impl AudioBuffer {
    fn new(track: &AudioMeta, audio_sequence_header: Option<&[u8]>) -> Option<Self> {
        Some(Self {
            track_index: track.track_index,
            sample_rate: track.sample_rate.max(1),
            channels: track.channels.max(1),
            sample_entry: build_aac_sample_entry(track, audio_sequence_header)?,
            entry_dirty: true,
            payload: Vec::new(),
            samples: Vec::new(),
            timestamps: MonotonicTimestampState::default(),
            current_segment_start_ms: None,
        })
    }

    fn push_packet(&mut self, packet: &MediaPacket, zero_ms: i64) -> Result<(), String> {
        let raw_payload = match packet.format {
            PayloadFormat::Flv => {
                if is_flv_aac_sequence_header(&packet.payload) {
                    return self.apply_aac_header(&packet.payload);
                }
                if packet.payload.len() <= 2 || packet.payload[1] == 0 {
                    return Ok(());
                }
                &packet.payload[2..]
            }
            PayloadFormat::Raw => strip_adts(&packet.payload),
        };
        if raw_payload.is_empty() {
            return Ok(());
        }

        let payload_start = self.payload.len() as u64;
        self.payload.extend_from_slice(raw_payload);
        let payload_size = raw_payload.len();
        let raw_pts = rescale_ms(packet.pts.saturating_sub(zero_ms), self.sample_rate);
        let raw_dts = rescale_ms(packet.dts.saturating_sub(zero_ms), self.sample_rate);
        let (pts, dts) = self.timestamps.enforce(raw_pts, raw_dts);
        self.current_segment_start_ms
            .get_or_insert(packet.pts.saturating_sub(zero_ms));
        self.samples.push(BufferedSample {
            pts,
            dts,
            keyframe: true,
            data_offset: payload_start,
            data_size: payload_size,
            default_duration: audio_default_duration(packet, self.sample_rate),
        });
        Ok(())
    }

    fn apply_aac_header(&mut self, payload: &[u8]) -> Result<(), String> {
        let update = self.aac_header_update(payload);
        let changed = update.sample_rate != self.sample_rate
            || update.channels != self.channels
            || update
                .sample_entry
                .as_ref()
                .is_some_and(|entry| entry != &self.sample_entry);
        if changed {
            if !self.samples.is_empty() {
                return Err("AAC config changed with buffered samples; flush first".to_string());
            }
            if update.sample_rate != self.sample_rate {
                if let Some(last_dts) = self.timestamps.last_dts {
                    self.timestamps.last_dts = Some(rescale_timestamp(
                        last_dts,
                        self.sample_rate,
                        update.sample_rate,
                    ));
                }
                self.sample_rate = update.sample_rate;
            }
            self.channels = update.channels;
            if let Some(entry) = update.sample_entry
                && self.sample_entry != entry
            {
                self.sample_entry = entry;
                self.entry_dirty = true;
            }
        }
        Ok(())
    }

    fn aac_header_update(&self, payload: &[u8]) -> AacHeaderUpdate {
        let config = aac_sequence_header_config(payload);
        let sample_rate = config.map_or(self.sample_rate, |config| config.sample_rate.max(1));
        let channels = config.map_or(self.channels, |config| config.channels.max(1));
        AacHeaderUpdate {
            sample_rate,
            channels,
            sample_entry: build_aac_sample_entry_for(sample_rate, channels, Some(payload)),
        }
    }

    fn aac_header_changes_config(&self, packet: &MediaPacket) -> bool {
        if packet.format != PayloadFormat::Flv || !is_flv_aac_sequence_header(&packet.payload) {
            return false;
        }
        let update = self.aac_header_update(&packet.payload);
        update.sample_rate != self.sample_rate
            || update.channels != self.channels
            || update
                .sample_entry
                .as_ref()
                .is_some_and(|entry| entry != &self.sample_entry)
    }

    fn note_codec<S: Fmp4SegmentSink + ?Sized>(&self, store: &S) {
        if let Some(codec) = sample_entry_codec_string(&self.sample_entry) {
            store.note_audio_codec(codec);
        }
    }

    fn build_samples(
        &self,
        offset_base: u64,
        announce_entry: bool,
    ) -> Result<Vec<shiguredo_mp4::mux::Sample>, String> {
        let timescale = self.sample_rate.max(1);
        let sample_entry = announce_entry.then_some(&self.sample_entry);
        build_mux_samples_at(
            &self.samples,
            TrackKind::Audio,
            timescale,
            sample_entry,
            None,
            offset_base,
        )
    }

    fn timeline_base(&self) -> u64 {
        self.samples
            .first()
            .and_then(|sample| u64::try_from(sample.dts).ok())
            .unwrap_or(0)
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.payload.clear();
        self.current_segment_start_ms = None;
    }

    fn current_segment_duration_secs(&self) -> f64 {
        self.current_segment_start_ms
            .zip(self.samples.last())
            .map(|(start_ms, last)| {
                let last_ms = ((last.pts as f64) * 1000.0 / self.sample_rate as f64).round() as i64;
                (last_ms.saturating_sub(start_ms)).max(1) as f64 / 1000.0
            })
            .unwrap_or(1.0)
    }
}

pub(super) struct VideoRenditionState {
    buffer: VideoBuffer,
    muxer: Fmp4SegmentMuxer,
}

impl VideoRenditionState {
    pub(super) fn new(video: &VideoMeta, video_sequence_header: Option<&[u8]>) -> Self {
        Self {
            buffer: VideoBuffer::new(video, video_sequence_header),
            muxer: Fmp4SegmentMuxer::new().expect("fmp4 muxer must construct"),
        }
    }

    pub(super) fn push_packet(&mut self, packet: &MediaPacket, zero_ms: i64) -> Result<(), String> {
        self.buffer.push_packet(packet, zero_ms)
    }

    pub(super) fn flush_segment<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        store: &S,
        index: u64,
        duration_secs: f64,
        next_segment_first_relative_dts_ms: Option<i64>,
    ) -> Result<u64, String> {
        if self.buffer.samples.is_empty() {
            self.buffer.clear();
            return Ok(0);
        }
        let result = (|| {
            self.buffer.note_codec(store);
            let dirty = self.buffer.entry_dirty;
            let base = self.buffer.timeline_base();
            let samples =
                self.buffer
                    .build_samples(next_segment_first_relative_dts_ms, 0, dirty)?;
            let mut metadata = self
                .muxer
                .create_media_segment_metadata(&samples)
                .map_err(|err| err.to_string())?;
            self.buffer.entry_dirty = false;
            patch_tfdt_base_times(&mut metadata, &[base])?;
            let mut segment = metadata;
            segment.extend_from_slice(&self.buffer.payload);
            let init = self
                .muxer
                .init_segment_bytes()
                .map_err(|err| err.to_string())?;
            let bytes = u64::try_from(init.len().saturating_add(segment.len())).unwrap_or(u64::MAX);
            store.publish_video_segment(
                index,
                duration_secs.max(0.001),
                Bytes::from(init),
                Bytes::from(segment),
            );
            Ok(bytes)
        })();
        // Buffers must be cleared on every exit path, not just success: a
        // rewound DTS (or any other build/mux failure) must not leave
        // samples/payload accumulating unbounded for the rest of the stream's
        // lifetime while every subsequent flush keeps failing.
        self.buffer.clear();
        result
    }

    pub(super) fn current_segment_duration_secs(&self) -> f64 {
        self.buffer.current_segment_duration_secs()
    }
}

pub(super) struct AudioRenditionState {
    buffer: AudioBuffer,
    muxer: Fmp4SegmentMuxer,
}

impl AudioRenditionState {
    pub(super) fn new(track: &AudioMeta, audio_sequence_header: Option<&[u8]>) -> Option<Self> {
        Some(Self {
            buffer: AudioBuffer::new(track, audio_sequence_header)?,
            muxer: Fmp4SegmentMuxer::new().expect("fmp4 muxer must construct"),
        })
    }

    pub(super) fn push_packet(&mut self, packet: &MediaPacket, zero_ms: i64) -> Result<(), String> {
        if packet.format == PayloadFormat::Flv && is_flv_aac_sequence_header(&packet.payload) {
            return self.apply_aac_header(&packet.payload);
        }
        self.buffer.push_packet(packet, zero_ms)
    }

    pub(super) fn apply_aac_header(&mut self, payload: &[u8]) -> Result<(), String> {
        let sample_rate = self.buffer.sample_rate;
        self.buffer.apply_aac_header(payload)?;
        if self.buffer.sample_rate != sample_rate {
            self.muxer = Fmp4SegmentMuxer::new().expect("fmp4 muxer must construct");
            self.buffer.entry_dirty = true;
        }
        Ok(())
    }

    pub(super) fn flush_segment<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        store: &S,
        index: u64,
        duration_secs: f64,
    ) -> Result<u64, String> {
        if self.buffer.samples.is_empty() {
            self.buffer.clear();
            return Ok(0);
        }
        let result = (|| {
            self.buffer.note_codec(store);
            let dirty = self.buffer.entry_dirty;
            let base = self.buffer.timeline_base();
            let samples = self.buffer.build_samples(0, dirty)?;
            let mut metadata = self
                .muxer
                .create_media_segment_metadata(&samples)
                .map_err(|err| err.to_string())?;
            self.buffer.entry_dirty = false;
            patch_tfdt_base_times(&mut metadata, &[base])?;
            let mut segment = metadata;
            segment.extend_from_slice(&self.buffer.payload);
            let init = self
                .muxer
                .init_segment_bytes()
                .map_err(|err| err.to_string())?;
            let bytes = u64::try_from(init.len().saturating_add(segment.len())).unwrap_or(u64::MAX);
            store.publish_audio_segment(
                self.buffer.track_index,
                index,
                duration_secs.max(0.001),
                Bytes::from(init),
                Bytes::from(segment),
            );
            Ok(bytes)
        })();
        // See VideoRenditionState::flush_segment: buffers must be cleared on
        // every exit path so a failed flush can't leak memory unbounded.
        self.buffer.clear();
        result
    }

    pub(super) fn current_segment_duration_secs(&self) -> f64 {
        self.buffer.current_segment_duration_secs()
    }

    pub(super) fn has_buffered_samples(&self) -> bool {
        !self.buffer.samples.is_empty()
    }

    pub(super) fn aac_header_changes_config(&self, packet: &MediaPacket) -> bool {
        packet.media_type == MediaType::Audio && self.buffer.aac_header_changes_config(packet)
    }
}

/// One fMP4 segment carrying video and, when the first AAC track has a
/// sample entry, audio in the same `moof`/`mdat` and init segment. HLS PUT
/// egress has one playlist URL and no alternate-audio rendition path, so
/// this is what it publishes to `HlsStore`; preview keeps the split
/// [`VideoRenditionState`]/[`AudioRenditionState`] renditions.
pub(super) struct MuxedRenditionState {
    video: VideoBuffer,
    audio: Option<AudioBuffer>,
    muxer: Fmp4SegmentMuxer,
}

impl MuxedRenditionState {
    pub(super) fn new(
        video: &VideoMeta,
        video_sequence_header: Option<&[u8]>,
        audio: Option<(&AudioMeta, Option<&[u8]>)>,
    ) -> Self {
        Self {
            video: VideoBuffer::new(video, video_sequence_header),
            audio: audio.and_then(|(track, header)| AudioBuffer::new(track, header)),
            muxer: Fmp4SegmentMuxer::new().expect("fmp4 muxer must construct"),
        }
    }

    /// Returns whether the packet belonged to a rendition in this muxer.
    pub(super) fn push_packet(
        &mut self,
        packet: &MediaPacket,
        zero_ms: i64,
    ) -> Result<bool, String> {
        match packet.media_type {
            MediaType::Video => {
                self.video.push_packet(packet, zero_ms)?;
                Ok(true)
            }
            MediaType::Audio => {
                let Some(audio) = self.audio.as_ref() else {
                    return Ok(false);
                };
                if audio.track_index != packet.track_index {
                    return Ok(false);
                }
                if packet.format == PayloadFormat::Flv
                    && is_flv_aac_sequence_header(&packet.payload)
                {
                    return self
                        .apply_aac_header(packet.track_index, &packet.payload)
                        .map(|_| true);
                }
                let Some(audio) = self.audio.as_mut() else {
                    return Ok(false);
                };
                audio.push_packet(packet, zero_ms)?;
                Ok(true)
            }
        }
    }

    pub(super) fn flush_segment<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        store: &S,
        index: u64,
        duration_secs: f64,
        next_segment_first_relative_dts_ms: Option<i64>,
    ) -> Result<u64, String> {
        let has_video = !self.video.samples.is_empty();
        let has_audio = self
            .audio
            .as_ref()
            .is_some_and(|audio| !audio.samples.is_empty());
        if !has_video && !has_audio {
            self.clear();
            return Ok(0);
        }
        let result = (|| {
            let mut samples = Vec::with_capacity(
                self.video.samples.len()
                    + self.audio.as_ref().map_or(0, |audio| audio.samples.len()),
            );
            if has_video {
                self.video.note_codec(store);
                let dirty = self.video.entry_dirty;
                samples.extend(self.video.build_samples(
                    next_segment_first_relative_dts_ms,
                    0,
                    dirty,
                )?);
            }
            let audio_offset = u64::try_from(self.video.payload.len())
                .map_err(|_| "audio payload offset overflow".to_string())?;
            if let Some(audio) = self
                .audio
                .as_ref()
                .filter(|audio| !audio.samples.is_empty())
            {
                audio.note_codec(store);
                samples.extend(audio.build_samples(audio_offset, audio.entry_dirty)?);
            }
            let mut metadata = self
                .muxer
                .create_media_segment_metadata(&samples)
                .map_err(|err| err.to_string())?;
            let mut bases = Vec::with_capacity(2);
            if has_video {
                self.video.entry_dirty = false;
                bases.push(self.video.timeline_base());
            }
            if let Some(audio) = self
                .audio
                .as_mut()
                .filter(|audio| !audio.samples.is_empty())
            {
                audio.entry_dirty = false;
                bases.push(audio.timeline_base());
            }
            patch_tfdt_base_times(&mut metadata, &bases)?;
            let mut segment = metadata;
            segment.extend_from_slice(&self.video.payload);
            if let Some(audio) = self
                .audio
                .as_ref()
                .filter(|audio| !audio.samples.is_empty())
            {
                segment.extend_from_slice(&audio.payload);
            }
            let init = self
                .muxer
                .init_segment_bytes()
                .map_err(|err| err.to_string())?;
            let bytes = u64::try_from(init.len().saturating_add(segment.len())).unwrap_or(u64::MAX);
            store.publish_video_segment(
                index,
                duration_secs.max(0.001),
                Bytes::from(init),
                Bytes::from(segment),
            );
            Ok(bytes)
        })();
        self.clear();
        result
    }

    pub(super) fn apply_aac_header(
        &mut self,
        track_index: u32,
        payload: &[u8],
    ) -> Result<bool, String> {
        let rate_changed = {
            let Some(audio) = self.audio.as_mut() else {
                return Ok(false);
            };
            if audio.track_index != track_index {
                return Ok(false);
            }
            let sample_rate = audio.sample_rate;
            audio.apply_aac_header(payload)?;
            audio.sample_rate != sample_rate
        };
        if rate_changed {
            self.muxer = Fmp4SegmentMuxer::new().expect("fmp4 muxer must construct");
            self.video.entry_dirty = true;
            if let Some(audio) = self.audio.as_mut() {
                audio.entry_dirty = true;
            }
        }
        Ok(true)
    }

    pub(super) fn aac_header_changes_config(&self, packet: &MediaPacket) -> bool {
        packet.media_type == MediaType::Audio
            && self.audio.as_ref().is_some_and(|audio| {
                audio.track_index == packet.track_index && audio.aac_header_changes_config(packet)
            })
    }

    pub(super) fn has_buffered_audio(&self) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|audio| !audio.samples.is_empty())
    }

    pub(super) fn current_segment_duration_secs(&self) -> f64 {
        let video = if self.video.samples.is_empty() {
            0.0
        } else {
            self.video.current_segment_duration_secs()
        };
        let audio = self
            .audio
            .as_ref()
            .filter(|audio| !audio.samples.is_empty())
            .map_or(0.0, AudioBuffer::current_segment_duration_secs);
        let duration = video.max(audio);
        if duration > 0.0 { duration } else { 1.0 }
    }

    fn clear(&mut self) {
        self.video.clear();
        if let Some(audio) = self.audio.as_mut() {
            audio.clear();
        }
    }
}

#[cfg(test)]
mod tests;
