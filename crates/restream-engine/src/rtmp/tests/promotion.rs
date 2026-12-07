/// An RTMP publisher's owner-side media state, as `ingest::control` builds
/// it, for a standby input publishing into `ring` after a source that
/// forwarded up to DTS 1000.
fn standby_publisher_media(
    gate: &Arc<crate::input_gate::InputPacketGate>,
    ring: Arc<RingBuffer>,
) -> super::ingest_media::RtmpPublisherMedia {
    super::ingest_media::RtmpPublisherMedia {
        registration: crate::ingest_registry::IngestRegistration {
            cancel_token: CancellationToken::new(),
            attempt_id: 1,
            input_id: "standby".to_string(),
            gate: gate.clone(),
            last_forwarded_dts: Arc::new(std::sync::atomic::AtomicI64::new(1_000)),
            preview_ring: Arc::new(arc_swap::ArcSwapOption::empty()),
        },
        ring,
        bytes_received: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        first_media_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        ingest_metrics: Arc::new(crate::stage_metrics::StageMetrics::new()),
        last_progress_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        keyframe_times: Arc::new(std::sync::Mutex::new(Vec::new())),
        video_sequence_header: Arc::new(std::sync::Mutex::new(None)),
        audio_sequence_header: Arc::new(std::sync::Mutex::new(None)),
        timestamp_mapper: crate::input_gate::InputTimestampMapper::default(),
        standby_gop: restream_sync::standby_gop::StandbyGopCache::default(),
        video_probed: false,
        audio_probed: false,
    }
}

fn flv_keyframe(tag: u8) -> bytes::Bytes {
    bytes::Bytes::from(vec![0x17, 0x01, 0, 0, 0, 0, 0, 0, 1, 0x65, tag])
}

fn flv_interframe() -> bytes::Bytes {
    bytes::Bytes::from(vec![0x27, 0x01, 0, 0, 0, 0, 0, 0, 1, 0x41])
}

/// Cache a standby GOP (sequence header, keyframe, interframe), arm the
/// gate, and send the interframe that promotes it.
fn promote_standby(media: &mut super::ingest_media::RtmpPublisherMedia, between: impl FnOnce()) {
    let _ = media.on_video(bytes::Bytes::from_static(&AVC_SEQUENCE_HEADER), 0);
    let _ = media.on_video(flv_keyframe(1), 40);
    let _ = media.on_video(flv_interframe(), 80);
    between();
    media.registration.gate.arm_for_promotion();
    let _ = media.on_video(flv_interframe(), 120);
}

/// A standby publisher caches its GOP on the owner; once the gate is armed
/// for promotion, the next complete GOP is replayed with the sequence headers
/// first, and its keyframe times are recorded.
#[test]
fn standby_publisher_promotes_with_headers_before_the_cached_gop() {
    let gate = Arc::new(crate::input_gate::InputPacketGate::standby());
    let ring = Arc::new(RingBuffer::new(64));
    let mut media = standby_publisher_media(&gate, ring.clone());

    promote_standby(&mut media, || {
        assert_eq!(ring.get_write_idx(), 0, "standby publishes nothing");
    });

    let published: Vec<_> = (0..ring.get_write_idx())
        .map(|index| ring.read_at(index).unwrap())
        .collect();
    assert!(published.len() >= 3, "{} packets", published.len());
    assert_eq!(
        published[0].payload.as_ref(),
        &AVC_SEQUENCE_HEADER[..],
        "the sequence header precedes the replayed GOP"
    );
    let first_media = published.iter().position(|packet| packet.is_keyframe).unwrap();
    assert!(published[first_media].dts > published[0].dts);
    assert!(
        published
            .windows(2)
            .all(|pair| pair[0].dts <= pair[1].dts),
        "replayed in DTS order"
    );
    assert!(published.iter().all(|packet| packet.media_type == MediaType::Video));
    assert!(!media.keyframe_times.lock().unwrap().is_empty());
}

/// The shared ring was resized (sealed and forwarded) while this publisher
/// was standby: its promotion replays into the ring that replaced it, and
/// later media follows, rather than into the sealed ring nobody reads.
#[test]
fn standby_promotion_publishes_into_the_resized_ring() {
    let gate = Arc::new(crate::input_gate::InputPacketGate::standby());
    let original = Arc::new(RingBuffer::new(16));
    let resized = Arc::new(RingBuffer::new(64));
    let mut media = standby_publisher_media(&gate, original.clone());

    promote_standby(&mut media, || original.seal_and_forward(resized.clone()));
    let _ = media.on_video(flv_interframe(), 160);

    assert_eq!(original.get_write_idx(), 0, "nothing reached the sealed ring");
    assert!(Arc::ptr_eq(&media.ring, &resized));
    let published: Vec<_> = (0..resized.get_write_idx())
        .filter_map(|index| resized.read_at(index))
        .collect();
    assert_eq!(published[0].payload.as_ref(), &AVC_SEQUENCE_HEADER[..]);
    assert!(published.iter().any(|packet| packet.is_keyframe));
    assert_eq!(published.last().map(|packet| packet.dts), Some(1_121));
}

/// A promoted publisher's ring carries the parameter sets of its cached
/// sequence header, as an active publisher's does once it sends one: a
/// reader that joins after the promotion (HLS, TS egress) can decode.
#[test]
fn standby_promotion_sets_the_rings_parameter_sets_from_the_cached_header() {
    let gate = Arc::new(crate::input_gate::InputPacketGate::standby());
    let ring = Arc::new(RingBuffer::new(64));
    let mut media = standby_publisher_media(&gate, ring.clone());

    promote_standby(&mut media, || {});

    assert_eq!(
        ring.video_parameter_sets(),
        flv_config_annexb_parameter_sets(&AVC_SEQUENCE_HEADER),
    );
    assert!(ring.video_parameter_sets().is_some());
}
