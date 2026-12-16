use super::*;

fn staged(buffers: &mut IoBuffers) -> Vec<Bytes> {
    buffers.seal_copied();
    std::mem::take(&mut buffers.outgoing)
}

#[test]
fn staging_keeps_wire_order_and_shares_large_payload_without_copying() {
    let mut buffers = IoBuffers::default();
    let payload = Bytes::from(vec![7_u8; 4096]);
    buffers.stage_copy(b"hd1");
    buffers.stage_share(payload.clone());
    buffers.stage_copy(b"hd2");
    buffers.stage_share(Bytes::from_static(b"tiny"));
    buffers.stage_copy(b"hd3");
    let segments = staged(&mut buffers);

    let wire: Vec<u8> = segments.iter().flat_map(|s| s.iter().copied()).collect();
    let mut expected = b"hd1".to_vec();
    expected.extend_from_slice(&payload);
    expected.extend_from_slice(b"hd2tinyhd3");
    assert_eq!(wire, expected);
    assert_eq!(segments.len(), 3, "run, shared payload, run");
    assert_eq!(
        segments[1].as_ptr(),
        payload.as_ptr(),
        "large payload is sent from its own buffer"
    );
}

/// A message staged in prefixes stays open (its sends carry MSG_MORE)
/// until its last byte is staged; plain shared writes never open one.
#[test]
fn a_message_is_open_until_its_last_byte_is_staged() {
    let buffers = IoBuffers::new();
    let mut buffers = buffers.borrow_mut();
    buffers.transmit_capacity = 1000;
    let body = Bytes::from(vec![1_u8; 1500]);
    let parts = [TxPart::Copy(b"head"), TxPart::Share(body.clone())];
    assert_eq!(buffers.stage_parts(&parts, true).unwrap(), 1000);
    assert!(buffers.message_open);
    buffers.pending_write_bytes = 0; // the worker sent the first batch
    let rest = [TxPart::Share(body.slice(996..))];
    assert_eq!(buffers.stage_parts(&rest, true).unwrap(), 504);
    assert!(!buffers.message_open, "the last byte is staged");
    buffers.pending_write_bytes = 0;
    buffers.stage_parts(&parts, false).unwrap();
    assert!(!buffers.message_open, "a plain write never opens a message");
}

/// However large the TX bound, one batch stays within `UIO_MAXIOV`
/// iovecs, or every send of it would fail with EINVAL.
#[test]
fn a_large_tx_bound_still_keeps_a_batch_within_the_iovec_limit() {
    let buffers = IoBuffers::new();
    let mut buffers = buffers.borrow_mut();
    buffers.transmit_capacity = 64 * 1024 * 1024;
    let slice = Bytes::from(vec![2_u8; SHARE_MIN_BYTES]);
    let parts: Vec<TxPart<'_>> = (0..2 * MAX_WRITE_SEGMENTS)
        .flat_map(|_| [TxPart::Copy(b"h"), TxPart::Share(slice.clone())])
        .collect();
    let count = buffers.stage_parts(&parts, false).unwrap();
    assert!(
        count
            < parts
                .iter()
                .map(|part| part.as_slice().len())
                .sum::<usize>()
    );
    let segments = staged(&mut buffers);
    assert!(
        segments.len() <= MAX_WRITE_SEGMENTS,
        "{} segments in one batch",
        segments.len()
    );
}

#[test]
fn consume_segments_drops_written_segments_and_advances_a_partial_one() {
    let mut segments = vec![
        Bytes::from_static(b"abc"),
        Bytes::from_static(b"defg"),
        Bytes::from_static(b"hi"),
    ];
    consume_segments(&mut segments, 3);
    assert_eq!(
        segments,
        vec![Bytes::from_static(b"defg"), Bytes::from_static(b"hi")]
    );
    consume_segments(&mut segments, 2);
    assert_eq!(
        segments,
        vec![Bytes::from_static(b"fg"), Bytes::from_static(b"hi")]
    );
    consume_segments(&mut segments, 4);
    assert!(segments.is_empty());
}

/// `stage_receive`'s four outcomes: a pre-kTLS poll that read nothing
/// re-arms and retries without a protocol visit; bytes keep their kTLS
/// record type; an error reaches the protocol once; zero bytes are EOF.
#[test]
fn stage_receive_retries_stages_fails_once_and_ends() {
    let mut out = [0_u8; 8];
    let mut buffers = IoBuffers::default();
    assert!(!buffers.receive_armed);
    assert!(buffers.stage_receive(None, None) == ReceiveStep::Retry);
    assert!(buffers.receive_armed);
    assert!(!buffers.has_buffered_receive());

    buffers.ktls_active = true;
    assert!(buffers.stage_receive(Some(Ok(b"abc")), Some(22)) == ReceiveStep::Continue);
    assert_eq!(buffers.record_type, Some((3, 22)));
    assert_eq!(buffers.read_record(&mut out).unwrap(), (3, 22));
    assert_eq!(&out[..3], b"abc");
    assert_eq!(buffers.record_type, None);

    let reset = io::Error::new(io::ErrorKind::ConnectionReset, "reset");
    assert!(buffers.stage_receive(Some(Err(reset)), None) == ReceiveStep::Stop);
    assert!(buffers.receive_closed());
    let error = buffers.read(&mut out).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    assert_eq!(error.to_string(), "reset");
    assert_eq!(
        buffers.read(&mut out).unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "the stored error is reported once"
    );

    let mut buffers = IoBuffers::default();
    assert!(buffers.stage_receive(Some(Ok(&[])), None) == ReceiveStep::Stop);
    assert!(buffers.receive_closed());
    assert_eq!(
        buffers.read(&mut out).unwrap(),
        0,
        "EOF reads as zero bytes"
    );
}

/// Production control-record staging is a dedicated, exclusive unit: it
/// cannot be queued behind in-flight bytes, becomes a `TxBatch::Control`,
/// and a transmit failure settles the pending count and exposes the error.
#[test]
fn control_record_staging_is_exclusive_and_failure_settles_in_flight_bytes() {
    let shared = IoBuffers::new();
    let mut buffers = shared.borrow_mut();
    assert_eq!(buffers.write_copied(b"data").unwrap(), 4);
    let error = buffers.write_control_record(b"hello", 22).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    let mut segments = Vec::new();
    let _ = buffers.take_staged(&mut segments);
    buffers.complete_transmit(4);
    assert_eq!(buffers.write_control_record(b"hello", 22).unwrap(), 5);

    let mut output = Vec::new();
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match buffers.poll_take_transmit(&mut context, &mut output) {
        std::task::Poll::Ready(TxBatch::Control { bytes, record_type }) => {
            assert_eq!(&bytes[..], b"hello");
            assert_eq!(record_type, 22);
        }
        _ => panic!("control record was not taken as TxBatch::Control"),
    }
    assert_eq!(buffers.pending_write_bytes, 5);
    let error = io::Error::new(io::ErrorKind::ConnectionReset, "send failed");
    buffers.fail_transmit(&error);
    assert_eq!(buffers.pending_write_bytes, 0);
    assert!(buffers.control_record.is_none());
    assert_eq!(
        buffers.stored_error().unwrap_err().to_string(),
        "send failed"
    );
}

fn runtime_control_pair() -> (
    compio::runtime::Runtime,
    std::rc::Rc<compio::net::TcpStream>,
    std::net::TcpStream,
    i32,
) {
    let runtime = compio::runtime::Runtime::new().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let client = std::net::TcpStream::connect(address).unwrap();
    let (peer, _) = listener.accept().unwrap();
    client.set_nonblocking(true).unwrap();
    let stream = runtime
        .enter(|| compio::net::TcpStream::from_std(client))
        .unwrap();
    let fd = {
        use std::os::fd::AsRawFd;
        stream.as_raw_fd()
    };
    (runtime, std::rc::Rc::new(stream), peer, fd)
}

#[test]
fn transmit_worker_sends_control_record_and_completes_pending_bytes() {
    let (runtime, stream, mut peer, fd) = runtime_control_pair();
    let buffers = IoBuffers::new();
    assert_eq!(
        buffers
            .borrow_mut()
            .write_control_record(b"hello", 22)
            .unwrap(),
        5
    );
    let (events_tx, events_rx) = flume::bounded(4);
    let event = crate::egress::backends::tcp::TcpReadyLeaf {
        fd,
        key: crate::egress::leaf_arena::LeafKey::for_test(1, 0),
        generation: 1,
        readable: false,
        writable: false,
    };
    let (abort, registration) = futures_util::future::AbortHandle::new_pair();
    let task = runtime.enter(|| {
        compio::runtime::spawn(futures_util::future::Abortable::new(
            transmit_worker(stream, buffers.clone(), events_tx, event),
            registration,
        ))
    });
    runtime.block_on(async {
        events_rx.recv_async().await.unwrap();
    });
    use std::io::Read;
    peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut received = [0_u8; 5];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"hello");
    assert_eq!(buffers.borrow().pending_write_bytes, 0);
    assert!(buffers.borrow().control_record.is_none());
    assert!(buffers.borrow().stored_error().is_ok());
    abort.abort();
    let _ = runtime.block_on(task);
}

#[test]
fn transmit_worker_control_send_failure_surfaces_error_and_settles_pending_bytes() {
    let runtime = compio::runtime::Runtime::new().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let client = std::net::TcpStream::connect(address).unwrap();
    let (_peer, _) = listener.accept().unwrap();
    client.shutdown(std::net::Shutdown::Write).unwrap();
    client.set_nonblocking(true).unwrap();
    let stream = runtime
        .enter(|| compio::net::TcpStream::from_std(client))
        .unwrap();
    let fd = {
        use std::os::fd::AsRawFd;
        stream.as_raw_fd()
    };
    let stream = std::rc::Rc::new(stream);
    let buffers = IoBuffers::new();
    assert_eq!(
        buffers
            .borrow_mut()
            .write_control_record(b"hello", 22)
            .unwrap(),
        5
    );
    let (events_tx, events_rx) = flume::bounded(4);
    let event = crate::egress::backends::tcp::TcpReadyLeaf {
        fd,
        key: crate::egress::leaf_arena::LeafKey::for_test(2, 0),
        generation: 1,
        readable: false,
        writable: false,
    };
    let (abort, registration) = futures_util::future::AbortHandle::new_pair();
    let task = runtime.enter(|| {
        compio::runtime::spawn(futures_util::future::Abortable::new(
            transmit_worker(stream, buffers.clone(), events_tx, event),
            registration,
        ))
    });
    runtime.block_on(async {
        events_rx.recv_async().await.unwrap();
    });
    assert_eq!(buffers.borrow().pending_write_bytes, 0);
    assert!(buffers.borrow().control_record.is_none());
    assert!(buffers.borrow().stored_error().is_err());
    abort.abort();
    let _ = runtime.block_on(task);
}
