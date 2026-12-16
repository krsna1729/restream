use super::*;

static TEST_COUNTERS: TlsCounters = TlsCounters::new();
use std::net::{TcpListener, TcpStream};

fn test_key_backend() -> (
    KtlsKeyBackend,
    std::rc::Rc<std::cell::RefCell<TestKeyState>>,
) {
    let state = std::rc::Rc::new(std::cell::RefCell::new(TestKeyState::default()));
    (KtlsKeyBackend::Test(state.clone()), state)
}

fn connected_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    client.set_nonblocking(true).unwrap();
    (client, server)
}

#[test]
fn plain_connection_delegates_read_and_write() {
    let (client, mut server) = connected_pair();
    let mut connection = TlsTcpConnection::plain(client);

    connection.write_all(b"hello").unwrap();
    let mut received = [0u8; 5];
    server.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"hello");

    server.write_all(b"world").unwrap();
    // Give the peer a moment to deliver before the non-blocking read.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut buffer = [0u8; 5];
    let mut read_total = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while read_total < 5 {
        assert!(std::time::Instant::now() < deadline, "read timed out");
        match connection.read(&mut buffer[read_total..]) {
            Ok(n) => read_total += n,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => panic!("unexpected read error: {error}"),
        }
    }
    assert_eq!(&buffer, b"world");
}

#[test]
fn plain_connection_delegates_vectored_write() {
    let (client, mut server) = connected_pair();
    let mut connection = TlsTcpConnection::plain(client);
    let buffers = [
        std::io::IoSlice::new(b"hello"),
        std::io::IoSlice::new(b" "),
        std::io::IoSlice::new(b"world"),
    ];

    assert_eq!(connection.write_vectored(&buffers).unwrap(), 11);
    let mut received = [0u8; 11];
    server.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"hello world");
}

#[test]
fn plain_connection_raw_fd_matches_the_underlying_socket() {
    use std::os::unix::io::AsRawFd;

    let (client, _server) = connected_pair();
    let expected_fd = client.as_raw_fd();
    let connection = TlsTcpConnection::plain(client);

    assert_eq!(connection.raw_fd(), expected_fd);
}

#[test]
fn tls_connection_rejects_an_invalid_host_name() {
    let (client, _server) = connected_pair();

    let result = TlsTcpConnection::tls(client, "");

    assert!(result.is_err());
}

#[test]
fn plain_connection_never_reports_a_rustls_buffer_estimate() {
    let (client, _server) = connected_pair();
    let connection = TlsTcpConnection::plain(client);

    assert_eq!(connection.rustls_pending_bytes_estimate(), 0);
}

/// Mirrors `tls_connection_wants_write_before_any_io`: a fresh client TLS
/// connection wants to write its queued ClientHello, so the conservative
/// estimate must be non-zero — proving the leaf-limit accounting can see
/// rustls-internal buffering exists at all, not that it counts it exactly
/// (rustls exposes no occupancy getter; see the method's own doc comment).
#[test]
fn tls_connection_reports_a_nonzero_rustls_buffer_estimate_before_any_io() {
    let (client, _server) = connected_pair();
    let connection = TlsTcpConnection::tls(client, "example.com").unwrap();

    assert_eq!(connection.rustls_pending_bytes_estimate(), 64 * 1024);
}

#[test]
fn tls_connection_raw_fd_matches_the_underlying_socket() {
    use std::os::unix::io::AsRawFd;

    let (client, _server) = connected_pair();
    let expected_fd = client.as_raw_fd();
    let connection = TlsTcpConnection::tls(client, "example.com").unwrap();

    assert_eq!(connection.raw_fd(), expected_fd);
}

// ---------------------------------------------------------------------------
// Real handshake round trip: a locally generated self-signed certificate
// (via `rcgen`, a test-only dependency) served by a real
// `rustls::ServerConnection` on a blocking background thread, and the
// client driven non-blocking through `TlsTcpConnection` exactly the way the
// fabric engine's handshake/negotiation drivers do (WouldBlock -> retry).
// The client trusts the test cert via a verifier that still performs real
// signature verification (`rustls::crypto::verify_tls12/13_signature`) but
// skips chain-to-root validation — appropriate for a locally generated
// test cert with no CA, not a security shortcut in production code (the
// production path always uses `rustls_client_config()`'s real webpki-roots
// trust store; this verifier only exists in this test module).
// ---------------------------------------------------------------------------

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, CryptoProvider, aws_lc_rs};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::{CipherSuite, DigitallySignedStruct, ServerConfig, ServerConnection, SignatureScheme};

fn test_server_config(
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
) -> ServerConfig {
    ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("the AWS-LC provider supports the safe protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())
        .expect("test certificate and key match")
}

#[derive(Debug)]
struct AcceptAnyServerCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[allow(clippy::disallowed_methods)]
fn test_client_config_tls12() -> Arc<ClientConfig> {
    let mut provider = aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .retain(|suite| suite.suite() == CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256);
    let provider = Arc::new(provider);
    Arc::new(
        ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert(provider)))
            .with_no_client_auth(),
    )
}

#[allow(clippy::disallowed_methods)]
fn test_client_config_tls13_chacha() -> Arc<ClientConfig> {
    let mut provider = aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .retain(|suite| suite.suite() == CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
    let provider = Arc::new(provider);
    Arc::new(
        ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert(provider)))
            .with_no_client_auth(),
    )
}

#[allow(clippy::disallowed_methods)]
fn test_client_config_tls13_aes256_gcm() -> Arc<ClientConfig> {
    let mut provider = aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .retain(|suite| suite.suite() == CipherSuite::TLS13_AES_256_GCM_SHA384);
    let provider = Arc::new(provider);
    Arc::new(
        ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert(provider)))
            .with_no_client_auth(),
    )
}

fn assert_ktls_application_data_round_trip(config: Arc<ClientConfig>) {
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = cert_key.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(cert_key.signing_key.serialize_der());

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        run_tls_server_peer(stream, cert, key)
    });

    let client_stream = TcpStream::connect(addr).unwrap();
    client_stream.set_nonblocking(true).unwrap();
    let mut connection =
        TlsTcpConnection::tls_with_config(client_stream, "localhost", config, &TEST_COUNTERS)
            .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "write timed out");
        match connection.write(b"hello") {
            Ok(5) => break,
            Ok(n) => panic!("unexpected partial write: {n}"),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => panic!("unexpected write error: {error}"),
        }
    }
    assert!(connection.is_ktls(), "TLS connection did not enter kTLS");
    connection.flush().unwrap();
    server
        .join()
        .expect("TLS peer thread panicked")
        .expect("TLS peer could not read client application data");

    let mut buffer = [0u8; 5];
    let mut read_total = 0;
    while read_total < 5 {
        assert!(std::time::Instant::now() < deadline, "read timed out");
        match connection.read(&mut buffer[read_total..]) {
            Ok(n) => read_total += n,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => panic!("unexpected read error: {error}"),
        }
    }
    assert_eq!(&buffer, b"world");
    assert_eq!(
        connection.read(&mut [0u8; 1]).unwrap(),
        0,
        "kTLS close_notify must be a clean EOF"
    );
}

#[test]
fn tls12_connection_hands_off_and_exchanges_application_data() {
    if !super::ktls::supports(
        ProtocolVersion::TLSv1_2,
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
    ) {
        return;
    }
    assert_ktls_application_data_round_trip(test_client_config_tls12());
}

#[test]
fn tls13_aes256_connection_hands_off_and_exchanges_application_data() {
    if !super::ktls::supports(
        ProtocolVersion::TLSv1_3,
        CipherSuite::TLS13_AES_256_GCM_SHA384,
    ) {
        return;
    }
    assert_ktls_application_data_round_trip(test_client_config_tls13_aes256_gcm());
}

#[test]
fn tls_connection_flushes_pending_write_after_handshake_completes() {
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = cert_key.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(cert_key.signing_key.serialize_der());

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        run_tls_server_peer(stream, cert, key)
    });

    let client_stream = TcpStream::connect(addr).unwrap();
    client_stream.set_nonblocking(true).unwrap();
    let mut connection = TlsTcpConnection::tls_with_config(
        client_stream,
        "localhost",
        test_client_config_tls12(),
        &TEST_COUNTERS,
    )
    .unwrap();
    connection.ktls_state = KtlsState::NotRequested;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "TLS handshake timed out"
        );
        let handshaking = match &connection.state {
            ConnectionState::Tls(Some(stream)) => stream.conn.is_handshaking(),
            _ => panic!("TLS connection left the userspace state unexpectedly"),
        };
        if !handshaking {
            break;
        }
        match connection.advance_tls_handshake() {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("unexpected TLS handshake error: {error}"),
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    let ConnectionState::Tls(Some(stream)) = &mut connection.state else {
        panic!("TLS connection left the userspace state unexpectedly");
    };
    // Encrypt "hello" through rustls' WriteTraffic without flushing it, as
    // the buffered writer used to expose through `wants_write`.
    let (encrypted, count) = {
        let mut incoming = [];
        let status = stream.conn.process_tls_records(&mut incoming);
        let mut traffic = match status.state {
            Ok(TlsState::WriteTraffic(traffic)) => traffic,
            other => panic!("TLS connection did not reach WriteTraffic: {other:?}"),
        };
        let mut encrypted = vec![0_u8; 64];
        let count = traffic.encrypt(b"hello", &mut encrypted).unwrap();
        (encrypted, count)
    };
    stream.outgoing.extend_from_slice(&encrypted[..count]);
    assert!(!stream.conn.is_handshaking());
    assert!(!stream.outgoing.is_empty());

    let error = connection.advance_tls_handshake().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    server
        .join()
        .expect("TLS peer thread panicked")
        .expect("pending rustls data was not flushed to the peer");
}

#[test]
fn ktls_read_yields_after_a_bounded_number_of_ticket_records() {
    let (stream, _server) = connected_pair();
    let (keys, _state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(stream), keys);
    // A minimal NewSessionTicket with a one-byte ticket. The reader ignores
    // the ticket contents after the kTLS handoff, but still validates framing.
    const TICKET: [u8; 18] = [4, 0, 0, 14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xaa, 0, 0];
    let mut records_read = 0;
    let mut buffer = [0; 32];
    let error = connection
        .read_with(&mut buffer, |buffer| {
            records_read += 1;
            buffer[..TICKET.len()].copy_from_slice(&TICKET);
            Ok((TICKET.len(), ktls::RECORD_TYPE_HANDSHAKE))
        })
        .unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(
        error.to_string(),
        "kTLS control-record work budget exhausted"
    );
    assert_eq!(records_read, KtlsConnection::MAX_CONTROL_RECORDS_PER_READ);

    let count = connection
        .read_with(&mut buffer, |buffer| {
            buffer[..5].copy_from_slice(b"world");
            Ok((5, ktls::RECORD_TYPE_DATA))
        })
        .unwrap();
    assert_eq!(&buffer[..count], b"world");
}

#[derive(Debug, Clone)]
enum ServerRecords {
    Data(Vec<u8>),
    /// NewSessionTickets with these body lengths, cut into handshake records
    /// of these sizes (cycled).
    Tickets(Vec<usize>, Vec<usize>),
}

fn server_records() -> impl proptest::strategy::Strategy<Value = (Vec<ServerRecords>, bool)> {
    use proptest::prelude::*;
    let item = prop_oneof![
        prop::collection::vec(any::<u8>(), 1..64).prop_map(ServerRecords::Data),
        (
            prop::collection::vec(0usize..300, 1..4),
            prop::collection::vec(1usize..64, 1..6)
        )
            .prop_map(|(tickets, cuts)| ServerRecords::Tickets(tickets, cuts)),
    ];
    (prop::collection::vec(item, 0..12), any::<bool>())
}

proptest::proptest! {
    /// After the kTLS handoff the server's records reach the RTMP reader as
    /// exactly its application data, in order: TLS 1.3 tickets split across
    /// records anywhere (headers included) are consumed whole, the per-read
    /// control budget only defers, and close_notify (whole or as two
    /// one-byte records) ends the stream.
    #[test]
    fn ktls_reader_yields_exactly_the_application_data(
        (items, split_close_notify) in server_records()
    ) {
        let mut records = std::collections::VecDeque::new();
        let mut expected = Vec::new();
        for item in items {
            match item {
                ServerRecords::Data(bytes) => {
                    expected.extend_from_slice(&bytes);
                    records.push_back((bytes, ktls::RECORD_TYPE_DATA));
                }
                ServerRecords::Tickets(lengths, cuts) => {
                    let mut handshake = Vec::new();
                    for len in lengths {
                        handshake.push(4);
                        handshake.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
                        handshake.extend(std::iter::repeat_n(0xab, len));
                    }
                    let mut cuts = cuts.into_iter().cycle();
                    while !handshake.is_empty() {
                        let size = cuts.next().unwrap().min(handshake.len());
                        let record: Vec<u8> = handshake.drain(..size).collect();
                        records.push_back((record, ktls::RECORD_TYPE_HANDSHAKE));
                    }
                }
            }
        }
        if split_close_notify {
            records.push_back((vec![1], ktls::RECORD_TYPE_ALERT));
            records.push_back((vec![0], ktls::RECORD_TYPE_ALERT));
        } else {
            records.push_back((vec![1, 0], ktls::RECORD_TYPE_ALERT));
        }

        let (stream, _server) = connected_pair();
        let (keys, _state) = test_key_backend();
        let mut connection =
            KtlsConnection::for_test(CompioTcpStream::from_std(stream), keys);
        let mut received = Vec::new();
        let mut buffer = [0; 64];
        loop {
            let read = connection.read_with(&mut buffer, |buffer| {
                let (record, record_type) = records
                    .pop_front()
                    .expect("the reader stops at close_notify");
                buffer[..record.len()].copy_from_slice(&record);
                Ok((record.len(), record_type))
            });
            match read {
                Ok(0) => break,
                Ok(count) => received.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => proptest::prop_assert!(false, "read failed: {error}"),
            }
        }
        proptest::prop_assert_eq!(received, expected);
        proptest::prop_assert!(connection.handshake_buffer.is_empty());
        proptest::prop_assert!(records.is_empty());
    }
}

fn run_tls_server_peer(
    mut stream: TcpStream,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
) -> std::io::Result<()> {
    let server_config = test_server_config(cert, key);
    let mut conn = ServerConnection::new(Arc::new(server_config)).unwrap();
    let mut tls = rustls::Stream::new(&mut conn, &mut stream);
    let mut buf = [0u8; 5];
    tls.read_exact(&mut buf)?;
    assert_eq!(&buf, b"hello");
    tls.write_all(b"world")?;
    tls.flush()?;
    tls.conn.send_close_notify();
    tls.flush()
}

fn run_tls_handshake_only(
    mut stream: TcpStream,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
) {
    let server_config = test_server_config(cert, key);
    let mut conn = ServerConnection::new(Arc::new(server_config)).unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut stream).unwrap();
    }
}

#[test]
fn unsupported_tls_suite_fails_without_userspace_fallback() {
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = cert_key.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(cert_key.signing_key.serialize_der());

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        run_tls_handshake_only(stream, cert, key);
    });

    let client_stream = TcpStream::connect(addr).unwrap();
    client_stream.set_nonblocking(true).unwrap();
    let mut connection = TlsTcpConnection::tls_with_config(
        client_stream,
        "localhost",
        test_client_config_tls13_chacha(),
        &TEST_COUNTERS,
    )
    .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let error = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "TLS handshake timed out"
        );
        match connection.write(b"hello") {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => break error,
            Ok(n) => panic!("unsupported TLS suite accepted application bytes: {n}"),
        }
    };
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(matches!(
        connection.ktls_state,
        super::KtlsState::Unsupported
    ));
    assert!(matches!(
        &connection.state,
        super::ConnectionState::Failed(_)
    ));
    server.join().unwrap();
}

/// Move the client's staged bytes to an in-memory TLS server and the
/// server's answer back into the client's receive buffer.
fn exchange_with(client: &TlsTcpConnection, server: &mut ServerConnection) -> Vec<u8> {
    let sent = client.tcp_stream().take_staged_for_test();
    let mut input = &sent[..];
    while !input.is_empty() {
        server.read_tls(&mut input).unwrap();
        server.process_new_packets().unwrap();
    }
    let mut answer = Vec::new();
    while server.wants_write() {
        server.write_tls(&mut answer).unwrap();
    }
    answer
}

/// A client `TlsTcpConnection` on a Compio stream whose bytes the test
/// moves by hand, driven through the handshake to the point where its
/// Finished is staged but still being sent, and the server's session
/// tickets (returned) are in hand. `None` without kTLS for the suite.
fn client_awaiting_handoff(
    runtime: &compio::runtime::Runtime,
) -> Option<(TlsTcpConnection, Vec<u8>, ServerConnection, TcpStream)> {
    if !super::ktls::supports(
        ProtocolVersion::TLSv1_3,
        CipherSuite::TLS13_AES_256_GCM_SHA384,
    ) {
        return None;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client_socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (peer, _) = listener.accept().unwrap();
    client_socket.set_nonblocking(true).unwrap();
    let socket = runtime
        .enter(|| compio::net::TcpStream::from_std(client_socket))
        .unwrap();
    let mut client = TlsTcpConnection::tls_with_config(
        CompioTcpStream::from_compio(socket),
        "localhost",
        test_client_config_tls13_aes256_gcm(),
        &TEST_COUNTERS,
    )
    .unwrap();
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let server_config = test_server_config(
        cert_key.cert.der().clone(),
        PrivatePkcs8KeyDer::from(cert_key.signing_key.serialize_der()),
    );
    assert!(
        server_config.send_tls13_tickets > 0,
        "the server sends tickets"
    );
    let mut server = ServerConnection::new(Arc::new(server_config)).unwrap();

    // ClientHello out; the server's flight back.
    assert!(client.write(b"GET").is_err());
    let flight = exchange_with(&client, &mut server);
    client.tcp_stream().push_received_for_test(&flight);
    client.tcp_stream().drain_for_test();
    // The client completes and stages its Finished; it is still being sent.
    assert!(client.write(b"GET").is_err());
    let tickets = exchange_with(&client, &mut server);
    assert!(!server.is_handshaking());
    assert!(
        !tickets.is_empty(),
        "the server answered Finished with tickets"
    );
    Some((client, tickets, server, peer))
}

/// A TLS 1.3 server sends its session tickets once it has the client's
/// Finished. When they reach the receive buffer before the hand-off (the
/// Finished still being sent, as under load), the hand-off must still happen
/// when that write completes: nothing else reads the buffer in this state,
/// so the connection would otherwise sit in userspace TLS until its timeout.
#[test]
fn session_tickets_received_before_the_ktls_handoff_do_not_hold_it_back() {
    let runtime = compio::runtime::Runtime::new().unwrap();
    let Some((mut client, tickets, _server, _peer)) = client_awaiting_handoff(&runtime) else {
        return;
    };
    client.tcp_stream().push_received_for_test(&tickets);
    assert!(
        client.write(b"GET").is_err(),
        "the Finished is not sent yet"
    );
    client.tcp_stream().drain_for_test();

    assert_eq!(client.write(b"GET").unwrap(), 3);
    assert!(client.is_ktls(), "the connection stayed in userspace TLS");
}

/// Only whole records go to rustls before the hand-off. A record whose end
/// has not arrived stays in the buffer and holds the hand-off back, or its
/// start would stay in rustls and its end go to kernel TLS.
#[test]
fn a_partial_record_before_the_ktls_handoff_waits_for_its_end() {
    let runtime = compio::runtime::Runtime::new().unwrap();
    let Some((mut client, tickets, _server, _peer)) = client_awaiting_handoff(&runtime) else {
        return;
    };
    let (head, tail) = tickets.split_at(tickets.len() - 3);
    client.tcp_stream().push_received_for_test(head);
    client.tcp_stream().drain_for_test();
    assert!(client.write(b"GET").is_err());
    assert!(!client.is_ktls(), "handed off with a record cut in two");
    let last_record_start = head.len() - client.tcp_stream().pending_receive_bytes();
    assert!(
        tickets.len() - last_record_start > 3,
        "only the cut record is left"
    );

    client.tcp_stream().push_received_for_test(tail);
    assert_eq!(client.write(b"GET").unwrap(), 3);
    assert!(client.is_ktls());
}

/// Records that follow the server's Finished in the same flight (here
/// half-RTT application data) arrive with it. rustls must get them as whole
/// records: a raw 4 KiB read would end inside the data record, leaving its
/// start in rustls and its end for the kernel at the hand-off. The data is
/// then read after the hand-off, not lost with the rustls connection.
#[test]
fn records_after_the_servers_finished_are_not_cut_and_their_data_survives_the_handoff() {
    if !super::ktls::supports(
        ProtocolVersion::TLSv1_3,
        CipherSuite::TLS13_AES_256_GCM_SHA384,
    ) {
        return;
    }
    let runtime = compio::runtime::Runtime::new().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client_socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (_peer, _) = listener.accept().unwrap();
    client_socket.set_nonblocking(true).unwrap();
    let socket = runtime
        .enter(|| compio::net::TcpStream::from_std(client_socket))
        .unwrap();
    let mut client = TlsTcpConnection::tls_with_config(
        CompioTcpStream::from_compio(socket),
        "localhost",
        test_client_config_tls13_aes256_gcm(),
        &TEST_COUNTERS,
    )
    .unwrap();
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let mut server_config = test_server_config(
        cert_key.cert.der().clone(),
        PrivatePkcs8KeyDer::from(cert_key.signing_key.serialize_der()),
    );
    server_config.send_half_rtt_data = true;
    server_config.send_tls13_tickets = 0;
    let mut server = ServerConnection::new(Arc::new(server_config)).unwrap();

    assert!(client.write(b"GET").is_err());
    let hello = client.tcp_stream().take_staged_for_test();
    server.read_tls(&mut &hello[..]).unwrap();
    server.process_new_packets().unwrap();
    let mut finished_flight = Vec::new();
    while server.wants_write() {
        server.write_tls(&mut finished_flight).unwrap();
    }
    let data: Vec<u8> = (0..6000).map(|i| (i % 251) as u8).collect();
    server.writer().write_all(&data).unwrap();
    let mut data_records = Vec::new();
    while server.wants_write() {
        server.write_tls(&mut data_records).unwrap();
    }
    assert!(
        finished_flight.len() < 4096 && finished_flight.len() + data_records.len() > 4096,
        "a 4 KiB read must end inside the data record"
    );
    let mut flight = finished_flight;
    flight.extend_from_slice(&data_records);
    client.tcp_stream().push_received_for_test(&flight);
    client.tcp_stream().drain_for_test();

    assert!(
        client.write(b"GET").is_err(),
        "the Finished is not sent yet"
    );
    client.tcp_stream().drain_for_test();
    assert_eq!(client.write(b"GET").unwrap(), 3);
    assert!(client.is_ktls(), "the connection stayed in userspace TLS");
    let mut received = vec![0_u8; data.len()];
    let mut filled = 0;
    while filled < data.len() {
        let count = client.read(&mut received[filled..]).unwrap();
        assert!(count > 0, "the early data ended short");
        filled += count;
    }
    assert!(received == data, "the early data arrived altered");
}

/// rustls reads nothing after a close_notify. A record after it in the
/// receive buffer can never be consumed, and the hand-off waits for an
/// empty buffer: the connection must fail, not spin its shard thread.
#[test]
fn a_record_after_close_notify_before_the_handoff_fails_the_connection() {
    let runtime = compio::runtime::Runtime::new().unwrap();
    let Some((mut client, tickets, mut server, _peer)) = client_awaiting_handoff(&runtime) else {
        return;
    };
    server.send_close_notify();
    let mut close = Vec::new();
    while server.wants_write() {
        server.write_tls(&mut close).unwrap();
    }
    // The close_notify is read while the Finished is still being sent.
    let mut buffered = tickets;
    buffered.extend_from_slice(&close);
    client.tcp_stream().push_received_for_test(&buffered);
    let pending = client.write(b"GET").unwrap_err();
    assert_eq!(pending.kind(), std::io::ErrorKind::WouldBlock, "{pending}");
    // Any record after it arrives; the Finished write completes.
    client.tcp_stream().push_received_for_test(&close);
    client.tcp_stream().drain_for_test();

    let error = client.write(b"GET").unwrap_err();
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::ConnectionAborted,
        "{error}"
    );
}

/// A peer that closes inside a record ends the connection at once; the
/// record can never complete.
#[test]
fn eof_inside_a_record_before_the_handoff_fails_the_connection() {
    let runtime = compio::runtime::Runtime::new().unwrap();
    let Some((mut client, tickets, _server, _peer)) = client_awaiting_handoff(&runtime) else {
        return;
    };
    client
        .tcp_stream()
        .push_received_for_test(&tickets[..tickets.len() - 3]);
    client.tcp_stream().end_receive_for_test();
    client.tcp_stream().drain_for_test();

    let error = client.write(b"GET").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof, "{error}");
}

fn read_data_with_records(
    connection: &mut KtlsConnection,
    records: &mut std::collections::VecDeque<(Vec<u8>, u8)>,
) -> io::Result<Vec<u8>> {
    let mut buffer = [0_u8; 64];
    let count = connection.read_with(&mut buffer, |out| {
        let (record, record_type) = records
            .pop_front()
            .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
        out[..record.len()].copy_from_slice(&record);
        Ok((record.len(), record_type))
    })?;
    Ok(buffer[..count].to_vec())
}

#[test]
fn ktls_key_update_without_request_only_advances_rx_before_next_record() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let mut records = std::collections::VecDeque::from([
        (
            ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
            ktls::RECORD_TYPE_HANDSHAKE,
        ),
        (b"ok".to_vec(), ktls::RECORD_TYPE_DATA),
    ]);

    // The second recv (the application record) is reached only after the RX
    // key update, so the peer's next record can never be read under the old
    // key slot.
    let mut reads = 0;
    let mut buffer = [0_u8; 8];
    let mut saw_rx_update_before_data = false;
    let count = connection
        .read_with(&mut buffer, |out| {
            reads += 1;
            if reads == 2 {
                saw_rx_update_before_data = state.borrow().rx_updates == 1;
            }
            let (record, record_type) = records
                .pop_front()
                .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
            out[..record.len()].copy_from_slice(&record);
            Ok((record.len(), record_type))
        })
        .unwrap();
    assert_eq!(&buffer[..count], b"ok");
    assert!(saw_rx_update_before_data);
    assert_eq!(state.borrow().rx_updates, 1);
    assert_eq!(state.borrow().tx_prepared, 0);
    assert_eq!(state.borrow().tx_updates, 0);
    assert!(connection.control_capture.as_ref().unwrap().is_empty());
}

#[test]
fn ktls_multiple_key_updates_advance_rx_once_per_message() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let mut records = std::collections::VecDeque::from([
        (
            ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
            ktls::RECORD_TYPE_HANDSHAKE,
        ),
        (
            ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
            ktls::RECORD_TYPE_HANDSHAKE,
        ),
        (b"x".to_vec(), ktls::RECORD_TYPE_DATA),
    ]);
    let mut buffer = [0_u8; 64];
    let count = connection
        .read_with(&mut buffer, |out| {
            let (record, record_type) = records
                .pop_front()
                .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
            out[..record.len()].copy_from_slice(&record);
            Ok((record.len(), record_type))
        })
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(&buffer[..count], b"x");
    assert_eq!(state.borrow().rx_updates, 2);
}

#[test]
fn ktls_key_update_request_sends_notify_before_installing_tx_key_and_gates_writes() {
    let (client, server) = connected_pair();
    let _ = server;
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    connection.hold_tx_update = true;
    let requested = [24, 0, 0, 1, ktls::KEY_UPDATE_REQUEST_REQUESTED];
    let mut records =
        std::collections::VecDeque::from([(requested.to_vec(), ktls::RECORD_TYPE_HANDSHAKE)]);

    let mut buffer = [0_u8; 8];
    let pending = connection
        .read_with(&mut buffer, |out| {
            let (record, record_type) = records
                .pop_front()
                .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
            out[..record.len()].copy_from_slice(&record);
            Ok((record.len(), record_type))
        })
        .unwrap_err();
    assert_eq!(pending.kind(), io::ErrorKind::WouldBlock);

    // The response is a handshake record carrying request_update=0, staged
    // before the TX key install (which is held to model transmit completion
    // backpressure).
    let captured = connection.control_capture.as_ref().unwrap();
    assert_eq!(
        captured.as_slice(),
        &[(
            ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
            ktls::RECORD_TYPE_HANDSHAKE
        )]
    );
    assert_eq!(captured[0].0[4], 0);
    assert_eq!(state.borrow().rx_updates, 1);
    assert_eq!(state.borrow().tx_prepared, 1);
    assert_eq!(state.borrow().tx_updates, 0);
    assert_eq!(state.borrow().events.as_slice(), ["rx", "prepare_tx"]);

    // Application writes are held off until the new TX key is installed.
    let blocked = connection.write(b"app").unwrap_err();
    assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);

    connection.hold_tx_update = false;
    connection.progress_tx_update().unwrap();
    assert_eq!(state.borrow().tx_updates, 1);
    assert_eq!(
        state.borrow().events.as_slice(),
        ["rx", "prepare_tx", "install_tx"]
    );
    assert!(connection.prepare_write().is_ok());
}

#[test]
fn ktls_malformed_key_updates_fail_closed() {
    let cases: &[&[u8]] = &[
        &[24, 0, 0, 0],
        &[24, 0, 0, 2, 0, 0],
        &[24, 0, 0, 1, 2],
        &[24, 0, 0, 3, 0, 0, 0],
        &[24, 0x10, 0x00, 0x01, 0],
    ];
    for frame in cases {
        let (client, _server) = connected_pair();
        let (keys, state) = test_key_backend();
        let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
        let mut records =
            std::collections::VecDeque::from([(frame.to_vec(), ktls::RECORD_TYPE_HANDSHAKE)]);
        let error = read_data_with_records(&mut connection, &mut records).unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "frame {frame:?}: {error}"
        );
        assert_eq!(state.borrow().rx_updates, 0);
        // Once poisoned, a subsequent call cannot read or accept a record
        // under the old key.
        let mut later =
            std::collections::VecDeque::from([(b"stale".to_vec(), ktls::RECORD_TYPE_DATA)]);
        let again = read_data_with_records(&mut connection, &mut later).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::InvalidData);
        assert!(!later.is_empty(), "poisoned reader consumed a record");
    }
}

#[test]
fn ktls_complete_frames_before_key_update_in_same_record_are_accepted() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    // A complete NewSessionTicket handshake message before a KeyUpdate in the
    // same record is legal; the KeyUpdate is the final frame and ends it.
    let mut frame = vec![4, 0, 0, 1, 0];
    frame.extend_from_slice(&ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE);
    let mut records = std::collections::VecDeque::from([
        (frame, ktls::RECORD_TYPE_HANDSHAKE),
        (b"ok".to_vec(), ktls::RECORD_TYPE_DATA),
    ]);
    let data = read_data_with_records(&mut connection, &mut records).unwrap();
    assert_eq!(data, b"ok");
    assert_eq!(state.borrow().rx_updates, 1);
}

#[test]
fn ktls_malformed_or_partial_follow_up_frame_after_key_update_fails_closed() {
    let cases: &[&[u8]] = &[
        // KeyUpdate followed by a complete NewSessionTicket frame in the same
        // record is illegal: KeyUpdate must be the final frame.
        &[24, 0, 0, 1, 0, 4, 0, 0, 1, 0],
        // KeyUpdate followed by an incomplete handshake frame in the same
        // old-key buffer.
        &[24, 0, 0, 1, 0, 4, 0, 0],
        // KeyUpdate followed by an unsupported/malformed complete frame.
        &[24, 0, 0, 1, 0, 99, 0, 0, 0],
        // KeyUpdate followed by a truncated KeyUpdate frame.
        &[24, 0, 0, 1, 0, 24, 0],
        // KeyUpdate followed by one trailing byte.
        &[24, 0, 0, 1, 0, 0],
    ];
    for frame in cases {
        let (client, _server) = connected_pair();
        let (keys, state) = test_key_backend();
        let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
        let mut records =
            std::collections::VecDeque::from([(frame.to_vec(), ktls::RECORD_TYPE_HANDSHAKE)]);
        let error = read_data_with_records(&mut connection, &mut records).unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "{frame:?}: {error}"
        );
        assert_eq!(state.borrow().rx_updates, 0);
        let mut later =
            std::collections::VecDeque::from([(b"stale".to_vec(), ktls::RECORD_TYPE_DATA)]);
        let again = read_data_with_records(&mut connection, &mut later).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::InvalidData);
        assert!(!later.is_empty());
    }
}

#[test]
fn ktls_rx_key_install_failure_fails_closed_without_accepting_new_key_data() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    state.borrow_mut().fail_rx = true;
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let mut records = std::collections::VecDeque::from([
        (
            ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
            ktls::RECORD_TYPE_HANDSHAKE,
        ),
        (b"accepted?".to_vec(), ktls::RECORD_TYPE_DATA),
    ]);
    let mut recv_calls = 0;
    let mut buffer = [0_u8; 16];
    let error = connection
        .read_with(&mut buffer, |out| {
            recv_calls += 1;
            let (record, record_type) = records
                .pop_front()
                .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
            out[..record.len()].copy_from_slice(&record);
            Ok((record.len(), record_type))
        })
        .unwrap_err();
    assert_eq!(recv_calls, 1, "must not read past the failed key install");
    assert_eq!(error.to_string(), "injected RX key install failure");
    assert_eq!(state.borrow().rx_updates, 0);
    assert_eq!(records.len(), 1);

    // Even after the fault clears, the poisoned connection refuses reads
    // without touching the socket again.
    state.borrow_mut().fail_rx = false;
    let error = connection
        .read_with(&mut buffer, |_| panic!("poisoned reader called recv"))
        .unwrap_err();
    assert_eq!(error.to_string(), "injected RX key install failure");
}

#[test]
fn ktls_tx_key_install_failure_fails_closed() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    state.borrow_mut().fail_tx_install = true;
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let mut records = std::collections::VecDeque::from([(
        vec![24, 0, 0, 1, ktls::KEY_UPDATE_REQUEST_REQUESTED],
        ktls::RECORD_TYPE_HANDSHAKE,
    )]);
    let error = read_data_with_records(&mut connection, &mut records).unwrap_err();
    assert_eq!(error.to_string(), "injected TX key install failure");
    assert_eq!(state.borrow().rx_updates, 1);
    assert_eq!(state.borrow().tx_prepared, 1);
    assert_eq!(state.borrow().tx_updates, 0);
    assert_eq!(
        connection.write(b"app").unwrap_err().to_string(),
        "injected TX key install failure"
    );
}

#[test]
fn ktls_key_update_must_end_its_record() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let error = connection
        .record_handshake(
            &ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE,
            ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.len(),
            false,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("must end its record"), "{error}");
    assert_eq!(state.borrow().rx_updates, 0);
}

fn read_data_within_control_budget(
    connection: &mut KtlsConnection,
    records: &mut std::collections::VecDeque<(Vec<u8>, u8)>,
) -> io::Result<Vec<u8>> {
    loop {
        match read_data_with_records(connection, records) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            result => return result,
        }
    }
}

#[test]
fn ktls_key_update_temper_cap_resets_on_application_data() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let updates = || -> Vec<(Vec<u8>, u8)> {
        (0..TLS13_MAX_KEY_UPDATES_PER_INTERVAL)
            .map(|_| {
                (
                    ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
                    ktls::RECORD_TYPE_HANDSHAKE,
                )
            })
            .collect()
    };
    let make_batch = |data: &[u8]| {
        let mut records: std::collections::VecDeque<(Vec<u8>, u8)> =
            updates().into_iter().collect();
        records.push_back((data.to_vec(), ktls::RECORD_TYPE_DATA));
        records
    };

    let mut first = make_batch(b"a");
    assert_eq!(
        read_data_within_control_budget(&mut connection, &mut first).unwrap(),
        b"a"
    );
    assert_eq!(
        state.borrow().rx_updates,
        u32::from(TLS13_MAX_KEY_UPDATES_PER_INTERVAL)
    );

    // Application data resets the interval, so another full batch succeeds
    // instead of failing at the 33rd update.
    let mut second = make_batch(b"b");
    assert_eq!(
        read_data_within_control_budget(&mut connection, &mut second).unwrap(),
        b"b"
    );
    assert_eq!(
        state.borrow().rx_updates,
        2 * u32::from(TLS13_MAX_KEY_UPDATES_PER_INTERVAL)
    );
}

#[test]
fn ktls_more_than_32_key_updates_in_one_interval_fail_closed() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let mut records: std::collections::VecDeque<(Vec<u8>, u8)> =
        (0..u16::from(TLS13_MAX_KEY_UPDATES_PER_INTERVAL) + 1)
            .map(|_| {
                (
                    ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
                    ktls::RECORD_TYPE_HANDSHAKE,
                )
            })
            .collect();
    records.push_back((b"stale".to_vec(), ktls::RECORD_TYPE_DATA));

    let error = read_data_within_control_budget(&mut connection, &mut records).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("too many"), "{error}");
    assert_eq!(
        state.borrow().rx_updates,
        u32::from(TLS13_MAX_KEY_UPDATES_PER_INTERVAL)
    );
    assert_eq!(
        records.len(),
        1,
        "stale application record must remain unread"
    );
    // The poisoning error is sticky and does not consume later records.
    let error = read_data_with_records(&mut connection, &mut records).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(records.len(), 1);
}

#[test]
fn ktls_key_update_split_across_handshake_records_is_processed_once_complete() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    let mut records = std::collections::VecDeque::from([
        (vec![24, 0, 0], ktls::RECORD_TYPE_HANDSHAKE),
        (vec![1, 0], ktls::RECORD_TYPE_HANDSHAKE),
        (b"z".to_vec(), ktls::RECORD_TYPE_DATA),
    ]);
    let data = read_data_with_records(&mut connection, &mut records).unwrap();
    assert_eq!(data, b"z");
    assert_eq!(state.borrow().rx_updates, 1);
}

fn flush_until_connected(connection: &mut TlsTcpConnection, deadline: std::time::Instant) {
    loop {
        assert!(std::time::Instant::now() < deadline, "handshake timed out");
        match connection.flush() {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => panic!("handshake failed: {error}"),
        }
    }
}

fn read_exact_with_deadline(
    connection: &mut TlsTcpConnection,
    buffer: &mut [u8],
    deadline: std::time::Instant,
    context: &str,
) {
    let mut filled = 0;
    while filled < buffer.len() {
        assert!(
            std::time::Instant::now() < deadline,
            "read timed out: {context}"
        );
        match connection.read(&mut buffer[filled..]) {
            Ok(0) => panic!("unexpected EOF: {context}"),
            Ok(count) => filled += count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => panic!("read failed: {context}: {error}"),
        }
    }
}

fn write_all_with_deadline(
    connection: &mut TlsTcpConnection,
    bytes: &[u8],
    deadline: std::time::Instant,
    context: &str,
) {
    let mut written = 0;
    while written < bytes.len() {
        assert!(
            std::time::Instant::now() < deadline,
            "write timed out: {context}"
        );
        match connection.write(&bytes[written..]) {
            Ok(0) => panic!("unexpected zero write: {context}"),
            Ok(count) => written += count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => panic!("write failed: {context}: {error}"),
        }
    }
}

fn tls13_key_update_server(
    listener: TcpListener,
    cert: rustls::pki_types::CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
) -> std::thread::JoinHandle<std::io::Result<()>> {
    use std::io::Read as _;
    std::thread::spawn(move || -> std::io::Result<()> {
        let (mut stream, _) = listener.accept()?;
        let mut server_config = test_server_config(cert, key);
        server_config.send_tls13_tickets = 0;
        let mut conn = ServerConnection::new(Arc::new(server_config)).unwrap();
        while conn.is_handshaking() {
            conn.complete_io(&mut stream)?;
        }
        // Update server TX keys and send data under them. The client's RX key
        // must update before it reads this application data.
        conn.refresh_traffic_keys()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        conn.writer().write_all(b"world2")?;
        while conn.wants_write() {
            conn.write_tls(&mut stream)?;
        }
        let mut tls = rustls::Stream::new(&mut conn, &mut stream);
        let mut reply = [0_u8; 5];
        tls.read_exact(&mut reply)?;
        assert_eq!(&reply, b"reply");
        let mut again = [0_u8; 5];
        tls.read_exact(&mut again)?;
        assert_eq!(&again, b"again");
        tls.conn.send_close_notify();
        tls.flush()
    })
}

/// Real kernel kTLS TLS 1.3 key update round trip. The server sends
/// `KeyUpdate(update_requested)` plus data under its new TX key; the client
/// must update RX before reading that data, send its own KeyUpdate under the
/// old TX key, then install the new TX key before its next application data.
#[test]
fn tls13_ktls_key_update_round_trip_uses_new_keys_both_directions() {
    if !super::ktls::supports(
        ProtocolVersion::TLSv1_3,
        CipherSuite::TLS13_AES_256_GCM_SHA384,
    ) {
        return;
    }
    let cert_key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = cert_key.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(cert_key.signing_key.serialize_der());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tls13_key_update_server(listener, cert, key);

    let client_stream = TcpStream::connect(addr).unwrap();
    client_stream.set_nonblocking(true).unwrap();
    let mut connection = TlsTcpConnection::tls_with_config(
        client_stream,
        "localhost",
        test_client_config_tls13_aes256_gcm(),
        &TEST_COUNTERS,
    )
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    flush_until_connected(&mut connection, deadline);
    assert!(connection.is_ktls(), "client did not enter kTLS");

    let mut received = [0_u8; 6];
    read_exact_with_deadline(
        &mut connection,
        &mut received,
        deadline,
        "read after peer key update",
    );
    assert_eq!(&received, b"world2");

    // Client application data now uses the updated TX key installed after the
    // response KeyUpdate was sent under the old key.
    write_all_with_deadline(
        &mut connection,
        b"reply",
        deadline,
        "write after peer key update",
    );

    // A locally initiated KeyUpdate goes out under the old key and installs
    // the next TX key before the following write.
    connection.refresh_traffic_keys().unwrap();
    write_all_with_deadline(
        &mut connection,
        b"again",
        deadline,
        "write after local key update",
    );
    server
        .join()
        .expect("server thread panicked")
        .expect("server key update exchange failed");
}

#[test]
fn tls_record_accounting_is_conservative_and_version_scoped() {
    assert_eq!(tls_records_for_bytes(0), 0);
    assert_eq!(tls_records_for_bytes(1), 1);
    assert_eq!(tls_records_for_bytes(16 * 1024), 1);
    assert_eq!(tls_records_for_bytes(16 * 1024 + 1), 2);
    assert_eq!(
        tls_tx_record_limit(ProtocolVersion::TLSv1_3),
        AES_GCM_TX_RECORD_LIMIT
    );
    assert_eq!(
        tls_tx_record_limit(ProtocolVersion::TLSv1_2),
        AES_GCM_TX_RECORD_LIMIT
    );
    const {
        assert!(
            AES_GCM_TX_RECORD_LIMIT < 1 << 23,
            "the soft limit must stay far below RFC 9846's 2^24.5 AES-GCM bound"
        );
        assert!(
            AES_GCM_TX_RECORD_LIMIT < 1 << 24,
            "TLS 1.2 must close before rustls' 2^24 confidentiality bound"
        );
    }
}

#[test]
fn tls12_ktls_tx_record_limit_fails_closed_before_aead_limit() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    connection.version = ProtocolVersion::TLSv1_2;
    connection.set_tx_record_limit_for_test(2);

    assert_eq!(connection.write(b"a").unwrap(), 1);
    assert_eq!(connection.tx_records_for_test(), 1);
    let error = connection.write(b"b").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    assert!(error.to_string().contains("TLS 1.2"), "{error}");
    assert_eq!(connection.tx_records_for_test(), 1);
    assert_eq!(state.borrow().tx_prepared, 0);
    assert_eq!(state.borrow().tx_updates, 0);
    assert!(connection.control_capture.as_ref().unwrap().is_empty());

    // The connection stays poisoned without sending or rotating a record.
    let error = connection.write(b"b").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    assert_eq!(connection.tx_records_for_test(), 1);
    assert_eq!(state.borrow().tx_prepared, 0);
    assert_eq!(state.borrow().tx_updates, 0);
}

#[test]
fn ktls_production_tx_record_budget_proactively_rotates_before_limit() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    connection.set_tx_record_limit_for_test(3);
    connection.hold_tx_update = true;

    assert_eq!(connection.write(b"a").unwrap(), 1);
    assert_eq!(connection.tx_records_for_test(), 1);
    assert_eq!(connection.write(b"b").unwrap(), 1);
    assert_eq!(connection.tx_records_for_test(), 2);
    assert_eq!(state.borrow().tx_prepared, 0);
    assert_eq!(state.borrow().tx_updates, 0);
    assert!(connection.control_capture.as_ref().unwrap().is_empty());

    // The next application record would leave no room for the KeyUpdate
    // record under the old key, so production accounting rotates first and
    // gates the write until the new TX key is installed.
    let blocked = connection.write(b"c").unwrap_err();
    assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(
        connection.control_capture.as_ref().unwrap().as_slice(),
        &[(
            ktls::KEY_UPDATE_NOT_REQUESTED_MESSAGE.to_vec(),
            ktls::RECORD_TYPE_HANDSHAKE
        )]
    );
    assert_eq!(state.borrow().tx_prepared, 1);
    assert_eq!(state.borrow().tx_updates, 0);

    connection.hold_tx_update = false;
    connection.progress_tx_update().unwrap();
    assert_eq!(state.borrow().tx_updates, 1);
    assert_eq!(connection.tx_records_for_test(), 0);
    assert_eq!(connection.write(b"c").unwrap(), 1);
    assert_eq!(connection.tx_records_for_test(), 1);
    assert_eq!(
        state.borrow().events.as_slice(),
        ["prepare_tx", "install_tx"]
    );
}

#[test]
fn ktls_proactive_rotation_failure_fails_closed_before_writing_data() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    state.borrow_mut().fail_tx_install = true;
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    connection.set_tx_record_limit_for_test(2);

    assert_eq!(connection.write(b"a").unwrap(), 1);
    assert_eq!(connection.tx_records_for_test(), 1);
    let error = connection.write(b"b").unwrap_err();
    assert_eq!(error.to_string(), "injected TX key install failure");
    assert_eq!(state.borrow().tx_prepared, 1);
    assert_eq!(state.borrow().tx_updates, 0);
    assert_eq!(
        connection.write(b"b").unwrap_err().to_string(),
        "injected TX key install failure"
    );
    assert_eq!(connection.tx_records_for_test(), 1);
}

#[test]
fn ktls_control_record_send_failure_poisons_before_installing_tx_key() {
    let (client, _server) = connected_pair();
    let (keys, state) = test_key_backend();
    let mut connection = KtlsConnection::for_test(CompioTcpStream::from_std(client), keys);
    // Use the real Std control-record sendmsg path, then make the socket
    // reject sends.
    connection.control_capture = None;
    connection
        .stream
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    let mut records = std::collections::VecDeque::from([(
        vec![24, 0, 0, 1, ktls::KEY_UPDATE_REQUEST_REQUESTED],
        ktls::RECORD_TYPE_HANDSHAKE,
    )]);
    let mut buffer = [0_u8; 8];
    let error = connection
        .read_with(&mut buffer, |out| {
            let (record, record_type) = records
                .pop_front()
                .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
            out[..record.len()].copy_from_slice(&record);
            Ok((record.len(), record_type))
        })
        .unwrap_err();
    assert_ne!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(state.borrow().rx_updates, 1);
    assert_eq!(state.borrow().tx_prepared, 1);
    assert_eq!(state.borrow().tx_updates, 0);
    // The connection is poisoned: the real send error is surfaced on the
    // next visit without another recv or TX key install.
    let error2 = connection
        .read_with(&mut buffer, |_out| {
            panic!("poisoned connection called recv");
        })
        .unwrap_err();
    assert_eq!(error2.kind(), error.kind());
    assert_eq!(connection.write(b"app").unwrap_err().kind(), error.kind());
}
