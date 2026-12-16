use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio::sync::watch;

use super::HlsConfig;
use restream_core::metadata::{AudioMeta, VideoMeta};

const TARGET_DURATION_SECS: f64 = 6.0;

struct HlsSegment {
    index: u64,
    duration: f64,
    data: Bytes,
}

#[derive(Clone)]
pub struct HlsSegmentSnapshot {
    pub index: u64,
    /// Seconds, as listed in `#EXTINF`.
    pub duration: f64,
    pub data: Bytes,
}

/// The container the store's segments and playlist use. Set by the first
/// published segment; `Ts` is the existing MPEG-TS path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HlsSegmentFormat {
    #[default]
    Ts,
    Fmp4,
}

pub struct HlsStoreSnapshot {
    pub playlist: String,
    pub segments: Vec<HlsSegmentSnapshot>,
    pub format: HlsSegmentFormat,
    /// The fMP4 initialization segment the listed media segments were cut
    /// against; `None` for MPEG-TS.
    pub init_segment: Option<Bytes>,
}

/// The playlist and segments as of the latest publish; `None` while empty.
pub type HlsPublished = Option<Arc<HlsStoreSnapshot>>;

pub struct HlsStore {
    inner: Mutex<HlsStoreInner>,
    config: HlsConfig,
    /// Rebuilt once per publish (segment push or clear) and shared by every
    /// reader, so N uploaders cost one playlist render and wake on publish
    /// instead of polling.
    published: watch::Sender<HlsPublished>,
    /// Woken on every publish, on the publishing thread: the HLS PUT fabric's
    /// shards (the same producer-side wake the media rings give the other
    /// fabrics).
    publish_subscribers: Arc<restream_sync::PublishSubscribers>,
}

struct HlsStoreInner {
    segments: VecDeque<HlsSegment>,
    next_index: u64,
    target_duration: f64,
    format: Option<HlsSegmentFormat>,
    init_segment: Option<Bytes>,
    discontinuity_sequence: u64,
    video: Option<VideoMeta>,
    audio_tracks: Vec<AudioMeta>,
    variant_segments: HashMap<(u64, HlsSegmentVariant), Bytes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlsSegmentVariant {
    Video,
    Audio(u32),
}

impl Default for HlsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl HlsStore {
    pub fn new() -> Self {
        Self::with_config(HlsConfig::default())
    }

    pub fn with_config(config: HlsConfig) -> Self {
        Self {
            inner: Mutex::new(HlsStoreInner {
                segments: VecDeque::new(),
                next_index: 0,
                target_duration: TARGET_DURATION_SECS,
                format: None,
                init_segment: None,
                discontinuity_sequence: 0,
                video: None,
                audio_tracks: Vec::new(),
                variant_segments: HashMap::new(),
            }),
            config,
            published: watch::Sender::new(None),
            publish_subscribers: Arc::new(restream_sync::PublishSubscribers::new()),
        }
    }

    pub(crate) fn publication_subscribers(&self) -> Arc<restream_sync::PublishSubscribers> {
        Arc::clone(&self.publish_subscribers)
    }

    pub fn config(&self) -> HlsConfig {
        self.config
    }

    pub fn clear(&self) {
        let mut inner = restream_sync::lock::lock(&self.inner);
        inner.segments.clear();
        inner.next_index = 0;
        inner.target_duration = TARGET_DURATION_SECS;
        inner.format = None;
        inner.init_segment = None;
        inner.discontinuity_sequence = 0;
        inner.variant_segments.clear();
        self.published.send_replace(None);
        drop(inner);
        self.publish_subscribers.wake_all();
    }

    pub fn push_segment(&self, duration: f64, data: Bytes) {
        self.publish_segment(duration, data, None, HlsSegmentFormat::Ts);
    }

    /// Publish an fMP4 media segment together with the initialization
    /// segment it was cut against, so a reader never sees the media segment
    /// without its init.
    pub fn publish_fmp4_segment(&self, duration: f64, init: Bytes, data: Bytes) {
        self.publish_segment(duration, data, Some(init), HlsSegmentFormat::Fmp4);
    }

    fn publish_segment(
        &self,
        duration: f64,
        data: Bytes,
        init: Option<Bytes>,
        format: HlsSegmentFormat,
    ) {
        let mut inner = restream_sync::lock::lock(&self.inner);
        if !push_locked(&mut inner, self.config, duration, data, init, format) {
            return;
        }
        let snapshot = build_snapshot(&inner).map(Arc::new);
        self.published.send_replace(snapshot);
        drop(inner);
        self.publish_subscribers.wake_all();
    }

    /// Wakes on every publish. The current value is marked unseen, so a new
    /// reader handles the segments already in the store first.
    pub fn subscribe(&self) -> watch::Receiver<HlsPublished> {
        let mut receiver = self.published.subscribe();
        receiver.mark_changed();
        receiver
    }

    pub fn get_playlist(&self) -> Option<String> {
        let inner = restream_sync::lock::lock(&self.inner);
        let format = inner.format.unwrap_or_default();
        render_playlist(&inner, format, "init.mp4", |index| match format {
            HlsSegmentFormat::Ts => format!("seg{index}.ts"),
            HlsSegmentFormat::Fmp4 => format!("seg{index}.m4s"),
        })
    }

    pub fn get_playlist_with_segment_uri<F>(&self, mut segment_uri: F) -> Option<String>
    where
        F: FnMut(u64) -> String,
    {
        let inner = restream_sync::lock::lock(&self.inner);
        render_playlist(
            &inner,
            inner.format.unwrap_or_default(),
            "init.mp4",
            &mut segment_uri,
        )
    }

    pub fn get_segment(&self, index: u64) -> Option<Bytes> {
        let inner = restream_sync::lock::lock(&self.inner);
        inner
            .segments
            .iter()
            .find(|s| s.index == index)
            .map(|s| s.data.clone())
    }

    pub fn get_init_segment(&self) -> Option<Bytes> {
        restream_sync::lock::lock(&self.inner).init_segment.clone()
    }

    pub fn set_stream_metadata(&self, video: Option<VideoMeta>, audio_tracks: Vec<AudioMeta>) {
        let mut inner = restream_sync::lock::lock(&self.inner);
        inner.video = video;
        inner.audio_tracks = audio_tracks;
    }

    pub fn stream_metadata(&self) -> (Option<VideoMeta>, Vec<AudioMeta>) {
        let inner = restream_sync::lock::lock(&self.inner);
        (inner.video.clone(), inner.audio_tracks.clone())
    }

    pub fn get_variant_segment(&self, index: u64, variant: HlsSegmentVariant) -> Option<Bytes> {
        let inner = restream_sync::lock::lock(&self.inner);
        inner.variant_segments.get(&(index, variant)).cloned()
    }

    pub fn put_variant_segment(&self, index: u64, variant: HlsSegmentVariant, data: Bytes) {
        let mut inner = restream_sync::lock::lock(&self.inner);
        if inner.segments.iter().any(|segment| segment.index == index) {
            inner.variant_segments.insert((index, variant), data);
        }
    }

    pub fn snapshot(&self) -> HlsPublished {
        self.published.borrow().clone()
    }
}

fn push_locked(
    inner: &mut HlsStoreInner,
    config: HlsConfig,
    duration: f64,
    data: Bytes,
    init: Option<Bytes>,
    format: HlsSegmentFormat,
) -> bool {
    match inner.format {
        None => {}
        Some(current) if current == format => {}
        Some(_) => return false,
    }
    let init = match format {
        HlsSegmentFormat::Ts => None,
        HlsSegmentFormat::Fmp4 => {
            let Some(init) = init else {
                return false;
            };
            if inner.init_segment.as_ref() != Some(&init) {
                // Segments cut against the previous init cannot share a
                // playlist map with the new one. Clearing them raises the
                // playlist's discontinuity sequence so players do not join
                // the new timeline to the old one.
                if inner.init_segment.is_some() {
                    inner.discontinuity_sequence = inner.discontinuity_sequence.saturating_add(1);
                }
                inner.segments.clear();
                inner.variant_segments.clear();
            }
            Some(init)
        }
    };
    inner.format = Some(format);
    inner.init_segment = init;
    let index = inner.next_index;
    inner.next_index += 1;
    if duration > inner.target_duration {
        inner.target_duration = duration.ceil();
    }
    inner.segments.push_back(HlsSegment {
        index,
        duration,
        data,
    });
    while inner.segments.len() > config.max_segments {
        if let Some(segment) = inner.segments.pop_front() {
            inner
                .variant_segments
                .retain(|(segment_index, _), _| *segment_index != segment.index);
        }
    }
    true
}

fn render_playlist<F>(
    inner: &HlsStoreInner,
    format: HlsSegmentFormat,
    init_uri: &str,
    mut segment_uri: F,
) -> Option<String>
where
    F: FnMut(u64) -> String,
{
    if inner.segments.is_empty() {
        return None;
    }
    let first_seq = inner.segments.front().map(|s| s.index).unwrap_or(0);
    let target_dur = inner.target_duration.ceil() as u64;
    let mut m3u8 = match format {
        HlsSegmentFormat::Ts => format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target_dur}\n#EXT-X-MEDIA-SEQUENCE:{first_seq}\n"
        ),
        HlsSegmentFormat::Fmp4 => format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{target_dur}\n#EXT-X-MEDIA-SEQUENCE:{first_seq}\n"
        ),
    };
    if inner.discontinuity_sequence > 0 {
        m3u8.push_str(&format!(
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            inner.discontinuity_sequence
        ));
    }
    if format == HlsSegmentFormat::Fmp4 {
        m3u8.push_str(&format!("#EXT-X-MAP:URI=\"{init_uri}\"\n"));
    }
    for seg in &inner.segments {
        let uri = segment_uri(seg.index);
        m3u8.push_str(&format!("#EXTINF:{:.3},\n{}\n", seg.duration, uri));
    }
    Some(m3u8)
}

fn build_snapshot(inner: &HlsStoreInner) -> Option<HlsStoreSnapshot> {
    if inner.segments.is_empty() {
        return None;
    }
    let format = inner.format.unwrap_or_default();
    let playlist = render_playlist(inner, format, "init.mp4", |index| match format {
        HlsSegmentFormat::Ts => format!("seg{index}.ts"),
        HlsSegmentFormat::Fmp4 => format!("seg{index}.m4s"),
    })?;
    let mut segments = Vec::with_capacity(inner.segments.len());
    for seg in &inner.segments {
        segments.push(HlsSegmentSnapshot {
            index: seg.index,
            duration: seg.duration,
            data: seg.data.clone(),
        });
    }
    Some(HlsStoreSnapshot {
        playlist,
        segments,
        format,
        init_segment: inner.init_segment.clone(),
    })
}

impl super::fmp4::Fmp4SegmentSink for HlsStore {
    fn config(&self) -> HlsConfig {
        HlsStore::config(self)
    }

    fn set_stream_metadata(&self, video: Option<VideoMeta>, audio_tracks: Vec<AudioMeta>) {
        HlsStore::set_stream_metadata(self, video, audio_tracks);
    }

    fn note_video_codec(&self, _codec: String) {}

    fn note_audio_codec(&self, _codec: String) {}

    fn publish_video_segment(&self, _index: u64, duration: f64, init: Bytes, data: Bytes) {
        self.publish_fmp4_segment(duration, init, data);
    }

    fn publish_audio_segment(
        &self,
        _track_index: u32,
        _index: u64,
        _duration: f64,
        _init: Bytes,
        _data: Bytes,
    ) {
    }
}
