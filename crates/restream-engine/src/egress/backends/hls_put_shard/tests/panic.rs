//! A panic while driving one HLS PUT output fails that output alone: the
//! shard thread and the other outputs on it keep uploading.

use std::os::fd::RawFd;

use super::*;
use crate::egress::backends::tcp::{TcpEgressPollError, TcpReadyLeaf};

/// The production poller, except that removing the connection `poison`
/// names panics, once: a panic inside one slot's visit, where a bug in its
/// connection or exchange handling would raise one.
struct PanickingPoller {
    inner: CompioTcpPoller,
    poison: Option<RawFd>,
}

impl RtmpReadinessPoller for PanickingPoller {
    fn ready_capacity(&self) -> usize {
        self.inner.ready_capacity()
    }

    fn start_connect(
        &mut self,
        peer_addr: SocketAddr,
        key: LeafKey,
        generation: u64,
        timeout: Duration,
    ) -> Result<TcpConnectAttempt, TcpEgressPollError> {
        self.inner
            .start_connect(peer_addr, key, generation, timeout)
    }

    fn register_connection(
        &mut self,
        fd: RawFd,
        key: LeafKey,
        generation: u64,
        stream: &CompioTcpStream,
    ) -> Result<(), TcpEgressPollError> {
        self.inner.register_connection(fd, key, generation, stream)
    }

    fn remove(&mut self, fd: RawFd) -> Result<(), TcpEgressPollError> {
        if self.poison == Some(fd) {
            self.poison = None;
            crate::test_support::with_expected_panic_suppressed(|| panic!("scripted slot panic"));
        }
        self.inner.remove(fd)
    }

    fn completion_counts(&self) -> (u64, u64) {
        self.inner.completion_counts()
    }

    fn poll_leaves(
        &mut self,
        timeout_ms: i32,
        ready: &mut Vec<TcpReadyLeaf>,
    ) -> Result<usize, TcpEgressPollError> {
        self.inner.poll_leaves(timeout_ms, ready)
    }

    fn wait_idle(
        &mut self,
        commands: &flume::Receiver<EgressCommand>,
        max_wait: Duration,
    ) -> Option<EgressShardIdleWake> {
        Some(self.inner.wait_idle(commands, max_wait))
    }
}

/// Two outputs on one shard; the first one's visit panics (its expired
/// connect is dropped through the poisoned poller). That output alone is
/// closed, reports the panic in its upload status and is marked for its
/// application task to retry; the other still uploads to its origin.
#[test]
fn a_panicking_slot_fails_alone_and_its_sibling_keeps_uploading() {
    let origin = Origin::start(|_, _| (201, false));
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_addr = silent.local_addr().unwrap();
    let store = Arc::new(HlsStore::new());
    store.push_segment(1.5, Bytes::from_static(b"segment-zero"));
    let mut backend = HlsPutShardBackend::new(
        PanickingPoller {
            inner: CompioTcpPoller::new(64).unwrap(),
            poison: None,
        },
        store,
        crate::egress::tls::rustls_client_config(),
        2,
    );
    let terminated = Arc::new(AtomicBool::new(false));
    let upload_status = Arc::new(Mutex::new(crate::egress::leaf::UploadStatus::default()));
    backend.on_command(EgressCommand::Add(OutputSpec {
        progress: EgressProgressSink {
            terminated_unexpectedly: Some(terminated.clone()),
            upload_status: Some(upload_status.clone()),
            ..Default::default()
        },
        ..hls_spec("panics", silent_addr.port())
    }));
    backend.on_command(EgressCommand::Add(hls_spec("sibling", origin.port)));
    let panicking = backend.by_output[&OutputId::new("panics")];
    let generation = backend.slots.get(panicking).unwrap().generation;
    let stream = match backend
        .poller
        .start_connect(silent_addr, panicking, generation, Duration::from_secs(5))
        .unwrap()
    {
        TcpConnectAttempt::Connected(stream) | TcpConnectAttempt::InProgress(stream) => stream,
    };
    backend.poller.poison = Some(stream.as_raw_fd());
    if let Some(slot) = backend.slots.get_mut(panicking) {
        slot.conn = Conn::Connecting {
            stream,
            deadline: Instant::now() - Duration::from_secs(1),
        };
    }
    let contained = crate::panic_boundary::contained_panics();

    backend.drive(panicking, Instant::now());

    assert!(backend.slots.get(panicking).is_none(), "the slot is closed");
    assert!(!backend.by_output.contains_key(&OutputId::new("panics")));
    assert!(terminated.load(Ordering::Acquire), "its task retries it");
    let failure = restream_sync::lock::lock(&upload_status)
        .last_failure
        .clone();
    assert!(
        failure
            .as_ref()
            .is_some_and(|(_, message)| message.contains("scripted slot panic")),
        "the status says why: {failure:?}"
    );
    assert!(crate::panic_boundary::contained_panics() > contained);

    let deadline = Instant::now() + Duration::from_secs(5);
    while origin.seen().is_empty() {
        assert!(Instant::now() < deadline, "the sibling never uploaded");
        backend.on_ready();
        backend.on_media_tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    backend.on_shutdown();
    drop(silent);
}
