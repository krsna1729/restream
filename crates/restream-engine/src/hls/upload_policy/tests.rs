use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant};

use bytes::Bytes;
use proptest::prelude::*;

use super::*;
use crate::hls::{HlsSegmentFormat, HlsSegmentSnapshot, HlsStoreSnapshot};

fn snapshot(indices: std::ops::Range<u64>, duration: f64) -> HlsStoreSnapshot {
    HlsStoreSnapshot {
        playlist: String::new(),
        segments: indices
            .map(|index| HlsSegmentSnapshot {
                index,
                duration,
                data: Bytes::from(format!("store-{index}")),
            })
            .collect(),
        format: HlsSegmentFormat::Ts,
        init_segment: None,
    }
}

fn fmp4_snapshot(
    indices: std::ops::Range<u64>,
    duration: f64,
    init: &'static [u8],
) -> HlsStoreSnapshot {
    let mut snapshot = snapshot(indices, duration);
    snapshot.format = HlsSegmentFormat::Fmp4;
    snapshot.init_segment = Some(Bytes::from_static(init));
    snapshot
}

fn put(policy: &mut UploadPolicy, now: Instant) -> UploadRequest {
    match policy.next(now) {
        Next::Put(request) => request,
        other => panic!("expected a request, got {other:?}"),
    }
}

fn ok(policy: &mut UploadPolicy, now: Instant) {
    policy.on_result(UploadOutcome::Status(200), now);
}

fn listed(playlist: &[u8]) -> (u64, Vec<String>) {
    let text = std::str::from_utf8(playlist).unwrap();
    let sequence = text
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
        .unwrap()
        .parse()
        .unwrap();
    let names = text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(str::to_string)
        .collect();
    (sequence, names)
}

/// A late output starts at the newest segment, numbered 0 (YouTube's first
/// playlist starts at sequence 0), then alternates segment and playlist.
#[test]
fn starts_at_the_newest_segment_and_alternates_segment_then_playlist() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r1".into());
    policy.on_publish(&snapshot(40..45, 2.0), Instant::now());

    let segment = put(&mut policy, now);
    assert_eq!(segment.file_name, "r1-0.ts");
    assert_eq!(segment.body, Bytes::from("store-44"));
    assert_eq!(segment.content_type, HLS_SEGMENT_CONTENT_TYPE);
    assert_eq!(policy.next(now), Next::Wait(None), "one request at a time");
    ok(&mut policy, now);

    let playlist = put(&mut policy, now);
    assert_eq!(playlist.content_type, HLS_PLAYLIST_CONTENT_TYPE);
    assert_eq!(listed(&playlist.body), (0, vec!["r1-0.ts".to_string()]));
    ok(&mut policy, now);
    assert_eq!(policy.next(now), Next::Wait(None));

    policy.on_publish(&snapshot(41..47, 2.0), Instant::now());
    assert_eq!(put(&mut policy, now).file_name, "r1-1.ts");
    ok(&mut policy, now);
    assert_eq!(
        listed(&put(&mut policy, now).body).1,
        ["r1-0.ts", "r1-1.ts"]
    );
    ok(&mut policy, now);
    assert_eq!(put(&mut policy, now).file_name, "r1-2.ts", "index 46");
}

/// Client errors stop the output (Akamai: do not retry 400/403; YouTube
/// 401: expired cid); request timeouts and rate limits retry.
#[test]
fn client_errors_stop_and_server_errors_retry() {
    for status in [400, 401, 403, 404, 405] {
        let now = Instant::now();
        let mut policy = UploadPolicy::new("r".into());
        policy.on_publish(&snapshot(0..1, 2.0), Instant::now());
        put(&mut policy, now);
        assert_eq!(
            policy.on_result(UploadOutcome::Status(status), now),
            Some(ResultEffect::Rejected { status })
        );
        assert_eq!(policy.next(now), Next::Stop(Stopped::Rejected { status }));
    }
    for outcome in [
        UploadOutcome::Status(500),
        UploadOutcome::Status(503),
        UploadOutcome::Status(408),
        UploadOutcome::Status(429),
        UploadOutcome::Transport,
    ] {
        let now = Instant::now();
        let mut policy = UploadPolicy::new("r".into());
        policy.on_publish(&snapshot(0..1, 2.0), Instant::now());
        put(&mut policy, now);
        assert_eq!(
            policy.on_result(outcome, now),
            Some(ResultEffect::WillRetry { attempts: 1 }),
            "{outcome:?}"
        );
        assert!(matches!(policy.next(now), Next::Wait(Some(_))));
        let retry = put(&mut policy, now + Duration::from_millis(200));
        assert!(retry.fresh_connection, "a retry uses a new connection");
        assert_eq!(retry.file_name, "r-0.ts");
    }
}

/// Backoff doubles from 200 ms and stops growing at 5 s.
#[test]
fn backoff_doubles_up_to_its_cap() {
    let waits: Vec<_> = (1..=8).map(backoff).collect();
    assert_eq!(waits[0], Duration::from_millis(200));
    assert_eq!(waits[1], Duration::from_millis(400));
    assert_eq!(waits[4], Duration::from_millis(3_200));
    assert_eq!(waits[5], BACKOFF_MAX);
    assert_eq!(waits[7], BACKOFF_MAX);
}

/// A segment still failing one segment duration after its first send is
/// dropped (Akamai), and no later playlist lists it.
#[test]
fn a_segment_failing_past_its_duration_is_dropped_and_never_listed() {
    let start = Instant::now();
    let mut policy = UploadPolicy::new("r".into());
    policy.on_publish(&snapshot(0..1, 2.0), Instant::now());
    put(&mut policy, start);
    ok(&mut policy, start);
    put(&mut policy, start); // playlist [0]
    ok(&mut policy, start);

    policy.on_publish(&snapshot(0..3, 2.0), Instant::now());
    let mut now = start;
    loop {
        match policy.next(now) {
            Next::Put(request) if request.file_name == "r-1.ts" => {
                policy.on_result(UploadOutcome::Status(503), now);
            }
            Next::Put(request) => {
                assert_eq!(request.file_name, "r-2.ts");
                break;
            }
            Next::Wait(Some(until)) => now = until,
            other => panic!("{other:?}"),
        }
        assert!(now < start + Duration::from_secs(10), "never dropped");
    }
    assert_eq!(policy.dropped_segments(), 1);
    assert!(
        now >= start + Duration::from_secs(2),
        "kept for its duration"
    );
    ok(&mut policy, now);
    let (sequence, names) = listed(&put(&mut policy, now).body);
    assert_eq!((sequence, names), (2, vec!["r-2.ts".to_string()]));
}

/// A store whose indices went backwards was cleared: its segments are all
/// new, and the output's numbering continues.
#[test]
fn a_cleared_store_continues_the_output_numbering() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r".into());
    policy.on_publish(&snapshot(7..8, 2.0), Instant::now());
    put(&mut policy, now);
    ok(&mut policy, now);
    put(&mut policy, now);
    ok(&mut policy, now);

    policy.on_publish(&snapshot(0..2, 2.0), Instant::now());
    let first = put(&mut policy, now);
    assert_eq!(
        (first.file_name.as_str(), first.body),
        ("r-1.ts", Bytes::from("store-0"))
    );
}

/// An intentional stop sends one final playlist with EXT-X-ENDLIST; its
/// failure is not retried.
#[test]
fn finish_sends_one_end_playlist() {
    for outcome in [UploadOutcome::Status(200), UploadOutcome::Status(503)] {
        let now = Instant::now();
        let mut policy = UploadPolicy::new("r".into());
        policy.on_publish(&snapshot(0..1, 2.0), Instant::now());
        put(&mut policy, now);
        ok(&mut policy, now);
        put(&mut policy, now);
        ok(&mut policy, now);
        policy.on_publish(&snapshot(0..2, 2.0), Instant::now());

        policy.finish();
        let end = put(&mut policy, now);
        let text = std::str::from_utf8(&end.body).unwrap();
        assert!(text.ends_with("#EXT-X-ENDLIST\n"), "{text}");
        assert!(!text.contains("r-1.ts"), "unsent segments are not listed");
        let effect = policy.on_result(outcome, now);
        if outcome == UploadOutcome::Status(503) {
            assert_eq!(effect, Some(ResultEffect::EndNotDelivered));
        }
        assert_eq!(policy.next(now), Next::Stop(Stopped::Ended));
    }
}

/// A stop during a retry backoff sends the end playlist at once.
#[test]
fn finish_during_a_backoff_does_not_wait_for_it() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r".into());
    policy.on_publish(&snapshot(0..1, 2.0), Instant::now());
    put(&mut policy, now);
    ok(&mut policy, now);
    put(&mut policy, now);
    policy.on_result(UploadOutcome::Status(503), now);
    assert!(matches!(policy.next(now), Next::Wait(Some(_))));

    policy.finish();
    let end = put(&mut policy, now);
    assert!(matches!(
        end.target,
        UploadTarget::Playlist { end: true, .. }
    ));
}

/// A destination failing everything (a playlist retried without limit
/// blocks every segment behind it) holds a bounded backlog, not the whole
/// continuing stream: one failing destination must not exhaust shared
/// memory.
#[test]
fn a_failing_playlist_cannot_pin_an_unbounded_backlog() {
    let mut now = Instant::now();
    let mut policy = UploadPolicy::new("r".into());
    policy.on_publish(&snapshot(0..1, 2.0), Instant::now());
    put(&mut policy, now);
    ok(&mut policy, now);
    for store_next in 2..60u64 {
        policy.on_publish(
            &snapshot(store_next.saturating_sub(20)..store_next, 2.0),
            Instant::now(),
        );
        match policy.next(now) {
            Next::Put(_) => {
                // A destination failing everything.
                policy.on_result(UploadOutcome::Status(503), now);
            }
            Next::Wait(Some(until)) => now = until,
            other => panic!("{other:?}"),
        }
        assert!(policy.pending_segments() <= MAX_PENDING_SEGMENTS);
    }
    assert!(
        policy.dropped_segments() >= 50,
        "older segments were dropped"
    );
}

#[derive(Debug, Clone)]
enum Event {
    Publish { added: u64, duration_tenths: u16 },
    Result(UploadOutcome),
    Advance { millis: u64 },
    Finish,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        30 => (1u64..4, 5u16..60).prop_map(|(added, duration_tenths)| Event::Publish {
            added,
            duration_tenths,
        }),
        60 => prop_oneof![
            4 => Just(UploadOutcome::Status(200)),
            1 => Just(UploadOutcome::Status(202)),
            2 => Just(UploadOutcome::Status(503)),
            2 => Just(UploadOutcome::Transport),
            1 => Just(UploadOutcome::Status(429)),
        ]
        .prop_map(Event::Result),
        30 => (0u64..3_000).prop_map(|millis| Event::Advance { millis }),
        1 => Just(Event::Finish),
    ]
}

proptest! {
    /// For any interleaving of publishes, results and time, what a server
    /// sees follows the ingest rules: every playlist lists only
    /// acknowledged segments, contiguous, at most PLAYLIST_WINDOW of them,
    /// with a media sequence that never decreases; segments go out in
    /// sequence order, each acknowledged at most once, never sent past its
    /// retry window; nothing follows a stop.
    #[test]
    fn what_the_server_sees_follows_the_ingest_rules(events in prop::collection::vec(event(), 1..200)) {
        let mut now = Instant::now();
        let mut policy = UploadPolicy::new("p".into());
        let mut store_next = 0u64;
        let mut in_flight: Option<UploadRequest> = None;
        let mut acknowledged = BTreeSet::new();
        let mut first_send = std::collections::HashMap::<String, Instant>::new();
        let mut last_media_sequence = 0u64;
        let mut last_target_duration = 0u64;
        let mut highest_sent: Option<u64> = None;
        let mut stopped = false;

        for event in events {
            match event {
                Event::Publish { added, duration_tenths } => {
                    store_next += added;
                    let duration = f64::from(duration_tenths) / 10.0;
                    policy.on_publish(&snapshot(store_next.saturating_sub(20)..store_next, duration), Instant::now());
                    prop_assert!(policy.pending_segments() <= MAX_PENDING_SEGMENTS, "unbounded backlog");
                }
                Event::Advance { millis } => now += Duration::from_millis(millis),
                Event::Finish => policy.finish(),
                Event::Result(outcome) => {
                    if let Some(request) = in_flight.take() {
                        let effect = policy.on_result(outcome, now);
                        prop_assert!(effect.is_some());
                        if matches!(effect, Some(ResultEffect::Acknowledged { .. }))
                            && let UploadTarget::Segment { sequence } = request.target
                        {
                            prop_assert!(acknowledged.insert(sequence), "acknowledged twice");
                        }
                    } else {
                        prop_assert_eq!(policy.on_result(outcome, now), None);
                    }
                }
            }
            if in_flight.is_some() {
                continue;
            }
            match policy.next(now) {
                Next::Put(request) => {
                    prop_assert!(!stopped, "a request after a stop");
                    match &request.target {
                        UploadTarget::Init => prop_assert!(false, "TS snapshot uploaded init"),
                        UploadTarget::Segment { sequence } => {
                            prop_assert!(!acknowledged.contains(sequence));
                            if let Some(highest) = highest_sent {
                                prop_assert!(*sequence >= highest, "out of order");
                            }
                            highest_sent = Some(*sequence);
                            let first = *first_send.entry(request.file_name.clone()).or_insert(now);
                            prop_assert!(now < first + Duration::from_secs(7), "sent past its window");
                        }
                        UploadTarget::Playlist { .. } => {
                            let (sequence, names) = listed(&request.body);
                            let text = std::str::from_utf8(&request.body).unwrap();
                            let target: u64 = text
                                .lines()
                                .find_map(|line| line.strip_prefix("#EXT-X-TARGETDURATION:"))
                                .unwrap()
                                .parse()
                                .unwrap();
                            prop_assert!(target >= last_target_duration, "target duration decreased");
                            last_target_duration = target;
                            for extinf in text.lines().filter_map(|line| line.strip_prefix("#EXTINF:")) {
                                let duration: f64 = extinf.trim_end_matches(',').parse().unwrap();
                                prop_assert!(duration.ceil() as u64 <= target, "EXTINF above target");
                            }
                            prop_assert!(names.len() <= PLAYLIST_WINDOW);
                            prop_assert!(sequence >= last_media_sequence, "media sequence went back");
                            last_media_sequence = sequence;
                            for (offset, name) in names.iter().enumerate() {
                                let listed_sequence = sequence + offset as u64;
                                prop_assert_eq!(name, &format!("p-{listed_sequence}.ts"), "not contiguous");
                                prop_assert!(acknowledged.contains(&listed_sequence), "lists an outstanding segment");
                            }
                        }
                    }
                    in_flight = Some(request);
                }
                Next::Wait(Some(until)) => prop_assert!(until > now),
                Next::Wait(None) => {}
                Next::Stop(_) => stopped = true,
            }
        }
    }
}

/// A stop right after drops emptied the window still ends the stream:
/// the end playlist repeats the last window sent, with EXT-X-ENDLIST, and
/// EXT-X-MEDIA-SEQUENCE does not go back.
#[test]
fn a_stop_after_the_window_emptied_still_sends_endlist() {
    let mut policy = UploadPolicy::new("rtest".to_string());
    let start = Instant::now();
    policy.on_publish(&snapshot(0..1, 1.0), Instant::now());
    // s0 and its playlist are acknowledged.
    for _ in 0..2 {
        assert!(matches!(policy.next(start), Next::Put(_)));
        policy.on_result(UploadOutcome::Status(200), start);
    }
    // Six more segments arrive while nothing is acknowledged: the cap drops
    // one, which clears the window.
    policy.on_publish(&snapshot(0..7, 1.0), Instant::now());
    assert!(policy.backlog_dropped_segments() >= 1);
    policy.finish();
    let Next::Put(request) = policy.next(start) else {
        panic!("a stop must send the end playlist");
    };
    let body = String::from_utf8(request.body.to_vec()).unwrap();
    assert!(body.contains("#EXT-X-ENDLIST"), "{body}");
    assert!(body.contains("#EXT-X-MEDIA-SEQUENCE:0"), "{body}");
}

/// What the fabric sizes HLS PUT shards from: a segment the destination
/// acknowledges within its due time is delivered; one still retrying when
/// it falls due is missed, and a later acknowledgement does not undo that.
#[test]
fn the_delivery_totals_count_a_segment_on_time_only_when_acknowledged_before_it_is_due() {
    let start = Instant::now();
    let second = Duration::from_secs(1);
    let mut policy = UploadPolicy::new("r".into());
    policy.on_publish(&snapshot(0..1, 2.0), start);
    put(&mut policy, start);
    ok(&mut policy, start + second);
    assert_eq!(policy.delivery_totals(start + second), (7, 7));

    put(&mut policy, start + second); // the playlist
    ok(&mut policy, start + second);
    policy.on_publish(&snapshot(0..2, 2.0), start + 2 * second);
    let late = put(&mut policy, start + 2 * second);
    assert_eq!(late.body, Bytes::from("store-1"));
    // Still in flight when it falls due: missed.
    let due = start + 2 * second + delivery::SEGMENT_DUE_AFTER;
    assert_eq!(policy.delivery_totals(due), (7, 14), "missed when due");
    // The destination answers afterwards: still missed, counted once.
    ok(&mut policy, due + second);
    assert_eq!(policy.delivery_totals(due + second), (7, 14), "late");
}

#[test]
fn derives_segment_url_from_file_query() {
    let playlist =
        Url::parse("https://a.upload.youtube.com/http_upload_hls?cid=abc&copy=0&file=out.m3u8")
            .unwrap();
    let segment = derive_hls_upload_url(&playlist, "seg42.ts");
    assert_eq!(
        segment.as_str(),
        "https://a.upload.youtube.com/http_upload_hls?cid=abc&copy=0&file=seg42.ts"
    );
}

#[test]
fn derives_segment_url_from_playlist_path() {
    let playlist = Url::parse("https://example.com/live/out.m3u8").unwrap();
    let segment = derive_hls_upload_url(&playlist, "seg42.ts");
    assert_eq!(segment.as_str(), "https://example.com/live/seg42.ts");
}

#[test]
fn derives_segment_url_from_directory_path() {
    let playlist = Url::parse("https://example.com/live/channel/").unwrap();
    let segment = derive_hls_upload_url(&playlist, "seg42.ts");
    assert_eq!(
        segment.as_str(),
        "https://example.com/live/channel/seg42.ts"
    );
}

#[test]
fn preserves_signed_query_for_path_style_uploads() {
    let playlist = Url::parse("https://example.com/live/out.m3u8?hdnea=token&policy=abc").unwrap();
    let segment = derive_hls_upload_url(&playlist, "seg42.ts");
    assert_eq!(
        segment.as_str(),
        "https://example.com/live/seg42.ts?hdnea=token&policy=abc"
    );
}

/// Session tokens are unique even when many outputs start at once.
#[test]
fn session_tokens_do_not_repeat_within_a_burst() {
    let tokens: HashSet<String> = (0..10_000).map(|_| upload_session_token()).collect();
    assert_eq!(tokens.len(), 10_000);
}

/// fMP4 uploads the init segment before the media segment it describes,
/// uses the CMAF segment/init paths and content types, and advertises the
/// init with EXT-X-VERSION:7 and EXT-X-MAP.
#[test]
fn fmp4_uploads_init_then_media_then_version7_map_playlist() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r1".into());
    policy.on_publish(&fmp4_snapshot(0..1, 2.0, b"init-0"), now);

    let init = put(&mut policy, now);
    assert_eq!(init.target, UploadTarget::Init);
    assert_eq!(init.file_name, "r1-init.mp4");
    assert_eq!(init.content_type, HLS_FMP4_INIT_CONTENT_TYPE);
    assert_eq!(init.body, Bytes::from_static(b"init-0"));
    assert_eq!(policy.next(now), Next::Wait(None));
    ok(&mut policy, now);

    let segment = put(&mut policy, now);
    assert_eq!(segment.target, UploadTarget::Segment { sequence: 0 });
    assert_eq!(segment.file_name, "r1-0.m4s");
    assert_eq!(segment.content_type, HLS_FMP4_SEGMENT_CONTENT_TYPE);
    assert_eq!(segment.body, Bytes::from("store-0"));
    ok(&mut policy, now);

    let playlist = put(&mut policy, now);
    assert_eq!(playlist.content_type, HLS_PLAYLIST_CONTENT_TYPE);
    let text = std::str::from_utf8(&playlist.body).unwrap();
    assert!(text.contains("#EXT-X-VERSION:7\n"), "{text}");
    assert!(text.contains("#EXT-X-MAP:URI=\"r1-init.mp4\"\n"), "{text}");
    assert!(text.contains("#EXTINF:2.000,\nr1-0.m4s\n"), "{text}");
    ok(&mut policy, now);

    policy.on_publish(&fmp4_snapshot(1..2, 2.0, b"init-0"), now);
    let next = put(&mut policy, now);
    assert_eq!(next.target, UploadTarget::Segment { sequence: 1 });
    assert_eq!(next.file_name, "r1-1.m4s");
    ok(&mut policy, now);
    let playlist = put(&mut policy, now);
    let text = std::str::from_utf8(&playlist.body).unwrap();
    assert_eq!(text.matches("#EXT-X-MAP:").count(), 1, "{text}");
    assert!(
        text.contains("r1-0.m4s") && text.contains("r1-1.m4s"),
        "{text}"
    );
    ok(&mut policy, now);

    policy.finish();
    let end = put(&mut policy, now);
    let text = std::str::from_utf8(&end.body).unwrap();
    assert!(text.contains("#EXT-X-VERSION:7\n"), "{text}");
    assert!(text.contains("#EXT-X-MAP:URI=\"r1-init.mp4\"\n"), "{text}");
    assert!(text.ends_with("#EXT-X-ENDLIST\n"), "{text}");
    ok(&mut policy, now);
    assert_eq!(policy.next(now), Next::Stop(Stopped::Ended));
}

/// A changed init segment is uploaded under a new name before any media it
/// describes; the playlist's map changes and no segment from the old init
/// remains listed.
#[test]
fn a_changed_fmp4_init_is_uploaded_before_its_segment() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r1".into());
    policy.on_publish(&fmp4_snapshot(0..1, 2.0, b"init-0"), now);
    put(&mut policy, now);
    ok(&mut policy, now);
    put(&mut policy, now);
    ok(&mut policy, now);
    put(&mut policy, now);
    ok(&mut policy, now);

    policy.on_publish(&fmp4_snapshot(1..2, 2.0, b"init-1"), now);
    let init = put(&mut policy, now);
    assert_eq!(init.target, UploadTarget::Init);
    assert_eq!(init.file_name, "r1-init-1.mp4");
    assert_eq!(init.body, Bytes::from_static(b"init-1"));
    ok(&mut policy, now);

    let segment = put(&mut policy, now);
    assert_eq!(segment.file_name, "r1-1.m4s");
    ok(&mut policy, now);

    let playlist = put(&mut policy, now);
    let text = std::str::from_utf8(&playlist.body).unwrap();
    assert!(text.contains("#EXT-X-MAP:URI=\"r1-init.mp4\"\n"), "{text}");
    assert!(
        text.contains("#EXT-X-MAP:URI=\"r1-init-1.mp4\"\n"),
        "{text}"
    );
    assert!(text.contains("#EXT-X-DISCONTINUITY\n"), "{text}");
    assert!(!text.contains("#EXT-X-DISCONTINUITY-SEQUENCE:"), "{text}");
    assert!(text.contains("r1-0.m4s"), "{text}");
    assert!(text.contains("r1-1.m4s"), "{text}");
    assert_eq!(text.matches("#EXT-X-MAP:").count(), 2, "{text}");
}

#[test]
fn fmp4_window_advance_reports_discontinuity_sequence() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r1".into());
    policy.on_publish(&fmp4_snapshot(0..1, 2.0, b"init-0"), now);
    put(&mut policy, now);
    ok(&mut policy, now);
    put(&mut policy, now);
    ok(&mut policy, now);
    put(&mut policy, now);
    ok(&mut policy, now);

    policy.on_publish(&fmp4_snapshot(1..2, 2.0, b"init-1"), now);
    put(&mut policy, now); // init-1
    ok(&mut policy, now);
    let segment = put(&mut policy, now);
    assert_eq!(segment.target, UploadTarget::Segment { sequence: 1 });
    ok(&mut policy, now);
    put(&mut policy, now);
    ok(&mut policy, now);

    for index in 2..3u64 {
        policy.on_publish(&fmp4_snapshot(index..index + 1, 2.0, b"init-1"), now);
        let segment = put(&mut policy, now);
        assert_eq!(segment.target, UploadTarget::Segment { sequence: index });
        ok(&mut policy, now);
        put(&mut policy, now);
        ok(&mut policy, now);
    }
    policy.on_publish(&fmp4_snapshot(3..4, 2.0, b"init-1"), now);
    let segment = put(&mut policy, now);
    assert_eq!(segment.target, UploadTarget::Segment { sequence: 3 });
    ok(&mut policy, now);
    let playlist = put(&mut policy, now);
    let text = std::str::from_utf8(&playlist.body).unwrap();
    assert!(text.contains("#EXT-X-DISCONTINUITY-SEQUENCE:1\n"), "{text}");
    assert!(!text.contains("#EXT-X-DISCONTINUITY\n"), "{text}");
    assert!(text.contains("r1-1.m4s"), "{text}");
    assert!(text.contains("r1-2.m4s"), "{text}");
    assert!(text.contains("r1-3.m4s"), "{text}");
    assert!(!text.contains("r1-0.m4s"), "{text}");
    assert_eq!(text.matches("#EXT-X-MAP:").count(), 1, "{text}");
}

/// A late acknowledgement of the replaced init must not mark the new init
/// acknowledged or let media upload under it.
#[test]
fn a_stale_init_ack_does_not_acknowledge_a_changed_init() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r1".into());
    policy.on_publish(&fmp4_snapshot(0..1, 2.0, b"init-0"), now);
    let old = put(&mut policy, now);
    assert_eq!(old.target, UploadTarget::Init);
    assert_eq!(old.file_name, "r1-init.mp4");

    policy.on_publish(&fmp4_snapshot(1..2, 2.0, b"init-1"), now);
    assert_eq!(policy.next(now), Next::Wait(None));
    assert!(matches!(
        policy.on_result(UploadOutcome::Status(200), now),
        Some(ResultEffect::Acknowledged { .. })
    ));

    let init = put(&mut policy, now);
    assert_eq!(init.target, UploadTarget::Init);
    assert_eq!(init.file_name, "r1-init-1.mp4");
    assert_eq!(init.body, Bytes::from_static(b"init-1"));
    ok(&mut policy, now);

    let segment = put(&mut policy, now);
    assert_eq!(segment.target, UploadTarget::Segment { sequence: 1 });
    assert_eq!(segment.file_name, "r1-1.m4s");
}

/// A failed init upload is retried like a request; no media or playlist is
/// sent until the init is acknowledged.
#[test]
fn fmp4_init_retry_blocks_media_until_acknowledged() {
    let now = Instant::now();
    let mut policy = UploadPolicy::new("r1".into());
    policy.on_publish(&fmp4_snapshot(0..1, 2.0, b"init-0"), now);
    let init = put(&mut policy, now);
    assert_eq!(init.target, UploadTarget::Init);
    assert_eq!(
        policy.on_result(UploadOutcome::Status(503), now),
        Some(ResultEffect::WillRetry { attempts: 1 })
    );
    let Next::Wait(Some(until)) = policy.next(now) else {
        panic!("expected retry backoff");
    };
    let retry = put(&mut policy, until);
    assert_eq!(retry.target, UploadTarget::Init);
    assert_eq!(retry.file_name, "r1-init.mp4");
    assert!(retry.fresh_connection);
    let Some(ResultEffect::Acknowledged { .. }) =
        policy.on_result(UploadOutcome::Status(200), until)
    else {
        panic!("init retry should be acknowledged");
    };
    let segment = put(&mut policy, until);
    assert_eq!(segment.target, UploadTarget::Segment { sequence: 0 });
    assert_eq!(segment.file_name, "r1-0.m4s");
}
