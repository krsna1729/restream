//! In-memory HLS packager for fragmented MP4 renditions.
//!
//! Retention is not the MPEG-TS `HlsStore` algorithm. Each fMP4 rendition
//! keeps `max_segments + PLAYLIST_RETENTION_GRACE_SEGMENTS` (grace is 6) so a
//! player fetching the oldest advertised segment is not racing immediate
//! eviction; playlists advertise only the newest `max_segments`. Target
//! duration starts from the first media segment and is a nondecreasing
//! high-water mark of `duration.ceil()` until clear; eviction does not shrink it.
//!
//! Browser preview uses native fMP4 so we can expose one muxer per HLS
//! rendition (video plus alternate audio playlists). HLS PUT egress uses the
//! same muxers through [`Fmp4SegmentSink`] when the pipeline carries HEVC; the
//! store there is the shared `HlsStore`, so both PUT transports keep reading
//! one store and publication source.
//!
//! The rendition split is also deliberate for the muxer surface we use here:
//! `shiguredo_mp4::mux::Fmp4SegmentMuxer` currently handles one audio track and
//! one video track per muxer. HLS alternate audio already models separate
//! audio-only playlists, so one muxer per rendition keeps the code small and
//! matches the HLS presentation model instead of forcing many audio tracks into
//! one fragmented MP4 stream.

mod aac_config;
mod boxes;
mod codec;
mod rendition;
mod segmenter;
mod store;

pub(crate) use codec::is_flv_aac_sequence_header;
pub(crate) use segmenter::Renditions;
pub(crate) use segmenter::start_hls_fmp4_segmenter;
pub use store::Fmp4HlsStore;

use bytes::Bytes;
use restream_core::metadata::{AudioMeta, VideoMeta};

use super::HlsConfig;

/// Where the fMP4 rendition states publish init and media segments. Preview
/// writes to [`Fmp4HlsStore`]; HLS PUT egress writes to `hls::HlsStore`.
pub(crate) trait Fmp4SegmentSink: Send + Sync {
    fn config(&self) -> HlsConfig;
    fn set_stream_metadata(&self, video: Option<VideoMeta>, audio_tracks: Vec<AudioMeta>);
    fn note_video_codec(&self, codec: String);
    fn note_audio_codec(&self, codec: String);
    fn publish_video_segment(&self, index: u64, duration: f64, init: Bytes, data: Bytes);
    fn publish_audio_segment(
        &self,
        track_index: u32,
        index: u64,
        duration: f64,
        init: Bytes,
        data: Bytes,
    );
}

/// Whether HLS egress packages this video as fragmented MP4 rather than
/// MPEG-TS. H.265 sources publish `hvc1` CMAF; H.264 keeps the existing
/// MPEG-TS upload behavior.
pub(crate) fn video_uses_fmp4(video: &VideoMeta) -> bool {
    codec::PreviewVideoCodec::of(video) == codec::PreviewVideoCodec::H265
}

pub fn parse_fmp4_segment_name(segment: &str) -> Option<u64> {
    segment
        .strip_prefix("seg")
        .and_then(|segment| segment.strip_suffix(".m4s"))
        .and_then(|segment| segment.parse::<u64>().ok())
}

#[cfg(test)]
mod tests;
