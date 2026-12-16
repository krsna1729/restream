use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::super::{HlsSegmenterContext, HlsSegmenterStart};
use super::Fmp4SegmentSink;
use super::rendition::{AudioRenditionState, MuxedRenditionState, VideoRenditionState};
use super::store::Fmp4HlsStore;
use crate::ingest_registry::IngestRegistry;
use crate::stage_lifecycle::StageLifecycle;
use crate::stage_metrics::StageMetrics;
use restream_core::metadata::{AudioMeta, VideoMeta};
use restream_core::{MediaPacket, MediaType};
use restream_domain::domain::stage::{StageKey, StageKind};
use restream_sync::{MEDIA_PULL_BURST_PACKETS, Reader, RingBuffer};

pub(crate) async fn start_hls_fmp4_segmenter(
    pipeline_id: String,
    store: Arc<Fmp4HlsStore>,
    ring_buffer: Arc<RingBuffer>,
    context: HlsSegmenterContext,
    cancel_token: CancellationToken,
    start: HlsSegmenterStart,
) {
    start_hls_fmp4_segmenter_with_store(
        pipeline_id,
        store,
        ring_buffer,
        context,
        cancel_token,
        start,
    )
    .await;
}

pub(crate) async fn start_hls_fmp4_segmenter_with_store<S>(
    pipeline_id: String,
    store: Arc<S>,
    ring_buffer: Arc<RingBuffer>,
    context: HlsSegmenterContext,
    cancel_token: CancellationToken,
    start: HlsSegmenterStart,
) where
    S: Fmp4SegmentSink + 'static,
{
    let hls_stage_key = start
        .planned_stage_key
        .clone()
        .unwrap_or_else(|| StageKey::new(pipeline_id.as_str(), StageKind::hls()));
    let stage = hls_stage_key.to_string();
    let (lifecycle, metrics) = context
        .stages
        .get_or_create_non_ring_stage_runtime(
            hls_stage_key,
            crate::stage_lifecycle::StagePhase::Registered,
            crate::stage_lifecycle::StageBackendKind::HlsSegmenter,
            cancel_token.clone(),
        )
        .await;
    let result = crate::executor::run_with_class(
        crate::executor::MediaService {
            class: crate::executor::MediaServiceClass::HlsFmp4,
            pipeline_id: pipeline_id.clone(),
            stage,
        },
        cancel_token.clone(),
        run_hls_fmp4_segmenter(
            pipeline_id,
            store,
            ring_buffer,
            context,
            cancel_token.clone(),
            start,
            (lifecycle.clone(), metrics),
        ),
    )
    .await;
    if let Err(error) = result {
        // Report only to the submitted generation, never a replacement.
        lifecycle.record_error(error);
    }
}

async fn run_hls_fmp4_segmenter<S>(
    pipeline_id: String,
    store: Arc<S>,
    ring_buffer: Arc<RingBuffer>,
    context: HlsSegmenterContext,
    cancel_token: CancellationToken,
    start: HlsSegmenterStart,
    stage: (Arc<StageLifecycle>, Arc<StageMetrics>),
) where
    S: Fmp4SegmentSink + 'static,
{
    let HlsSegmenterContext {
        ingests,
        stages,
        events,
    } = context;
    let hls_stage_key = start
        .planned_stage_key
        .unwrap_or_else(|| StageKey::new(pipeline_id.as_str(), StageKind::hls()));
    let (lifecycle, metrics) = stage;
    let _lifecycle_guard = crate::stage_lifecycle::StageLifecycleGuard::new(lifecycle.clone());
    lifecycle.transition(crate::stage_lifecycle::StagePhase::BackendSpawned {
        backend: crate::stage_lifecycle::StageBackendKind::HlsSegmenter,
        pid: None,
    });
    events.emit(crate::events::EventKind::StageRegistered {
        pipeline_id: pipeline_id.clone(),
        encoding: "hls".to_string(),
    });

    let mut reader = Reader::new(format!("hls-fmp4:{pipeline_id}"), ring_buffer.clone());
    let mut packets = Vec::with_capacity(MEDIA_PULL_BURST_PACKETS);
    let (video_sequence_header, audio_sequence_header) =
        resolve_hls_sequence_headers(&ingests, &pipeline_id).await;
    let min_segment_ms = (store.config().min_segment_secs * 1000.0).round() as i64;
    let mut renditions = None;

    'segmenter: loop {
        tokio::select! {
            _ = cancel_token.cancelled() => break,
            _ = reader.wait_for_data() => {
                loop {
                    if cancel_token.is_cancelled() {
                        break 'segmenter;
                    }
                    packets.clear();
                    if matches!(reader.pull_burst(&mut packets, MEDIA_PULL_BURST_PACKETS), Ok(0) | Err(_)) {
                        break;
                    }
                    for packet in &packets {
                        metrics.record_in(packet.payload.len() as u64);
                        if renditions.is_none() {
                            let Some((video, audio)) = resolve_hls_preview_metadata(
                                &ingests,
                                &ring_buffer,
                                &cancel_token,
                                &pipeline_id,
                                start.video_meta_override.clone(),
                            ).await else {
                                break 'segmenter;
                            };
                            renditions = Some(Renditions::new(
                                video,
                                video_sequence_header.as_deref(),
                                audio,
                                audio_sequence_header.as_deref(),
                                &pipeline_id,
                                store.as_ref(),
                            ));
                        }
                        let t0 = Instant::now();
                        let pushed = renditions
                            .as_mut()
                            .is_some_and(|state| state.push(
                                packet,
                                store.as_ref(),
                                &pipeline_id,
                                min_segment_ms,
                            ));
                        if pushed {
                            metrics.record_processing(t0.elapsed().as_micros() as u64);
                        }
                        if let Some(state) = renditions.as_mut() {
                            let bytes = state.take_output_bytes();
                            if bytes > 0 {
                                metrics.record_out(bytes);
                            }
                        }
                    }
                    tokio::task::yield_now().await;
                }
            }
        }
    }

    // Cancellation during the metadata wait leaves no renditions to flush.
    if let Some(state) = renditions.as_mut() {
        let t0 = Instant::now();
        state.flush_final(store.as_ref(), &pipeline_id);
        metrics.record_processing(t0.elapsed().as_micros() as u64);
        let bytes = state.take_output_bytes();
        if bytes > 0 {
            metrics.record_out(bytes);
        }
    }

    stages
        .remove_stage_runtime_if_current(&hls_stage_key, &lifecycle)
        .await;
    events.emit(crate::events::EventKind::StageStopped {
        pipeline_id,
        encoding: "hls".to_string(),
    });
}

struct SegmentClock {
    zero_dts_ms: i64,
    start_pts_ms: i64,
}

enum RenditionMode {
    /// Preview: video and each alternate audio rendition have their own muxer
    /// and playlist.
    Split {
        video: Box<VideoRenditionState>,
        audio: HashMap<u32, AudioRenditionState>,
    },
    /// HLS PUT egress: one playlist, so video and the first AAC track share
    /// one fMP4 muxer and segment.
    Muxed(Box<MuxedRenditionState>),
}

pub(crate) struct Renditions {
    mode: RenditionMode,
    segment_index: u64,
    clock: Option<SegmentClock>,
    pending_audio_configs: HashMap<u32, Bytes>,
    output_bytes: u64,
}

impl Renditions {
    pub(crate) fn new<S: Fmp4SegmentSink + ?Sized>(
        video: VideoMeta,
        video_sequence_header: Option<&[u8]>,
        audio_tracks: Vec<AudioMeta>,
        audio_sequence_header: Option<&[u8]>,
        pipeline_id: &str,
        store: &S,
    ) -> Self {
        let (audio, advertised) =
            bind_preview_audio_tracks(audio_tracks, audio_sequence_header, pipeline_id);
        store.set_stream_metadata(Some(video.clone()), advertised);
        Self {
            mode: RenditionMode::Split {
                video: Box::new(VideoRenditionState::new(&video, video_sequence_header)),
                audio,
            },
            segment_index: 0,
            clock: None,
            pending_audio_configs: HashMap::new(),
            output_bytes: 0,
        }
    }

    pub(crate) fn new_muxed<S: Fmp4SegmentSink + ?Sized>(
        video: VideoMeta,
        video_sequence_header: Option<&[u8]>,
        audio_tracks: Vec<AudioMeta>,
        audio_sequence_header: Option<&[u8]>,
        store: &S,
    ) -> Self {
        let selected_audio = audio_tracks
            .into_iter()
            .find(|track| track.codec.eq_ignore_ascii_case("aac"));
        let advertised: Vec<AudioMeta> = selected_audio.iter().cloned().collect();
        store.set_stream_metadata(Some(video.clone()), advertised);
        let audio = selected_audio
            .as_ref()
            .map(|track| (track, audio_sequence_header));
        Self {
            mode: RenditionMode::Muxed(Box::new(MuxedRenditionState::new(
                &video,
                video_sequence_header,
                audio,
            ))),
            segment_index: 0,
            clock: None,
            pending_audio_configs: HashMap::new(),
            output_bytes: 0,
        }
    }

    /// Bytes written to the store since the last call (init plus media for
    /// every published segment).
    pub(crate) fn take_output_bytes(&mut self) -> u64 {
        std::mem::take(&mut self.output_bytes)
    }

    /// Returns whether the packet reached a rendition, including mux errors.
    pub(crate) fn push<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        packet: &MediaPacket,
        store: &S,
        pipeline_id: &str,
        min_segment_ms: i64,
    ) -> bool {
        let Some(zero_dts_ms) =
            self.accept_packet_clock(packet, store, pipeline_id, min_segment_ms)
        else {
            return false;
        };
        if self.defer_audio_packet(packet) {
            return false;
        }
        self.push_to_rendition(packet, zero_dts_ms, pipeline_id)
    }

    fn accept_packet_clock<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        packet: &MediaPacket,
        store: &S,
        pipeline_id: &str,
        min_segment_ms: i64,
    ) -> Option<i64> {
        let is_video_keyframe = packet.media_type == MediaType::Video && packet.is_keyframe;
        let should_cut = if self.clock.is_none() {
            if !is_video_keyframe {
                return None;
            }
            self.clock = Some(SegmentClock {
                zero_dts_ms: packet.dts,
                start_pts_ms: packet.pts,
            });
            false
        } else {
            is_video_keyframe
        };
        let clock = self.clock.as_ref()?;
        if packet.dts < clock.zero_dts_ms {
            return None;
        }
        let zero_dts_ms = clock.zero_dts_ms;
        if should_cut {
            self.cut_at_keyframe(packet, store, pipeline_id, min_segment_ms);
        }
        Some(zero_dts_ms)
    }

    fn defer_audio_packet(&mut self, packet: &MediaPacket) -> bool {
        if packet.media_type != MediaType::Audio {
            return false;
        }
        let changes_config = self.audio_config_changes(packet);
        if self.pending_audio_configs.contains_key(&packet.track_index) {
            if changes_config {
                self.record_pending_audio_config(packet);
            }
            return true;
        }
        if changes_config && self.has_buffered_audio(packet.track_index) {
            self.record_pending_audio_config(packet);
            return true;
        }
        false
    }

    fn record_pending_audio_config(&mut self, packet: &MediaPacket) {
        self.pending_audio_configs
            .insert(packet.track_index, packet.payload.clone());
    }

    fn audio_config_changes(&self, packet: &MediaPacket) -> bool {
        match &self.mode {
            RenditionMode::Split { audio, .. } => audio
                .get(&packet.track_index)
                .is_some_and(|state| state.aac_header_changes_config(packet)),
            RenditionMode::Muxed(state) => state.aac_header_changes_config(packet),
        }
    }

    fn has_buffered_audio(&self, track_index: u32) -> bool {
        match &self.mode {
            RenditionMode::Split { audio, .. } => audio
                .get(&track_index)
                .is_some_and(AudioRenditionState::has_buffered_samples),
            RenditionMode::Muxed(state) => state.has_buffered_audio(),
        }
    }

    fn apply_pending_audio_configs(&mut self, pipeline_id: &str) {
        let mut pending: Vec<(u32, Bytes)> = self.pending_audio_configs.drain().collect();
        pending.sort_by_key(|(track_index, _)| *track_index);
        for (track_index, payload) in pending {
            let result = match &mut self.mode {
                RenditionMode::Split { audio, .. } => audio
                    .get_mut(&track_index)
                    .map_or(Ok(()), |state| state.apply_aac_header(&payload)),
                RenditionMode::Muxed(state) => {
                    state.apply_aac_header(track_index, &payload).map(|_| ())
                }
            };
            if let Err(err) = result {
                warn!(
                    pipeline_id,
                    track_index, %err, "failed to apply deferred AAC config"
                );
            }
        }
    }

    fn push_to_rendition(
        &mut self,
        packet: &MediaPacket,
        zero_dts_ms: i64,
        pipeline_id: &str,
    ) -> bool {
        match &mut self.mode {
            RenditionMode::Split { video, audio } => {
                push_split_rendition(video.as_mut(), audio, packet, zero_dts_ms, pipeline_id)
            }
            RenditionMode::Muxed(state) => {
                push_muxed_rendition(state.as_mut(), packet, zero_dts_ms, pipeline_id)
            }
        }
    }

    fn cut_at_keyframe<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        packet: &MediaPacket,
        store: &S,
        pipeline_id: &str,
        min_segment_ms: i64,
    ) {
        let Some(clock) = self.clock.as_ref() else {
            return;
        };
        if packet.pts - clock.start_pts_ms < min_segment_ms {
            return;
        }
        let duration = segment_duration_secs(clock.start_pts_ms, packet.pts);
        let end = relative_to_hls_zero_ms(packet.dts, clock.zero_dts_ms);
        self.flush_cut_segment(store, pipeline_id, duration, end);
        self.segment_index += 1;
        if let Some(clock) = self.clock.as_mut() {
            clock.start_pts_ms = packet.pts;
        }
        self.apply_pending_audio_configs(pipeline_id);
    }

    fn flush_cut_segment<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        store: &S,
        pipeline_id: &str,
        duration: f64,
        end: i64,
    ) {
        let cut = CutFlush {
            store,
            pipeline_id,
            segment_index: self.segment_index,
            duration,
            end,
        };
        let flushed = match &mut self.mode {
            RenditionMode::Split { video, audio } => flush_split_cut(video.as_mut(), audio, &cut),
            RenditionMode::Muxed(state) => flush_muxed_cut(state.as_mut(), &cut),
        };
        self.output_bytes = self.output_bytes.saturating_add(flushed);
    }

    pub(crate) fn flush_final<S: Fmp4SegmentSink + ?Sized>(
        &mut self,
        store: &S,
        pipeline_id: &str,
    ) {
        let segment_index = self.segment_index;
        let output_bytes = &mut self.output_bytes;
        match &mut self.mode {
            RenditionMode::Split { video, audio } => {
                flush_split_final(
                    video.as_mut(),
                    audio,
                    store,
                    pipeline_id,
                    segment_index,
                    output_bytes,
                );
            }
            RenditionMode::Muxed(state) => {
                flush_muxed_final(
                    state.as_mut(),
                    store,
                    pipeline_id,
                    segment_index,
                    output_bytes,
                );
            }
        }
    }
}

fn push_split_rendition(
    video: &mut VideoRenditionState,
    audio: &mut HashMap<u32, AudioRenditionState>,
    packet: &MediaPacket,
    zero_dts_ms: i64,
    pipeline_id: &str,
) -> bool {
    match packet.media_type {
        MediaType::Video => {
            if let Err(err) = video.push_packet(packet, zero_dts_ms) {
                warn!(pipeline_id, %err, "dropping video packet from fmp4");
            }
            true
        }
        MediaType::Audio => {
            let Some(state) = audio.get_mut(&packet.track_index) else {
                return false;
            };
            if let Err(err) = state.push_packet(packet, zero_dts_ms) {
                warn!(pipeline_id, track_index = packet.track_index, %err, "dropping audio packet from fmp4");
            }
            true
        }
    }
}

fn push_muxed_rendition(
    state: &mut MuxedRenditionState,
    packet: &MediaPacket,
    zero_dts_ms: i64,
    pipeline_id: &str,
) -> bool {
    match state.push_packet(packet, zero_dts_ms) {
        Ok(reached) => reached,
        Err(err) => {
            warn!(
                pipeline_id,
                media_type = ?packet.media_type,
                track_index = packet.track_index,
                %err,
                "dropping packet from muxed fmp4"
            );
            true
        }
    }
}

struct CutFlush<'a, S: ?Sized> {
    store: &'a S,
    pipeline_id: &'a str,
    segment_index: u64,
    duration: f64,
    end: i64,
}

fn flush_split_cut<S: Fmp4SegmentSink + ?Sized>(
    video: &mut VideoRenditionState,
    audio: &mut HashMap<u32, AudioRenditionState>,
    cut: &CutFlush<'_, S>,
) -> u64 {
    let mut flushed = 0u64;
    match video.flush_segment(cut.store, cut.segment_index, cut.duration, Some(cut.end)) {
        Ok(bytes) => flushed = flushed.saturating_add(bytes),
        Err(err) => warn!(cut.pipeline_id, %err, "failed to flush video fmp4 segment"),
    }
    for state in audio.values_mut() {
        match state.flush_segment(cut.store, cut.segment_index, cut.duration) {
            Ok(bytes) => flushed = flushed.saturating_add(bytes),
            Err(err) => warn!(cut.pipeline_id, %err, "failed to flush audio fmp4 segment"),
        }
    }
    flushed
}

fn flush_muxed_cut<S: Fmp4SegmentSink + ?Sized>(
    state: &mut MuxedRenditionState,
    cut: &CutFlush<'_, S>,
) -> u64 {
    match state.flush_segment(cut.store, cut.segment_index, cut.duration, Some(cut.end)) {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(cut.pipeline_id, %err, "failed to flush muxed fmp4 segment");
            0
        }
    }
}

fn flush_split_final<S: Fmp4SegmentSink + ?Sized>(
    video: &mut VideoRenditionState,
    audio: &mut HashMap<u32, AudioRenditionState>,
    store: &S,
    pipeline_id: &str,
    segment_index: u64,
    output_bytes: &mut u64,
) {
    match video.flush_segment(
        store,
        segment_index,
        video.current_segment_duration_secs(),
        None,
    ) {
        Ok(bytes) => *output_bytes = output_bytes.saturating_add(bytes),
        Err(err) => warn!(pipeline_id, %err, "failed to flush final video fmp4 segment"),
    }
    for state in audio.values_mut() {
        match state.flush_segment(store, segment_index, state.current_segment_duration_secs()) {
            Ok(bytes) => *output_bytes = output_bytes.saturating_add(bytes),
            Err(err) => warn!(pipeline_id, %err, "failed to flush final audio fmp4 segment"),
        }
    }
}

fn flush_muxed_final<S: Fmp4SegmentSink + ?Sized>(
    state: &mut MuxedRenditionState,
    store: &S,
    pipeline_id: &str,
    segment_index: u64,
    output_bytes: &mut u64,
) {
    match state.flush_segment(
        store,
        segment_index,
        state.current_segment_duration_secs(),
        None,
    ) {
        Ok(bytes) => *output_bytes = output_bytes.saturating_add(bytes),
        Err(err) => warn!(pipeline_id, %err, "failed to flush final muxed fmp4 segment"),
    }
}

fn bind_preview_audio_tracks(
    audio_tracks: Vec<AudioMeta>,
    audio_sequence_header: Option<&[u8]>,
    pipeline_id: &str,
) -> (HashMap<u32, AudioRenditionState>, Vec<AudioMeta>) {
    let mut audio_states = HashMap::new();
    let mut advertised = Vec::new();
    for track in audio_tracks {
        if !track.codec.eq_ignore_ascii_case("aac") {
            continue;
        }
        match AudioRenditionState::new(&track, audio_sequence_header) {
            Some(state) => {
                audio_states.insert(track.track_index, state);
                advertised.push(track);
            }
            None => {
                warn!(
                    pipeline_id = %pipeline_id,
                    track_index = track.track_index,
                    "dropping HLS preview audio track; no mp4a sample entry"
                );
            }
        }
    }
    (audio_states, advertised)
}

async fn resolve_hls_preview_metadata(
    ingests: &IngestRegistry,
    ring_buffer: &Arc<RingBuffer>,
    cancel_token: &CancellationToken,
    pipeline_id: &str,
    preview_video_meta: Option<VideoMeta>,
) -> Option<(VideoMeta, Vec<AudioMeta>)> {
    let pipeline_id = crate::preview_ids::preview_pipeline(pipeline_id).0;
    loop {
        if cancel_token.is_cancelled() {
            return None;
        }
        if let Some(tracks) = ring_buffer
            .audio_tracks()
            .filter(|tracks| !tracks.is_empty())
        {
            let video = if let Some(video) = preview_video_meta.clone() {
                Some(video)
            } else {
                ingests
                    .with_active_ingest(pipeline_id, |ingest| ingest.metadata().video)
                    .await
                    .flatten()
            };
            if let Some(video) = video {
                return Some((video, tracks.to_vec()));
            }
        }
        let result = ingests
            .with_active_ingest(pipeline_id, |ingest| {
                let metadata = ingest.metadata();
                let video = preview_video_meta.clone().or(metadata.video)?;
                let lock = restream_sync::lock::lock(&ingest.audio_tracks);
                let tracks = if lock.is_empty() {
                    metadata
                        .audio
                        .clone()
                        .map(|audio| vec![audio])
                        .unwrap_or_default()
                } else {
                    lock.as_ref().clone()
                };
                Some((video, tracks))
            })
            .await
            .flatten();
        if let Some(result) = result {
            return Some(result);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

pub(super) const fn relative_to_hls_zero_ms(timestamp_ms: i64, zero_ms: i64) -> i64 {
    timestamp_ms.saturating_sub(zero_ms)
}

pub(super) async fn resolve_hls_sequence_headers(
    ingests: &IngestRegistry,
    pipeline_id: &str,
) -> (Option<Bytes>, Option<Bytes>) {
    if let Some(input_id) = crate::preview_ids::input_id_from_hls_preview_resource_id(pipeline_id) {
        ingests.get_input_sequence_headers(input_id).await
    } else {
        ingests
            .get_sequence_headers(crate::preview_ids::preview_pipeline(pipeline_id).0)
            .await
    }
}

fn segment_duration_secs(start_pts_ms: i64, end_pts_ms: i64) -> f64 {
    end_pts_ms.saturating_sub(start_pts_ms).max(1) as f64 / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use restream_core::metadata::AudioMeta;

    fn aac_track(track_index: u32) -> AudioMeta {
        AudioMeta {
            codec: "aac".to_string(),
            sample_rate: 48_000,
            channels: 2,
            channel_layout: None,
            track_index,
            pid: None,
            language: None,
            title: None,
            profile: None,
        }
    }

    fn opus_track(track_index: u32) -> AudioMeta {
        AudioMeta {
            codec: "opus".to_string(),
            sample_rate: 48_000,
            channels: 2,
            channel_layout: None,
            track_index,
            pid: None,
            language: None,
            title: None,
            profile: None,
        }
    }

    #[test]
    fn bind_preview_audio_tracks_advertises_only_bound_aac() {
        let (states, advertised) = bind_preview_audio_tracks(
            vec![opus_track(1), aac_track(2)],
            None,
            "pipe-preview-audio",
        );
        assert_eq!(advertised.len(), 1);
        assert_eq!(advertised[0].track_index, 2);
        assert!(states.contains_key(&2));
        assert!(!states.contains_key(&1));
    }
}
