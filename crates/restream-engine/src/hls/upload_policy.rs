//! What an HLS PUT output uploads, in what order, and what it does on each
//! response. Pure: no I/O, no clock, no channel. Each transport (the Reqwest
//! uploader on Tokio, the egress-shard backend) feeds it publishes, results
//! and the current time, and performs the request it returns, so every
//! transport follows the same ingest rules:
//!
//! - Output-local numbering from 0 (YouTube: the first Media Playlist starts
//!   at sequence 0), names `{session}-{n}.ts` (MPEG-TS) or `{session}-{n}.m4s`
//!   with a per-attempt session token, so names never repeat across restarts
//!   (YouTube, Akamai). fMP4 uploads `{session}-init.mp4` first and lists it
//!   in `EXT-X-MAP` with `EXT-X-VERSION:7`; TS keeps `EXT-X-VERSION:3`.
//! - A late-starting output begins at the newest segment, not the store's
//!   backlog.
//! - Segment first, then a playlist of acknowledged segments only, once per
//!   segment (YouTube, Akamai), so no listed segment is ever outstanding
//!   (YouTube allows at most five).
//! - 2xx acknowledges. 400/401/403/404/405 and other client errors stop the
//!   output (Akamai: do not retry; YouTube 401: expired `cid`). 5xx, 408,
//!   425, 429 and transport failures back off exponentially; a segment is
//!   retried for one segment duration, then dropped (Akamai), and the
//!   playlist window restarts after the gap; the playlist is retried without
//!   limit, always as its newest version.
//! - An intentional stop sends one final playlist with `EXT-X-ENDLIST`
//!   (Akamai).
//!
//! Both transports also take the per-attempt session token
//! (`upload_session_token`, random) and segment URLs (`derive_hls_upload_url`)
//! from here, so they name and address objects the same way.
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::Url;

use super::{HlsSegmentFormat, HlsStoreSnapshot};

mod delivery;
use delivery::SegmentDelivery;

pub(crate) const HLS_PLAYLIST_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";
pub(crate) const HLS_SEGMENT_CONTENT_TYPE: &str = "video/mp2t";
pub(crate) const HLS_FMP4_INIT_CONTENT_TYPE: &str = "video/mp4";
pub(crate) const HLS_FMP4_SEGMENT_CONTENT_TYPE: &str = "video/iso.segment";

/// Acknowledged segments each playlist lists (YouTube's example lists 3).
const PLAYLIST_WINDOW: usize = 3;
/// Segments an output may hold before sending them; past this the oldest
/// is dropped. Bounds the memory one failing destination can pin (a
/// playlist that keeps failing blocks every segment behind it) to a few
/// segments, as YouTube bounds outstanding segments to five.
pub(crate) const MAX_PENDING_SEGMENTS: usize = 5;
const BACKOFF_FIRST: Duration = Duration::from_millis(200);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
/// A segment is retried at least this long even when it is shorter.
const MIN_SEGMENT_RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UploadTarget {
    /// The fMP4 initialization segment, uploaded before the media it
    /// describes.
    Init,
    Segment {
        sequence: u64,
    },
    Playlist {
        last_sequence: Option<u64>,
        end: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UploadRequest {
    pub(crate) target: UploadTarget,
    /// `file=` value or path suffix for this object.
    pub(crate) file_name: String,
    pub(crate) content_type: &'static str,
    pub(crate) body: Bytes,
    /// The previous attempt failed: use a new connection, resolving the host
    /// again (Akamai re-resolves DNS on every retry).
    pub(crate) fresh_connection: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadOutcome {
    Status(u16),
    /// Connect, send, receive or timeout failure: no status was received.
    Transport,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Next {
    Put(UploadRequest),
    /// Nothing to send before this instant (a backoff), or until the next
    /// publish when `None`.
    Wait(Option<Instant>),
    /// The output is finished: rejected by the server, or ended.
    Stop(Stopped),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stopped {
    Rejected { status: u16 },
    Ended,
}

/// What a result did, for the transport's status reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultEffect {
    Acknowledged {
        bytes: u64,
    },
    WillRetry {
        attempts: u32,
    },
    Rejected {
        status: u16,
    },
    /// The end playlist failed; it is not retried and the output ends.
    EndNotDelivered,
}

#[derive(Clone)]
struct SegmentTag {
    init_name: Option<String>,
    discontinuity_sequence: u64,
}

struct PendingSegment {
    sequence: u64,
    duration: f64,
    data: Bytes,
    first_attempt: Option<Instant>,
    tag: SegmentTag,
}

#[derive(Clone)]
struct AckedSegment {
    sequence: u64,
    duration: f64,
    tag: SegmentTag,
}

#[derive(Debug, Clone)]
struct InFlightInit {
    generation: u64,
    name: String,
}

/// The request awaiting its result, with what acknowledging it needs (the
/// segment may have left `pending` through `finish`).
struct InFlight {
    target: UploadTarget,
    duration: f64,
    bytes: u64,
    /// Identity of an in-flight init upload, so a late acknowledgement of a
    /// replaced init cannot mark the current one acknowledged.
    init: Option<InFlightInit>,
    /// Which timeline/map a media segment belongs to when acknowledged.
    segment: Option<SegmentTag>,
}

pub(crate) struct UploadPolicy {
    session: String,
    /// Container of the current stream: MPEG-TS or fMP4.
    format: HlsSegmentFormat,
    /// fMP4 init segment and its uploaded state. `None` for MPEG-TS.
    init_data: Option<Bytes>,
    init_name: Option<String>,
    init_generation: u64,
    init_acked: bool,
    /// HLS discontinuity sequence for the current stream. Raised when an
    /// init/track change replaces the container timeline.
    discontinuity_sequence: u64,
    /// Highest store index seen; `None` before the first publish.
    last_store_index: Option<u64>,
    next_sequence: u64,
    pending: VecDeque<PendingSegment>,
    window: VecDeque<AckedSegment>,
    /// The window of the last playlist sent: the end playlist repeats it
    /// when drops emptied the window, so a stop always sends ENDLIST.
    sent_window: VecDeque<AckedSegment>,
    /// The sequence after the last segment that left the window or was
    /// dropped: an acknowledgement below it (a segment dropped while in
    /// flight) is not listed, so EXT-X-MEDIA-SEQUENCE never goes back.
    window_floor: u64,
    /// Never decreases (HLS: the target duration must not change).
    target_duration: u64,
    playlist_dirty: bool,
    in_flight: Option<InFlight>,
    attempts: u32,
    backoff_until: Option<Instant>,
    ending: bool,
    stopped: Option<Stopped>,
    dropped: u64,
    /// Of `dropped`, those dropped by the backlog cap.
    backlog_dropped: u64,
    /// Which published segments were acknowledged before they were due.
    delivery: SegmentDelivery,
}

impl UploadPolicy {
    /// `session` must be unique per output attempt, also across process
    /// restarts, and may hold only `[A-Za-z0-9_-]`.
    pub(crate) fn new(session: String) -> Self {
        Self {
            session,
            format: HlsSegmentFormat::Ts,
            init_data: None,
            init_name: None,
            init_generation: 0,
            init_acked: true,
            discontinuity_sequence: 0,
            last_store_index: None,
            next_sequence: 0,
            pending: VecDeque::new(),
            window: VecDeque::new(),
            sent_window: VecDeque::new(),
            window_floor: 0,
            target_duration: 1,
            playlist_dirty: false,
            in_flight: None,
            attempts: 0,
            backoff_until: None,
            ending: false,
            stopped: None,
            dropped: 0,
            backlog_dropped: 0,
            delivery: SegmentDelivery::default(),
        }
    }

    /// `finish` was called: only the end playlist remains.
    pub(crate) fn is_finishing(&self) -> bool {
        self.ending
    }

    pub(crate) fn dropped_segments(&self) -> u64 {
        self.dropped
    }

    /// Segments dropped because the backlog passed `MAX_PENDING_SEGMENTS`.
    pub(crate) fn backlog_dropped_segments(&self) -> u64 {
        self.backlog_dropped
    }

    /// Cumulative `(on-time bytes, due bytes)` of this output's segments
    /// (see `delivery`); neither ever decreases.
    pub(crate) fn delivery_totals(&mut self, now: Instant) -> (u64, u64) {
        self.delivery.totals(now)
    }

    /// Take the segments this output has not seen. The first publish yields
    /// only its newest segment. A store that was cleared (its indices went
    /// backwards) yields all of its segments.
    pub(crate) fn on_publish(&mut self, snapshot: &HlsStoreSnapshot, now: Instant) {
        if self.ending || self.stopped.is_some() {
            return;
        }
        if !self.sync_snapshot_format(snapshot) {
            return;
        }
        let Some(newest) = snapshot.segments.iter().map(|segment| segment.index).max() else {
            return;
        };
        let fresh: Vec<_> = match self.last_store_index {
            None => snapshot
                .segments
                .iter()
                .filter(|segment| segment.index == newest)
                .collect(),
            Some(last) if newest < last => snapshot.segments.iter().collect(),
            Some(last) => snapshot
                .segments
                .iter()
                .filter(|segment| segment.index > last)
                .collect(),
        };
        self.last_store_index = Some(newest);
        let tag = SegmentTag {
            init_name: self.init_name.clone(),
            discontinuity_sequence: self.discontinuity_sequence,
        };
        for segment in fresh {
            self.delivery.published(
                self.next_sequence,
                u64::try_from(segment.data.len()).unwrap_or(u64::MAX),
                now,
            );
            self.pending.push_back(PendingSegment {
                sequence: self.next_sequence,
                duration: segment.duration,
                data: segment.data.clone(),
                first_attempt: None,
                tag: tag.clone(),
            });
            self.next_sequence = self.next_sequence.saturating_add(1);
        }
        while self.pending.len() > MAX_PENDING_SEGMENTS {
            // The oldest is the furthest behind live; the playlist window
            // restarts after the gap, as for any dropped segment. Even when
            // the oldest is in flight: dropping a later one instead would
            // leave a gap inside the window, which HLS cannot list.
            if let Some(dropped) = self.pending.pop_front() {
                self.drop_segment(dropped.sequence);
                self.backlog_dropped = self.backlog_dropped.saturating_add(1);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_segments(&self) -> usize {
        self.pending.len()
    }

    /// Adopt the snapshot's container and fMP4 init. Returns false when the
    /// snapshot advertises fMP4 segments without an init segment.
    fn sync_snapshot_format(&mut self, snapshot: &HlsStoreSnapshot) -> bool {
        let format = snapshot.format;
        if format != self.format {
            if self.last_store_index.is_some() {
                self.discontinuity_sequence = self.discontinuity_sequence.saturating_add(1);
                self.init_generation = self.init_generation.saturating_add(1);
            }
            self.format = format;
            self.init_data = None;
            self.init_name = None;
            self.init_acked = format == HlsSegmentFormat::Ts;
            self.pending.clear();
            self.window.clear();
            self.sent_window.clear();
            self.window_floor = self.next_sequence;
            self.playlist_dirty = false;
        }
        if format == HlsSegmentFormat::Ts {
            return true;
        }
        let Some(init) = snapshot.init_segment.as_ref() else {
            return false;
        };
        if self.init_data.as_ref() != Some(init) {
            if self.init_data.is_some() {
                // A new init is a new timeline: drop unsent old media, keep
                // acknowledged segments so the playlist can mark the map
                // change with EXT-X-DISCONTINUITY.
                self.init_generation = self.init_generation.saturating_add(1);
                self.discontinuity_sequence = self.discontinuity_sequence.saturating_add(1);
                self.pending.clear();
            }
            self.init_data = Some(init.clone());
            self.init_name = Some(self.init_file_name());
            self.init_acked = false;
        }
        true
    }

    /// Stop after one final playlist with `EXT-X-ENDLIST`; nothing more is
    /// uploaded.
    pub(crate) fn finish(&mut self) {
        self.ending = true;
        self.pending.clear();
        self.backoff_until = None;
        if self.window.is_empty() {
            // Drops emptied the window; end with the last sent one, which
            // keeps EXT-X-MEDIA-SEQUENCE where it was.
            self.window = self.sent_window.clone();
        }
    }

    /// The next request, or why there is none. One request is in flight at
    /// a time (one persistent connection); while one is, this waits.
    pub(crate) fn next(&mut self, now: Instant) -> Next {
        if let Some(stopped) = self.stopped {
            return Next::Stop(stopped);
        }
        if self.in_flight.is_some() {
            return Next::Wait(None);
        }
        if let Some(until) = self.backoff_until.filter(|until| *until > now) {
            return Next::Wait(Some(until));
        }
        if self.playlist_dirty && self.window.is_empty() {
            // Everything it would list was dropped: nothing to send.
            self.playlist_dirty = false;
        }
        if self.format == HlsSegmentFormat::Fmp4
            && !self.init_acked
            && (!self.pending.is_empty() || !self.window.is_empty())
            && let Some(body) = self.init_data.clone()
        {
            let file_name = self
                .init_name
                .clone()
                .unwrap_or_else(|| self.init_file_name());
            let target = UploadTarget::Init;
            self.in_flight = Some(InFlight {
                target: target.clone(),
                duration: 0.0,
                bytes: body.len() as u64,
                init: Some(InFlightInit {
                    generation: self.init_generation,
                    name: file_name.clone(),
                }),
                segment: None,
            });
            return Next::Put(UploadRequest {
                target,
                file_name,
                content_type: HLS_FMP4_INIT_CONTENT_TYPE,
                body,
                fresh_connection: self.attempts > 0,
            });
        }
        // YouTube: a playlist after every segment, also when catching up.
        if self.playlist_dirty || (self.ending && !self.window.is_empty()) {
            return Next::Put(self.playlist_request());
        }
        while let Some(front) = self.pending.front_mut() {
            let deadline = front
                .first_attempt
                .map(|first| first + retry_window(front.duration));
            if deadline.is_some_and(|deadline| now >= deadline) {
                // Akamai: past one segment duration, drop it and move on.
                // The playlist window restarts after the gap, so it never
                // lists the missing segment.
                if let Some(dropped) = self.pending.pop_front() {
                    self.drop_segment(dropped.sequence);
                }
                self.attempts = 0;
                continue;
            }
            // The retry window counts from the first send.
            front.first_attempt.get_or_insert(now);
            let target = UploadTarget::Segment {
                sequence: front.sequence,
            };
            let (sequence, duration, body) = (front.sequence, front.duration, front.data.clone());
            let tag = front.tag.clone();
            self.in_flight = Some(InFlight {
                target: target.clone(),
                duration,
                bytes: body.len() as u64,
                init: None,
                segment: Some(tag),
            });
            return Next::Put(UploadRequest {
                target,
                file_name: self.segment_name(sequence),
                content_type: self.segment_content_type(),
                body,
                fresh_connection: self.attempts > 0,
            });
        }
        if self.ending {
            self.stopped = Some(Stopped::Ended);
            return Next::Stop(Stopped::Ended);
        }
        Next::Wait(None)
    }

    fn playlist_request(&mut self) -> UploadRequest {
        let end = self.ending;
        let target = UploadTarget::Playlist {
            last_sequence: self.window.back().map(|segment| segment.sequence),
            end,
        };
        let body = Bytes::from(self.render_playlist(end));
        self.sent_window.clone_from(&self.window);
        self.in_flight = Some(InFlight {
            target: target.clone(),
            duration: 0.0,
            bytes: body.len() as u64,
            init: None,
            segment: None,
        });
        UploadRequest {
            target,
            file_name: String::new(),
            content_type: HLS_PLAYLIST_CONTENT_TYPE,
            body,
            fresh_connection: self.attempts > 0,
        }
    }

    /// Apply the result of the request in flight; `None` when there is none.
    pub(crate) fn on_result(
        &mut self,
        outcome: UploadOutcome,
        now: Instant,
    ) -> Option<ResultEffect> {
        let InFlight {
            target,
            duration,
            bytes,
            init,
            segment,
        } = self.in_flight.take()?;
        Some(match classify(outcome) {
            Class::Acknowledged => {
                self.attempts = 0;
                self.backoff_until = None;
                match target {
                    UploadTarget::Init => {
                        if init.is_some_and(|init| {
                            init.generation == self.init_generation
                                && self.init_name.as_deref() == Some(init.name.as_str())
                        }) {
                            self.init_acked = true;
                        }
                        ResultEffect::Acknowledged { bytes }
                    }
                    UploadTarget::Segment { sequence } => {
                        self.delivery.acknowledged(sequence, now);
                        if self
                            .pending
                            .front()
                            .is_some_and(|front| front.sequence == sequence)
                        {
                            self.pending.pop_front();
                        }
                        self.target_duration = self.target_duration.max(duration.ceil() as u64);
                        // A segment dropped while in flight (the backlog cap)
                        // stays out of the playlist: listing it now would
                        // put a sequence behind the window's floor.
                        if sequence >= self.window_floor {
                            // The window lists consecutive segments only; one
                            // after a gap (the end playlist restored an older
                            // window) starts a new window.
                            if self
                                .window
                                .back()
                                .is_some_and(|back| back.sequence.saturating_add(1) != sequence)
                            {
                                self.window.clear();
                            }
                            let tag = segment.unwrap_or_else(|| SegmentTag {
                                init_name: self.init_name.clone(),
                                discontinuity_sequence: self.discontinuity_sequence,
                            });
                            self.window.push_back(AckedSegment {
                                sequence,
                                duration,
                                tag,
                            });
                            while self.window.len() > PLAYLIST_WINDOW {
                                if let Some(left) = self.window.pop_front() {
                                    self.window_floor =
                                        self.window_floor.max(left.sequence.saturating_add(1));
                                }
                            }
                            self.playlist_dirty = true;
                        }
                        ResultEffect::Acknowledged { bytes }
                    }
                    UploadTarget::Playlist { end, .. } => {
                        self.playlist_dirty = false;
                        if end {
                            self.stopped = Some(Stopped::Ended);
                        }
                        ResultEffect::Acknowledged { bytes }
                    }
                }
            }
            Class::Rejected(status) => {
                self.stopped = Some(Stopped::Rejected { status });
                ResultEffect::Rejected { status }
            }
            Class::Retry => {
                if matches!(target, UploadTarget::Playlist { end: true, .. }) {
                    // The end marker is best effort: one attempt.
                    self.stopped = Some(Stopped::Ended);
                    return Some(ResultEffect::EndNotDelivered);
                }
                self.attempts = self.attempts.saturating_add(1);
                self.backoff_until = Some(now + backoff(self.attempts));
                ResultEffect::WillRetry {
                    attempts: self.attempts,
                }
            }
        })
    }

    /// Forget a segment that will not be sent; the next playlist starts
    /// after it.
    fn drop_segment(&mut self, sequence: u64) {
        self.window.clear();
        self.window_floor = self.window_floor.max(sequence.saturating_add(1));
        self.dropped = self.dropped.saturating_add(1);
    }

    fn segment_name(&self, sequence: u64) -> String {
        match self.format {
            HlsSegmentFormat::Ts => format!("{}-{sequence}.ts", self.session),
            HlsSegmentFormat::Fmp4 => format!("{}-{sequence}.m4s", self.session),
        }
    }

    fn segment_content_type(&self) -> &'static str {
        match self.format {
            HlsSegmentFormat::Ts => HLS_SEGMENT_CONTENT_TYPE,
            HlsSegmentFormat::Fmp4 => HLS_FMP4_SEGMENT_CONTENT_TYPE,
        }
    }

    fn init_file_name(&self) -> String {
        if self.init_generation == 0 {
            format!("{}-init.mp4", self.session)
        } else {
            format!("{}-init-{}.mp4", self.session, self.init_generation)
        }
    }

    fn render_playlist(&self, end: bool) -> String {
        // Never empty here: an empty window sends no playlist.
        let first = self.window.front().map_or(0, |segment| segment.sequence);
        let first_dsn = self
            .window
            .front()
            .map_or(0, |segment| segment.tag.discontinuity_sequence);
        let version = match self.format {
            HlsSegmentFormat::Ts => 3,
            HlsSegmentFormat::Fmp4 => 7,
        };
        let mut playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{first}\n",
            self.target_duration
        );
        if first_dsn > 0 {
            let _ = writeln!(playlist, "#EXT-X-DISCONTINUITY-SEQUENCE:{first_dsn}");
        }
        let mut previous_dsn = first_dsn;
        let mut previous_map: Option<&str> = None;
        if self.format == HlsSegmentFormat::Fmp4
            && let Some(first_segment) = self.window.front()
        {
            let map = first_segment.tag.init_name.as_deref().unwrap_or("init.mp4");
            let _ = writeln!(playlist, "#EXT-X-MAP:URI=\"{map}\"");
            previous_map = Some(map);
        }
        for segment in &self.window {
            let dsn = segment.tag.discontinuity_sequence;
            for _ in previous_dsn..dsn {
                playlist.push_str("#EXT-X-DISCONTINUITY\n");
            }
            previous_dsn = dsn;
            if self.format == HlsSegmentFormat::Fmp4 {
                let map = segment.tag.init_name.as_deref().unwrap_or("init.mp4");
                if previous_map != Some(map) {
                    let _ = writeln!(playlist, "#EXT-X-MAP:URI=\"{map}\"");
                    previous_map = Some(map);
                }
            }
            let _ = write!(
                playlist,
                "#EXTINF:{:.3},\n{}\n",
                segment.duration,
                self.segment_name(segment.sequence)
            );
        }
        if end {
            playlist.push_str("#EXT-X-ENDLIST\n");
        }
        playlist
    }
}

enum Class {
    Acknowledged,
    Rejected(u16),
    Retry,
}

fn classify(outcome: UploadOutcome) -> Class {
    match outcome {
        UploadOutcome::Status(200..=299) => Class::Acknowledged,
        UploadOutcome::Status(408 | 425 | 429) => Class::Retry,
        UploadOutcome::Status(status @ 400..=499) => Class::Rejected(status),
        UploadOutcome::Status(_) | UploadOutcome::Transport => Class::Retry,
    }
}

/// The status phase of an upload: which object failed.
pub(crate) fn phase(target: &UploadTarget) -> &'static str {
    match target {
        UploadTarget::Init | UploadTarget::Segment { .. } => "upload_segment",
        UploadTarget::Playlist { .. } => "upload_playlist",
    }
}

/// How a request's object is named in status messages.
pub(crate) fn object_name(request: &UploadRequest) -> &str {
    match request.target {
        UploadTarget::Playlist { .. } => "playlist",
        UploadTarget::Init | UploadTarget::Segment { .. } => &request.file_name,
    }
}

/// Status messages both HLS transports report, word for word.
pub(crate) fn status_failure_message(request: &UploadRequest, status: u16) -> String {
    let object = object_name(request);
    match reqwest::StatusCode::from_u16(status) {
        Ok(code) => format!("PUT {object} returned HTTP {code}"),
        Err(_) => format!("PUT {object} returned HTTP {status}"),
    }
}

pub(crate) fn rejected_message(file_name: &str, status: u16) -> String {
    format!("HLS ingest rejected {file_name} with HTTP {status}")
}

pub(crate) fn dropped_message(cause: &str, total: u64) -> String {
    format!("{cause}; segment dropped after failing for its duration ({total} so far)")
}

pub(crate) fn backlog_dropped_message(total: u64) -> String {
    format!("upload backlog over {MAX_PENDING_SEGMENTS} segments; oldest dropped ({total} so far)")
}

pub(crate) fn backoff(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(16);
    BACKOFF_FIRST
        .saturating_mul(1u32 << doublings)
        .min(BACKOFF_MAX)
}

fn retry_window(duration: f64) -> Duration {
    Duration::try_from_secs_f64(duration)
        .unwrap_or(MIN_SEGMENT_RETRY)
        .max(MIN_SEGMENT_RETRY)
}

/// A segment-name prefix unique to this output attempt, also across process
/// restarts (YouTube and Akamai require segment names never to repeat).
pub(crate) fn upload_session_token() -> String {
    // 64 random bits: outputs started together (or after a clock rollback)
    // must not share names, or two playlists in one origin directory would
    // overwrite each other's segments.
    format!("r{:016x}", rand::random::<u64>())
}

/// Where a segment goes, given the playlist URL. YouTube-style endpoints
/// pass the object name as a `file=` query parameter; other HLS PUT origins
/// expect segments beside the playlist path (its query, a signature for
/// example, is kept).
pub(crate) fn derive_hls_upload_url(playlist_url: &Url, file_name: &str) -> Url {
    let mut url = playlist_url.clone();
    let original_pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();

    if original_pairs.iter().any(|(key, _)| key == "file") {
        {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            for (key, value) in original_pairs {
                if key == "file" {
                    pairs.append_pair(&key, file_name);
                } else {
                    pairs.append_pair(&key, &value);
                }
            }
        }
        return url;
    }

    let path = url.path();
    let new_path = if path.ends_with('/') {
        format!("{path}{file_name}")
    } else if path
        .rsplit('/')
        .next()
        .is_some_and(|name| name.contains('.'))
    {
        let prefix = path
            .rsplit_once('/')
            .map(|(prefix, _)| prefix)
            .unwrap_or("");
        if prefix.is_empty() {
            format!("/{file_name}")
        } else {
            format!("{prefix}/{file_name}")
        }
    } else {
        format!("{}/{}", path.trim_end_matches('/'), file_name)
    };
    url.set_path(&new_path);
    url
}

#[cfg(test)]
mod tests;
