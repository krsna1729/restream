//! A faulted family Owner is disposed once: its retained protocol storage is
//! released, it stops reporting runnable work, and the family stays closed.

use super::super::*;
use super::support::*;
use crate::egress::command::FeedId;
use bytes::Bytes;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// A faulted Owner never runs protocol maintenance again, so anything retired
/// into it would hold its windows and keep reporting runnable work for the
/// life of the shard. The batch that observes the fault fails the family and
/// disposes its Owner; the family stays closed for admission.
#[test]
fn a_faulted_family_is_disposed_once_and_stays_closed() {
    let sink = SinkPeer::v4();
    let mut harness = Harness::new();
    let unit = Bytes::from(vec![0x47u8; 16 * 1316]);
    harness.add_resolved(srt_spec("out", 1, &url_for(sink.addr)), vec![sink.addr]);
    assert!(
        harness.feed_until(&unit, Duration::from_secs(10), |_| sink.payloads() >= 5),
        "the output delivers before the fault"
    );

    // The canonical teardown marks the engine faulted once it is quiescent:
    // exactly the state `service` reports as `newly_faulted`.
    assert!(
        harness.backend.owners.shutdown(Duration::from_secs(5)),
        "an idle family Owner tears down inside its bound"
    );
    assert!(
        harness.backend.owners.fault(AddressFamily::V4).is_some(),
        "the family Owner latched its fault"
    );

    let _ = harness.backend.begin_batch();

    assert!(
        harness.backend.owners.owner(AddressFamily::V4).is_none(),
        "the faulted Owner is dropped, not serviced for the life of the shard"
    );
    assert!(
        harness.backend.callers.is_empty(),
        "the family has no leaves"
    );
    assert!(
        !harness.backend.owners.service().work_remaining,
        "a disposed family reports no runnable work"
    );

    let request = egress_connect_spec(&url_for(sink.addr), Duration::from_secs(5))
        .connect_request(&[sink.addr])
        .expect("a single peer builds a direct request");
    let refused = harness
        .backend
        .owners
        .connect(request)
        .expect_err("a disposed family admits nothing");
    assert!(refused.contains("faulted"), "{refused}");

    let mut metrics = ShardMetrics::default();
    harness.backend.owners.observe(&mut metrics);
    let row = metrics.srt_owners[AddressFamily::V4.index()];
    assert!(
        row.present && row.faulted,
        "the disposed family keeps reporting its fault: {row:?}"
    );
    assert!(
        !harness.backend.owners.has_owner(),
        "a quiescent disposal leaves nothing for the shard to drive"
    );
}

/// A faulted Owner must not terminate a different feed's shard backend.
#[test]
fn an_srt_owner_fault_leaves_another_feed_delivering() {
    let faulted_sink = SinkPeer::v4();
    let healthy_sink = SinkPeer::v4();
    let mut faulted = Harness::new();
    let mut healthy = Harness::new();
    let (faulted_spec, faulted_flag) = srt_spec_with_flag("out-a", 1, &url_for(faulted_sink.addr));
    let (mut healthy_spec, healthy_flag) =
        srt_spec_with_flag("out-b", 1, &url_for(healthy_sink.addr));
    healthy_spec.feed = FeedId::new("feed-srt-sibling");
    faulted.add_resolved(faulted_spec, vec![faulted_sink.addr]);
    healthy.add_resolved(healthy_spec, vec![healthy_sink.addr]);
    let unit = Bytes::from(vec![0x47u8; 1316]);
    let timeout = Duration::from_secs(10);
    assert!(
        faulted.feed_until(&unit, timeout, |_| faulted_sink.payloads() >= 5),
        "the first feed delivers before the fault"
    );
    assert!(
        healthy.feed_until(&unit, timeout, |_| healthy_sink.payloads() >= 5),
        "the other feed delivers before the fault"
    );

    assert!(faulted.backend.owners.shutdown(Duration::from_secs(5)));
    assert!(faulted.backend.owners.fault(AddressFamily::V4).is_some());
    let _ = faulted.backend.begin_batch();
    assert!(faulted_flag.load(Ordering::Acquire));

    // Only this feed publishes the new tag, and only after the first
    // backend handles its fault. Old queued traffic cannot pass the check.
    let post_fault = Bytes::from(vec![0x48u8; 1316]);
    assert!(
        healthy.feed_until(&post_fault, timeout, |_| {
            healthy_sink.stats.last_payload_tag.load(Ordering::Acquire) == 0x48
        }),
        "the other feed delivers newly published data after the first Owner faults"
    );
    assert!(!healthy_flag.load(Ordering::Acquire));
}

/// A family whose disposal is still pending must keep the shard driving its
/// runtime — that is what discharges the cleanup — and must be collected by a
/// due service visit, with admission closed the whole time.
#[test]
fn a_pending_disposal_keeps_the_shard_driving_and_is_collected() {
    let sink = SinkPeer::v4();
    let mut harness = Harness::new();
    let unit = Bytes::from(vec![0x47u8; 16 * 1316]);
    harness.add_resolved(srt_spec("out", 1, &url_for(sink.addr)), vec![sink.addr]);
    assert!(
        harness.feed_until(&unit, Duration::from_secs(10), |_| sink.payloads() >= 5),
        "the output delivers before the fault"
    );

    // A real teardown miss needs a hung RX stop or kernel-owned sends, which a
    // harness cannot produce, so the pending state is injected here: the park
    // bound, the wake, the retry and the release below are all production.
    harness
        .backend
        .owners
        .force_disposal_pending(AddressFamily::V4);
    assert!(
        harness.backend.owners.has_owner(),
        "a pending disposal keeps the shard's runtime driven"
    );
    assert!(
        harness.backend.owners.park_bound(Duration::from_secs(10)) <= Duration::from_millis(250),
        "a pending disposal bounds the shard's park by its retry deadline"
    );

    let request = egress_connect_spec(&url_for(sink.addr), Duration::from_secs(5))
        .connect_request(&[sink.addr])
        .expect("a single peer builds a direct request");
    let refused = harness
        .backend
        .owners
        .connect(request)
        .expect_err("a closed family admits nothing while its Owner is torn down");
    assert!(refused.contains("faulted"), "{refused}");

    assert!(
        harness.pump(Duration::from_secs(10), |backend| !backend
            .owners
            .disposal_pending(AddressFamily::V4)),
        "the due retry collects the Owner"
    );
    assert!(
        harness.backend.owners.owner(AddressFamily::V4).is_none(),
        "the collected Owner is released"
    );
    assert!(
        !harness.backend.owners.has_owner(),
        "a collected disposal leaves nothing for the shard to drive"
    );

    let request = egress_connect_spec(&url_for(sink.addr), Duration::from_secs(5))
        .connect_request(&[sink.addr])
        .expect("a single peer builds a direct request");
    let refused = harness
        .backend
        .owners
        .connect(request)
        .expect_err("the family stays closed after collection");
    assert!(refused.contains("faulted"), "{refused}");
}
