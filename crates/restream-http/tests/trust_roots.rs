//! Trust roots and negotiated TLS groups against a self-signed HTTPS origin.
//!
//! This binary holds one test: it sets `SSL_CERT_FILE`, which only a test
//! alone in its process can do soundly.

use std::net::SocketAddr;
use std::sync::Arc;

use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{NamedGroup, ServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

#[test]
fn clients_trust_webpki_roots_and_named_pem_roots_without_a_process_provider() {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let pem = certified.cert.pem();
    let pem_path =
        std::env::temp_dir().join(format!("restream-http-trust-{}.pem", std::process::id()));
    std::fs::write(&pem_path, &pem).unwrap();
    // The platform store (rustls-platform-verifier, reqwest's own default)
    // reads this variable, so a client trusting the platform store would
    // accept the server below; webpki-roots does not.
    // SAFETY: this is the only test in its binary, and it sets the variable
    // before it starts the runtime, so no other thread reads the environment.
    unsafe { std::env::set_var("SSL_CERT_FILE", &pem_path) };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (address, server) = start_origin(aws_lc_rs::default_provider(), &certified).await;

            let untrusted = get(restream_http::client_builder(), address).await;
            let error = untrusted.expect_err("a self-signed server is not in webpki-roots");
            assert!(
                format!("{error:?}").contains("UnknownIssuer"),
                "rejected for its issuer: {error:?}"
            );

            let named = restream_http::client_builder_with_pem_roots(pem.as_bytes()).unwrap();
            let status = get(named, address).await.expect("its PEM root is trusted");
            assert_eq!(status, reqwest::StatusCode::OK);
            assert_eq!(server.await.unwrap(), NamedGroup::X25519MLKEM768);

            let mut classical = aws_lc_rs::default_provider();
            classical
                .kx_groups
                .retain(|group| group.name() == NamedGroup::X25519);
            let (address, server) = start_origin(classical, &certified).await;
            let named = restream_http::client_builder_with_pem_roots(pem.as_bytes()).unwrap();
            let status = get(named, address).await.expect("classical TLS peer works");
            assert_eq!(status, reqwest::StatusCode::OK);
            assert_eq!(server.await.unwrap(), NamedGroup::X25519);

            let pq_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ML_DSA_65).unwrap();
            let pq_cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
                .unwrap()
                .self_signed(&pq_key)
                .unwrap();
            let pq_pem = pq_cert.pem();
            let pq = rcgen::CertifiedKey {
                cert: pq_cert,
                signing_key: pq_key,
            };
            let (address, server) = start_origin(aws_lc_rs::default_provider(), &pq).await;
            let named = restream_http::client_builder_with_pem_roots(pq_pem.as_bytes()).unwrap();
            let status = get(named, address)
                .await
                .expect("its ML-DSA PEM root is trusted");
            assert_eq!(status, reqwest::StatusCode::OK);
            assert_eq!(server.await.unwrap(), NamedGroup::X25519MLKEM768);
        });

    // reqwest would have panicked building a client without one; none of
    // them read it or installed it.
    assert!(CryptoProvider::get_default().is_none());
    std::fs::remove_file(&pem_path).unwrap();
}

async fn get(
    builder: reqwest::ClientBuilder,
    address: SocketAddr,
) -> reqwest::Result<reqwest::StatusCode> {
    let client = builder.no_proxy().resolve("localhost", address).build()?;
    let response = client
        .get(format!("https://localhost:{}/", address.port()))
        .send()
        .await?;
    Ok(response.status())
}

async fn start_origin(
    provider: CryptoProvider,
    certified: &rcgen::CertifiedKey<rcgen::KeyPair>,
) -> (SocketAddr, JoinHandle<NamedGroup>) {
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, TlsAcceptor::from(Arc::new(config))));
    (address, server)
}

async fn serve(listener: TcpListener, acceptor: TlsAcceptor) -> NamedGroup {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let Ok(mut stream) = acceptor.accept(stream).await else {
            continue;
        };
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
        let _ = stream.shutdown().await;
        return stream
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .unwrap()
            .name();
    }
}
