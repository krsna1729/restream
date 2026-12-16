use std::time::Duration;

use compio::quic::{ClientConfig, Endpoint, ServerConfig};
use restream_core::pem_limits::{
    MAX_CERTIFICATE_BYTES, MAX_CHAIN_CERTIFICATES, MAX_PEM_BYTES, MAX_TRUST_BUNDLE_CERTIFICATES,
};

use restream_moq::tls::*;

const ALPN: &str = "moq-lite-06";

/// A self-signed certificate for `localhost`: (certificate PEM, key PEM).
fn self_signed() -> (Vec<u8>, Vec<u8>) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    (
        certified.cert.pem().into_bytes(),
        certified.signing_key.serialize_pem().into_bytes(),
    )
}

/// A self-signed certificate using `algorithm`: (certificate PEM, key PEM).
fn self_signed_with(algorithm: &'static rcgen::SignatureAlgorithm) -> (Vec<u8>, Vec<u8>) {
    let key = rcgen::KeyPair::generate_for(algorithm).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    (cert.pem().into_bytes(), key.serialize_pem().into_bytes())
}

/// A valid PEM certificate whose DER exceeds `MAX_CERTIFICATE_BYTES`.
fn oversized_cert_pem() -> Vec<u8> {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params
        .custom_extensions
        .push(rcgen::CustomExtension::from_oid_content(
            &[1, 3, 6, 1, 4, 1, 57264, 99],
            vec![0_u8; MAX_CERTIFICATE_BYTES],
        ));
    params.self_signed(&key).unwrap().pem().into_bytes()
}

/// Run one QUIC handshake over loopback; the ALPN the client negotiated, or
/// `None` if the handshake failed.
fn handshake(client: ClientConfig, server: ServerConfig) -> Option<Vec<u8>> {
    let runtime = compio::runtime::Runtime::new().unwrap();
    runtime.block_on(async move {
        let server_endpoint = Endpoint::server("127.0.0.1:0", server).await.unwrap();
        let address = server_endpoint.local_addr().unwrap();
        let client_endpoint = Endpoint::client("127.0.0.1:0").await.unwrap();
        let accept = async {
            let incoming = server_endpoint.wait_incoming().await?;
            incoming.await.ok()
        };
        let dial = async {
            let connecting = client_endpoint
                .connect(address, "localhost", Some(client))
                .ok()?;
            connecting.await.ok()
        };
        let (_accepted, dialed) = compio::time::timeout(
            Duration::from_secs(10),
            futures_util::future::join(accept, dial),
        )
        .await
        .expect("the handshake settles");
        dialed.and_then(|mut connection| connection.handshake_data().ok()?.protocol)
    })
}

#[test]
fn a_pinned_ca_completes_the_handshake_with_the_profile_alpn() {
    let (cert, key) = self_signed();
    let server = server_config(&[ALPN], &cert, &key).unwrap();
    let client = client_config(&[ALPN], Some(cert.as_slice()), false).unwrap();
    assert_eq!(handshake(client, server), Some(ALPN.as_bytes().to_vec()));
}

#[test]
fn pq_ml_dsa_certificate_still_completes_the_handshake() {
    let (cert, key) = self_signed_with(&rcgen::PKCS_ML_DSA_65);
    let server = server_config(&[ALPN], &cert, &key).unwrap();
    let client = client_config(&[ALPN], Some(cert.as_slice()), false).unwrap();
    assert_eq!(handshake(client, server), Some(ALPN.as_bytes().to_vec()));
}

#[test]
fn an_untrusted_certificate_fails_without_the_pin() {
    let (cert, key) = self_signed();
    let server = server_config(&[ALPN], &cert, &key).unwrap();
    let client = client_config(&[ALPN], None, false).unwrap();
    assert_eq!(handshake(client, server), None);
}

#[test]
fn insecure_mode_accepts_a_self_signed_relay() {
    let (cert, key) = self_signed();
    let server = server_config(&[ALPN], &cert, &key).unwrap();
    let client = client_config(&[ALPN], None, true).unwrap();
    assert_eq!(handshake(client, server), Some(ALPN.as_bytes().to_vec()));
}

#[test]
fn a_different_alpn_is_refused() {
    let (cert, key) = self_signed();
    let server = server_config(&[ALPN], &cert, &key).unwrap();
    let client = client_config(&["moqt-16"], Some(cert.as_slice()), false).unwrap();
    assert_eq!(handshake(client, server), None);
}

#[test]
fn unusable_pem_is_an_error() {
    let (cert, key) = self_signed();
    assert!(server_config(&[ALPN], b"junk", &key).is_err());
    assert!(server_config(&[ALPN], &cert, b"").is_err());
    assert!(server_config(&[ALPN], &key, &key).is_err());
    assert!(client_config(&[ALPN], Some(b"junk".as_slice()), false).is_err());
    assert!(client_config(&[ALPN], Some(key.as_slice()), false).is_err());
    let malformed = b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n";
    let error = server_config(&[ALPN], malformed, &key).unwrap_err();
    assert!(error.contains("MoQ TLS certificate"), "{error}");
    assert!(
        client_config(&[ALPN], Some(malformed.as_slice()), false)
            .unwrap_err()
            .contains("MoQ TLS CA")
    );
    // The checked-in RTMPS harness pair also serves MoQ.
    let fixture = |name: &str| {
        std::fs::read(
            crate::test_fixtures::checked_in_fixture(&format!("test/fixtures/tls/{name}")).unwrap(),
        )
        .unwrap()
    };
    assert!(
        server_config(
            &[ALPN],
            &fixture("mediamtx-rtmps-cert.pem"),
            &fixture("mediamtx-rtmps-key.pem")
        )
        .is_ok()
    );
}

#[test]
fn pem_byte_limits_accept_exact_boundary_and_reject_oversized() {
    let (cert, key) = self_signed();
    let mut exact_cert = cert.clone();
    exact_cert.resize(MAX_PEM_BYTES, b'\n');
    let mut exact_key = key.clone();
    exact_key.resize(MAX_PEM_BYTES, b'\n');
    assert!(server_config(&[ALPN], &exact_cert, &exact_key).is_ok());
    assert!(client_config(&[ALPN], Some(&exact_cert), false).is_ok());

    let mut oversized_cert = exact_cert;
    oversized_cert.push(b'\n');
    let error = server_config(&[ALPN], &oversized_cert, &key).unwrap_err();
    assert!(error.contains("PEM limit"), "{error}");
    let error = client_config(&[ALPN], Some(&oversized_cert), false).unwrap_err();
    assert!(error.contains("PEM limit"), "{error}");

    let mut oversized_key = exact_key;
    oversized_key.push(b'\n');
    let error = server_config(&[ALPN], &cert, &oversized_key).unwrap_err();
    assert!(error.contains("MoQ TLS key"), "{error}");
    assert!(error.contains("PEM limit"), "{error}");
}

#[test]
fn chain_certificate_count_limit_accepts_boundary_and_rejects_one_more() {
    let (cert, key) = self_signed();
    let exact = cert.repeat(MAX_CHAIN_CERTIFICATES);
    assert!(server_config(&[ALPN], &exact, &key).is_ok());

    let too_many = cert.repeat(MAX_CHAIN_CERTIFICATES + 1);
    let error = server_config(&[ALPN], &too_many, &key).unwrap_err();
    assert!(error.contains("certificate limit"), "{error}");
}

#[test]
fn trust_bundle_certificate_count_limit_accepts_os_scale_and_rejects_one_more() {
    let (cert, _) = self_signed();
    let os_like = cert.repeat(112);
    assert!(os_like.len() < MAX_PEM_BYTES);
    assert!(client_config(&[ALPN], Some(&os_like), false).is_ok());

    let exact = cert.repeat(MAX_TRUST_BUNDLE_CERTIFICATES);
    assert!(exact.len() < MAX_PEM_BYTES);
    assert!(client_config(&[ALPN], Some(&exact), false).is_ok());

    let too_many = cert.repeat(MAX_TRUST_BUNDLE_CERTIFICATES + 1);
    assert!(too_many.len() < MAX_PEM_BYTES);
    let error = client_config(&[ALPN], Some(&too_many), false).unwrap_err();
    assert!(error.contains("certificate limit"), "{error}");
}

#[test]
fn oversized_certificate_der_is_rejected_before_parsing() {
    let oversized = oversized_cert_pem();
    let len = oversized.len();
    assert!(len < MAX_PEM_BYTES, "{len}");
    let error = client_config(&[ALPN], Some(&oversized), false).unwrap_err();
    assert!(error.contains("certificate limit"), "{error}");
}

#[test]
fn the_pinned_hash_is_the_leaf_of_the_chain() {
    let (leaf, _) = self_signed();
    let (issuer, _) = self_signed();
    let chain = [leaf.as_slice(), issuer.as_slice()].concat();
    let hash = leaf_sha256_hex(&chain).expect("a certificate");
    assert_eq!(hash.len(), 64);
    assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(leaf_sha256_hex(&leaf).as_deref(), Some(hash.as_str()));
    assert_ne!(leaf_sha256_hex(&issuer).as_deref(), Some(hash.as_str()));
    assert_eq!(leaf_sha256_hex(b"not a certificate"), None);
    let mut oversized = leaf;
    oversized.resize(MAX_PEM_BYTES + 1, b'\n');
    assert_eq!(leaf_sha256_hex(&oversized), None);
}

/// A peer the listener never reads from can make it buffer at most
/// `MAX_UNREAD_BYTES_PER_CONNECTION`, however many streams it opens: QUIC flow
/// control stops the peer's writes there. Without the connection window each
/// of the 16 streams below would take its own 1.25 MB, 20 MB in all.
#[test]
fn a_peer_cannot_make_the_listener_buffer_more_than_its_connection_window() {
    use compio::io::AsyncWrite;

    let (cert, key) = self_signed();
    let server = server_config(&[ALPN], &cert, &key).unwrap();
    let client = client_config(&[ALPN], Some(cert.as_slice()), false).unwrap();
    let runtime = compio::runtime::Runtime::new().unwrap();
    let written = runtime.block_on(async move {
        let server_endpoint = Endpoint::server("127.0.0.1:0", server).await.unwrap();
        let address = server_endpoint.local_addr().unwrap();
        let client_endpoint = Endpoint::client("127.0.0.1:0").await.unwrap();
        let accept = async { server_endpoint.wait_incoming().await?.await.ok() };
        let dial = async {
            client_endpoint
                .connect(address, "localhost", Some(client))
                .ok()?
                .await
                .ok()
        };
        let (accepted, dialed) = compio::time::timeout(
            Duration::from_secs(10),
            futures_util::future::join(accept, dial),
        )
        .await
        .expect("the handshake settles");
        // The listener side stays open and never accepts a stream.
        let _accepted = accepted.expect("the listener accepts the connection");
        let connection = dialed.expect("the client connects");
        let chunk = vec![0_u8; 64 * 1024];
        let mut written = 0_usize;
        for _ in 0..16 {
            let mut stream = connection.open_uni().expect("a stream under the cap opens");
            // Write until flow control holds the stream.
            while let Ok(compio::BufResult(result, _)) =
                compio::time::timeout(Duration::from_millis(300), stream.write(chunk.clone())).await
            {
                written += result.expect("the stream accepts bytes");
            }
            std::mem::forget(stream);
        }
        written
    });
    let window = usize::try_from(MAX_UNREAD_BYTES_PER_CONNECTION).unwrap();
    assert!(
        written <= window,
        "the peer wrote {written} unread bytes past the {window}-byte window"
    );
    assert!(
        written >= window / 2,
        "the window still admits real traffic: {written} bytes"
    );
}
