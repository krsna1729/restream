//! Loom model-checks for the MoQ origin's cross-thread hand-offs
//! (`crates/restream-engine/src/moq/origin/mod.rs`):
//!
//! - **Viewer cap.** `ViewerSlots::try_acquire` is a load + CAS loop that
//!   refuses at `max`; a `ViewerSlot` drop is an `AcqRel` decrement. Listener
//!   threads may admit concurrently: no interleaving admits past `max`, and
//!   every release frees its slot.
//! - **Viewer retirement.** One atomic packs the viewer count and the
//!   last-viewer retire bit. A transport-thread last viewer sets the bit
//!   before its one-slot retire wake reaches the owner; all retiring
//!   generations share that one process-wide wake channel. A concurrent attach
//!   either joins before that retirement (leaving the generation alive) or
//!   sees the bit and installs a fresh generation. The owner drains every
//!   retired generation in one pass and either observes the retire bits
//!   before waiting or receives a queued wake, never waiting on an empty
//!   channel after retirement.
//! - **Ring → pump wake.** The ring's publisher (a Tokio or ingest thread)
//!   advances the write index, then wakes the origin's pump through a
//!   one-slot channel whose `try_send` drops the wake when a token is already
//!   queued. The pump reads the ring to empty, then waits for a token. A
//!   publication after the read leaves a token behind, so no interleaving
//!   strands published data (loom's deadlock detector catches a pump asleep
//!   with nothing left to wake it).
//!
//! The model mirrors the primitives rather than importing them (std atomics
//! vs loom atomics), matching the repository's loom convention: keep it in
//! sync with `ViewerSlots`, `ViewerCount`, `OriginSession::drop`,
//! `ChannelWake` and `pump` in the origin module.
#![allow(clippy::disallowed_methods)] // test code: raw std locks are fine

#[cfg(loom)]
mod loom_tests {
    use loom::sync::atomic::{AtomicUsize, Ordering};
    use loom::sync::{Arc, Condvar, Mutex};
    use loom::thread;

    /// Mirror of `ViewerSlots::try_acquire`: returns the count it took.
    fn try_acquire(in_use: &AtomicUsize, max: usize) -> Option<usize> {
        let mut current = in_use.load(Ordering::Acquire);
        loop {
            if current >= max {
                return None;
            }
            match in_use.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(current + 1),
                Err(actual) => current = actual,
            }
        }
    }

    /// Mirror of `ViewerSlot::drop`.
    fn release(in_use: &AtomicUsize) {
        in_use.fetch_sub(1, Ordering::AcqRel);
    }

    #[test]
    fn concurrent_admissions_never_pass_the_cap_and_releases_free_slots() {
        loom::model(|| {
            const MAX: usize = 1;
            let in_use = Arc::new(AtomicUsize::new(0));
            let admitted = Arc::new(AtomicUsize::new(0));
            let viewers: Vec<_> = (0..2)
                .map(|_| {
                    let in_use = in_use.clone();
                    let admitted = admitted.clone();
                    thread::spawn(move || {
                        if let Some(taken) = try_acquire(&in_use, MAX) {
                            assert!(taken <= MAX, "admitted past the cap");
                            admitted.fetch_add(1, Ordering::Relaxed);
                            release(&in_use);
                        }
                    })
                })
                .collect();
            if let Some(taken) = try_acquire(&in_use, MAX) {
                assert!(taken <= MAX, "admitted past the cap");
                admitted.fetch_add(1, Ordering::Relaxed);
                release(&in_use);
            }
            for viewer in viewers {
                viewer.join().unwrap();
            }
            assert_eq!(in_use.load(Ordering::Acquire), 0, "a slot leaked");
            assert!(admitted.load(Ordering::Relaxed) >= 1, "nobody was admitted");
        });
    }

    #[test]
    fn a_full_cap_refuses_until_a_release() {
        loom::model(|| {
            let in_use = Arc::new(AtomicUsize::new(1));
            let leaver = {
                let in_use = in_use.clone();
                thread::spawn(move || release(&in_use))
            };
            let first = try_acquire(&in_use, 1);
            leaver.join().unwrap();
            match first {
                // Admitted after the release: the slot is taken again.
                Some(taken) => assert_eq!((taken, in_use.load(Ordering::Acquire)), (1, 1)),
                // Refused before it: the release is visible now.
                None => assert_eq!(try_acquire(&in_use, 1), Some(1)),
            }
        });
    }

    const RETIRED: usize = usize::MAX ^ (usize::MAX >> 1);
    const COUNT_MASK: usize = usize::MAX >> 1;

    /// Mirror of `ViewerCount::try_join`.
    fn try_join(state: &AtomicUsize) -> bool {
        let mut current = state.load(Ordering::Acquire);
        loop {
            if current & RETIRED != 0 {
                return false;
            }
            match state.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Mirror of `ViewerCount::leave`.
    fn leave(state: &AtomicUsize) -> bool {
        let mut current = state.load(Ordering::Acquire);
        loop {
            let count = current & COUNT_MASK;
            debug_assert!(count > 0, "viewer count underflow");
            let remaining = count.saturating_sub(1);
            let next = if remaining == 0 {
                RETIRED
            } else {
                remaining | (current & RETIRED)
            };
            match state.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return remaining == 0,
                Err(actual) => current = actual,
            }
        }
    }

    #[test]
    fn a_concurrent_attach_never_joins_a_retiring_generation() {
        loom::model(|| {
            let state = Arc::new(AtomicUsize::new(1));
            let leaver = {
                let state = state.clone();
                thread::spawn(move || leave(&state))
            };
            let joiner = {
                let state = state.clone();
                thread::spawn(move || try_join(&state))
            };
            let joined = joiner.join().unwrap();
            let retired = leaver.join().unwrap();
            let final_state = state.load(Ordering::Acquire);
            if joined {
                assert!(!retired, "an attach prevents last-viewer retirement");
                assert_eq!(
                    final_state, 1,
                    "the old viewer left and the joined viewer remains"
                );
            } else {
                assert!(retired, "the old viewer was the last");
                assert_eq!(final_state & RETIRED, RETIRED);
                assert_eq!(final_state & COUNT_MASK, 0);
            }
        });
    }

    #[test]
    fn the_owner_drains_two_retiring_generations_on_one_shared_wake() {
        loom::model(|| {
            let generations = [Arc::new(AtomicUsize::new(1)), Arc::new(AtomicUsize::new(1))];
            let token = Arc::new((Mutex::new(false), Condvar::new()));
            let leaver = {
                let first = generations[0].clone();
                let second = generations[1].clone();
                let token = token.clone();
                thread::spawn(move || {
                    for state in [first, second] {
                        if leave(&state) {
                            // Flag first, then the shared coalescing wake.
                            let (queued, ready) = &*token;
                            let mut queued = queued.lock().unwrap();
                            if !*queued {
                                *queued = true;
                                ready.notify_one();
                            }
                        }
                    }
                })
            };
            let mut retired = [false; 2];
            loop {
                for (index, state) in generations.iter().enumerate() {
                    if !retired[index]
                        && state.fetch_and(COUNT_MASK, Ordering::AcqRel) & RETIRED != 0
                    {
                        retired[index] = true;
                    }
                }
                if retired.iter().all(|done| *done) {
                    break;
                }
                let (queued, ready) = &*token;
                let mut queued = queued.lock().unwrap();
                while !*queued {
                    queued = ready.wait(queued).unwrap();
                }
                *queued = false;
            }
            leaver.join().unwrap();
            assert!(retired.into_iter().all(|done| done));
            for state in &generations {
                assert_eq!(state.load(Ordering::Acquire) & COUNT_MASK, 0);
            }
        });
    }

    #[test]
    fn the_last_viewer_wake_is_not_lost_to_a_pending_one_slot_token() {
        loom::model(|| {
            let state = Arc::new(AtomicUsize::new(1));
            let token = Arc::new((Mutex::new(true), Condvar::new()));
            let leaver = {
                let state = state.clone();
                let token = token.clone();
                thread::spawn(move || {
                    if leave(&state) {
                        // Flag first, then the coalesced one-slot wake.
                        let (queued, ready) = &*token;
                        let mut queued = queued.lock().unwrap();
                        if !*queued {
                            *queued = true;
                            ready.notify_one();
                        }
                    }
                })
            };
            loop {
                if state.load(Ordering::Acquire) & RETIRED != 0 {
                    break;
                }
                let (queued, ready) = &*token;
                let mut queued = queued.lock().unwrap();
                while !*queued {
                    queued = ready.wait(queued).unwrap();
                }
                *queued = false;
            }
            leaver.join().unwrap();
            assert!(
                state.load(Ordering::Acquire) & RETIRED != 0,
                "the owner observed the last viewer's retirement"
            );
        });
    }

    /// Mirror of the ring write index plus the `flume::bounded(1)` wake
    /// channel (`token`): `try_send` sets it unless set; `recv` waits for it
    /// and takes it.
    struct WakeModel {
        head: AtomicUsize,
        token: Mutex<bool>,
        ready: Condvar,
    }

    impl WakeModel {
        /// Ring publication, then `ChannelWake::wake`.
        fn publish(&self, head: usize) {
            self.head.store(head, Ordering::Release);
            let mut token = self.token.lock().unwrap();
            if !*token {
                *token = true;
                self.ready.notify_one();
            }
        }

        /// `recv_async`: sleep until a token is queued, then take it.
        fn recv(&self) {
            let mut token = self.token.lock().unwrap();
            while !*token {
                token = self.ready.wait(token).unwrap();
            }
            *token = false;
        }
    }

    #[test]
    fn the_pump_never_sleeps_on_published_data() {
        loom::model(|| {
            const LAST: usize = 2;
            let model = Arc::new(WakeModel {
                head: AtomicUsize::new(0),
                token: Mutex::new(false),
                ready: Condvar::new(),
            });
            let publisher = {
                let model = model.clone();
                thread::spawn(move || {
                    for head in 1..=LAST {
                        model.publish(head);
                    }
                })
            };
            // The pump: read to the head (`Pump::Sent`), wait when empty.
            let mut cursor = 0;
            while cursor < LAST {
                let head = model.head.load(Ordering::Acquire);
                if head > cursor {
                    cursor = head;
                } else {
                    model.recv();
                }
            }
            publisher.join().unwrap();
            assert_eq!(cursor, LAST);
        });
    }
}
