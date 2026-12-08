use std::sync::Arc;

use crate::ingest_registry::IngestRegistration;
use crate::input_gate::{InputForwardState, InputPacketBoundary, InputTimestampMapper};
use restream_core::{MediaPacket, MediaType};
use restream_sync::standby_gop::StandbyGopCache;
use restream_sync::{RingBuffer, VideoConfigFollower};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecirculationPublishOutcome {
    pub units: usize,
    pub bytes: usize,
}

#[derive(Debug, Default)]
pub struct RecirculationInputPublisher {
    timestamp_mapper: InputTimestampMapper,
    standby_gop: StandbyGopCache,
    video_config: VideoConfigFollower,
    /// Reused publication batch, split where the source's configuration
    /// changes.
    pending: Vec<MediaPacket>,
}

impl RecirculationInputPublisher {
    /// Republish `units`, read from `source` starting at `first_sequence`,
    /// into `ring`, which a promotion moves to the ring that superseded it
    /// (a resize while this input was standby).
    pub fn publish(
        &mut self,
        source: &RingBuffer,
        first_sequence: usize,
        units: &[Arc<MediaPacket>],
        ring: &mut Arc<RingBuffer>,
        registration: &IngestRegistration,
    ) -> RecirculationPublishOutcome {
        if units.is_empty() {
            return RecirculationPublishOutcome::default();
        }

        let mut packets = units.iter().map(|packet| (**packet).clone()).collect();
        self.forward_packets(&mut packets, source, first_sequence, ring, registration)
    }

    fn forward_packets(
        &mut self,
        packets: &mut Vec<MediaPacket>,
        source: &RingBuffer,
        first_sequence: usize,
        ring: &mut Arc<RingBuffer>,
        registration: &IngestRegistration,
    ) -> RecirculationPublishOutcome {
        let first_keyframe = packets
            .iter()
            .position(|packet| packet.media_type == MediaType::Video && packet.is_keyframe);
        let boundary = if first_keyframe.is_some() {
            InputPacketBoundary::VideoKeyframe
        } else {
            InputPacketBoundary::Other
        };
        let last_sequence = first_sequence + packets.len() - 1;
        let (lease, sequenced) = if registration.gate.state() == InputForwardState::Active {
            let Some(lease) = registration.gate.try_enter(boundary) else {
                packets.clear();
                return RecirculationPublishOutcome::default();
            };
            (lease, true)
        } else {
            for packet in packets.drain(..) {
                self.standby_gop.push(packet);
            }
            let replay_boundary = if self.standby_gop.is_replay_ready() {
                InputPacketBoundary::ReplayReady
            } else {
                InputPacketBoundary::Other
            };
            let Some(lease) = registration.gate.try_enter(replay_boundary) else {
                return RecirculationPublishOutcome::default();
            };
            *packets = self.standby_gop.take_replay();
            (lease, false)
        };

        let activated = lease.activated();
        if activated || !sequenced {
            // Another selected producer may have resized the target ring
            // or changed its video configuration while this input was standby.
            RingBuffer::follow_to_current(ring);
            if activated {
                self.video_config.copy_latest_for_replay(source, ring);
            } else {
                self.video_config
                    .follow(source, last_sequence, ring, &mut self.pending);
            }
        }

        for (index, packet) in packets.iter_mut().enumerate() {
            self.timestamp_mapper.map_packet(
                packet,
                activated && index == 0,
                &registration.last_forwarded_dts,
            );
        }
        if let Some(last) = packets.iter().max_by_key(|packet| packet.dts) {
            InputTimestampMapper::record_forwarded(last, &registration.last_forwarded_dts);
        }
        let bytes = packets.iter().map(|packet| packet.payload.len()).sum();
        let units = packets.len();
        for (index, packet) in packets.drain(..).enumerate() {
            if sequenced && packet.media_type == MediaType::Video {
                self.video_config
                    .follow(source, first_sequence + index, ring, &mut self.pending);
            }
            self.pending.push(packet);
        }
        ring.push_drained_batch_capped(&mut self.pending);
        drop(lease);

        RecirculationPublishOutcome { units, bytes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    use arc_swap::ArcSwapOption;
    use bytes::Bytes;
    use tokio_util::sync::CancellationToken;

    use crate::input_gate::InputPacketGate;
    use restream_core::PayloadFormat;

    fn packet(media_type: MediaType, dts: i64, is_keyframe: bool) -> Arc<MediaPacket> {
        packet_with_payload(
            media_type,
            dts,
            is_keyframe,
            Bytes::from_static(&[1, 2, 3, 4]),
        )
    }

    fn packet_with_payload(
        media_type: MediaType,
        dts: i64,
        is_keyframe: bool,
        payload: Bytes,
    ) -> Arc<MediaPacket> {
        Arc::new(MediaPacket {
            media_type,
            format: PayloadFormat::Raw,
            is_keyframe,
            track_index: 0,
            pts: dts,
            dts,
            payload,
        })
    }

    fn registration(gate: Arc<InputPacketGate>, last_dts: i64) -> IngestRegistration {
        IngestRegistration {
            cancel_token: CancellationToken::new(),
            attempt_id: 1,
            input_id: "recirculated-input".to_string(),
            gate,
            last_forwarded_dts: Arc::new(AtomicI64::new(last_dts)),
            preview_ring: Arc::new(ArcSwapOption::empty()),
        }
    }

    #[test]
    fn recirculation_publisher_forwards_active_input_batch() {
        let mut ring = Arc::new(RingBuffer::new(16));
        let registration = registration(Arc::new(InputPacketGate::active()), i64::MIN);
        let mut publisher = RecirculationInputPublisher::default();
        let video = packet_with_payload(
            MediaType::Video,
            10,
            true,
            Bytes::from(vec![0x11, 0x12, 0x13, 0x14]),
        );
        let audio = packet_with_payload(
            MediaType::Audio,
            12,
            false,
            Bytes::from(vec![0x21, 0x22, 0x23, 0x24]),
        );

        let outcome = publisher.publish(
            &RingBuffer::new(1),
            0,
            &[video.clone(), audio.clone()],
            &mut ring,
            &registration,
        );

        assert_eq!(outcome, RecirculationPublishOutcome { units: 2, bytes: 8 });
        assert_eq!(registration.last_forwarded_dts.load(Ordering::Acquire), 12);
        let first = ring.read_at(0).unwrap();
        let second = ring.read_at(1).unwrap();
        assert_eq!(first.dts, 10);
        assert_eq!(second.dts, 12);
        assert_eq!(first.payload.as_ptr(), video.payload.as_ptr());
        assert_eq!(first.payload.len(), video.payload.len());
        assert_eq!(second.payload.as_ptr(), audio.payload.as_ptr());
        assert_eq!(second.payload.len(), audio.payload.len());
    }

    /// The target ring announces the source's configuration from the packet
    /// where the source changed it, not from the start of the batch.
    #[test]
    fn recirculation_publisher_copies_the_source_configuration_at_its_packet() {
        let source = RingBuffer::new(16);
        source.push(MediaPacket::clone(&packet(MediaType::Video, 0, false)));
        source.set_video_parameter_sets(vec![0, 0, 0, 1, 0x67, 0x42]);
        source.push(MediaPacket::clone(&packet(MediaType::Video, 40, true)));
        let units: Vec<_> = (0..2)
            .map(|sequence| source.read_at(sequence).unwrap())
            .collect();
        let mut ring = Arc::new(RingBuffer::new(16));
        let registration = registration(Arc::new(InputPacketGate::active()), i64::MIN);

        let outcome = RecirculationInputPublisher::default().publish(
            &source,
            0,
            &units,
            &mut ring,
            &registration,
        );

        assert_eq!(outcome.units, 2);
        let generations: Vec<u32> = (0..2)
            .map(|sequence| ring.frame_unit(sequence).unwrap().config_generation)
            .collect();
        assert_eq!(generations, [0, 1]);
        assert_eq!(
            ring.video_parameter_sets(),
            Some(vec![0, 0, 0, 1, 0x67, 0x42])
        );
    }

    #[test]
    fn recirculation_publisher_keeps_target_ring_bounded_when_reader_lags() {
        let mut ring = Arc::new(RingBuffer::new(2));
        let registration = registration(Arc::new(InputPacketGate::active()), i64::MIN);
        let mut publisher = RecirculationInputPublisher::default();

        let outcome = publisher.publish(
            &RingBuffer::new(1),
            0,
            &[
                packet(MediaType::Video, 10, true),
                packet(MediaType::Audio, 20, false),
                packet(MediaType::Video, 30, false),
                packet(MediaType::Audio, 40, false),
            ],
            &mut ring,
            &registration,
        );

        assert_eq!(
            outcome,
            RecirculationPublishOutcome {
                units: 4,
                bytes: 16
            }
        );
        assert_eq!(ring.get_write_idx(), 4);
        assert_eq!(ring.fill_and_capacity(), (2, 2));
        assert_eq!(ring.read_at(2).unwrap().dts, 30);
        assert_eq!(ring.read_at(3).unwrap().dts, 40);
    }

    #[test]
    fn recirculation_publisher_replays_standby_gop_on_promotion() {
        let mut ring = Arc::new(RingBuffer::new(16));
        let gate = Arc::new(InputPacketGate::standby());
        let registration = registration(gate.clone(), 100);
        let mut publisher = RecirculationInputPublisher::default();

        let standby = publisher.publish(
            &RingBuffer::new(1),
            0,
            &[
                packet(MediaType::Video, 10, true),
                packet(MediaType::Video, 20, false),
            ],
            &mut ring,
            &registration,
        );
        gate.arm_for_promotion();
        let promoted = publisher.publish(
            &RingBuffer::new(1),
            0,
            &[packet(MediaType::Audio, 30, false)],
            &mut ring,
            &registration,
        );

        assert_eq!(standby, RecirculationPublishOutcome::default());
        assert_eq!(
            promoted,
            RecirculationPublishOutcome {
                units: 3,
                bytes: 12
            }
        );
        let first = ring.read_at(0).unwrap();
        let second = ring.read_at(1).unwrap();
        let third = ring.read_at(2).unwrap();
        assert!(first.is_keyframe);
        assert_eq!(first.dts, 101);
        assert_eq!(second.dts, 111);
        assert_eq!(third.dts, 121);
        assert_eq!(registration.last_forwarded_dts.load(Ordering::Acquire), 121);
    }

    /// The target pipeline's ring was resized while this input was standby:
    /// the promotion replays into the ring that replaced it, not the sealed
    /// ring no reader follows anymore.
    #[test]
    fn recirculation_promotion_publishes_into_the_resized_ring() {
        let original = Arc::new(RingBuffer::new(16));
        let resized = Arc::new(RingBuffer::new(64));
        let mut ring = original.clone();
        let gate = Arc::new(InputPacketGate::standby());
        let registration = registration(gate.clone(), 100);
        let mut publisher = RecirculationInputPublisher::default();
        let source = RingBuffer::new(1);

        publisher.publish(
            &source,
            0,
            &[packet(MediaType::Video, 10, true)],
            &mut ring,
            &registration,
        );
        original.seal_and_forward(resized.clone());
        gate.arm_for_promotion();
        for dts in [20, 30] {
            publisher.publish(
                &source,
                0,
                &[packet(MediaType::Audio, dts, false)],
                &mut ring,
                &registration,
            );
        }

        assert!(Arc::ptr_eq(&ring, &resized));
        assert_eq!(
            original.get_write_idx(),
            0,
            "nothing reached the sealed ring"
        );
        assert_eq!(resized.get_write_idx(), 3);
    }

    #[test]
    fn recirculation_failback_restores_parameter_sets_on_the_resized_ring() {
        let a_sets = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce];
        let b_sets = [0, 0, 0, 1, 0x67, 0x64, 0, 0, 0, 1, 0x68, 0xef];
        let a_source = RingBuffer::new(16);
        let b_source = RingBuffer::new(16);
        a_source.set_video_parameter_sets(a_sets.to_vec());
        b_source.set_video_parameter_sets(b_sets.to_vec());
        let keyframe = |dts| MediaPacket {
            media_type: MediaType::Video,
            format: PayloadFormat::Flv,
            is_keyframe: true,
            track_index: 0,
            pts: dts,
            dts,
            payload: Bytes::from_static(&[0x17, 1, 0, 0, 0, 0, 0, 0, 1, 0x65]),
        };
        a_source.push(keyframe(0));
        b_source.push(keyframe(0));

        let mut a_target = Arc::new(RingBuffer::new(16));
        let mut b_target = a_target.clone();
        let a = registration(Arc::new(InputPacketGate::active()), i64::MIN);
        let b = registration(Arc::new(InputPacketGate::standby()), i64::MIN);
        let mut a_publisher = RecirculationInputPublisher::default();
        let mut b_publisher = RecirculationInputPublisher::default();
        a_publisher.publish(
            &a_source,
            0,
            &[a_source.read_at(0).unwrap()],
            &mut a_target,
            &a,
        );
        a.gate.demote();
        b.gate.arm_for_promotion();
        b_publisher.publish(
            &b_source,
            0,
            &[b_source.read_at(0).unwrap()],
            &mut b_target,
            &b,
        );

        let failback_sequence = b_target.get_write_idx();
        let resized = Arc::new(RingBuffer::new_continuing(64, failback_sequence));
        resized.seed_readable_tail_from(&b_target);
        b_target.seal_and_forward(resized.clone());
        assert_eq!(
            resized.video_parameter_sets().as_deref(),
            Some(b_sets.as_slice())
        );

        b.gate.demote();
        a.gate.arm_for_promotion();
        a_source.push(keyframe(40));
        a_publisher.publish(
            &a_source,
            1,
            &[a_source.read_at(1).unwrap()],
            &mut a_target,
            &a,
        );

        let config_at = |sequence| {
            resized
                .track_config_at(sequence, MediaType::Video, 0)
                .unwrap()
                .unwrap()
        };
        let promoted = config_at(failback_sequence);
        let previous = config_at(failback_sequence - 1);
        assert_eq!(promoted.bytes.as_ref(), a_sets);
        assert_eq!(previous.bytes.as_ref(), b_sets);
        assert!(promoted.generation > previous.generation);
    }
}
