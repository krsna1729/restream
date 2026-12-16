//! TLS 1.3 (rustls with AWS-LC) configurations for the MoQ QUIC endpoints.

use std::sync::Arc;

use compio::quic::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use compio::quic::{ClientConfig, ServerConfig, TransportConfig, VarInt};
use restream_core::pem_limits;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, CryptoProvider, aws_lc_rs};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme, version::TLS13};

pub const MAX_INCOMING_UNI_STREAMS: u32 = 64;
/// Bytes one connection's peer may have sent that the listener has not read
/// yet, across all its streams: QUIC flow control stops the peer's writes
/// there. quinn's default leaves this unbounded, so only each stream's own
/// 1.25 MB window applied, times up to 100 bidirectional and 64
/// unidirectional streams. Reading returns the credit, so 4 MiB still carries
/// 335 Mbit/s at a 100 ms round trip.
pub const MAX_UNREAD_BYTES_PER_CONNECTION: u32 = 4 << 20;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

#[allow(clippy::disallowed_methods)]
pub fn client_config(
    alpn: &[&str],
    extra_ca_pem: Option<&[u8]>,
    insecure_skip_verify: bool,
) -> Result<ClientConfig, String> {
    let provider = provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&TLS13])
        .map_err(|error| format!("MoQ TLS client: {error}"))?;
    let mut config = if insecure_skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SignatureOnlyVerifier(provider)))
            .with_no_client_auth()
    } else {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(pem) = extra_ca_pem {
            let certs = certificates(pem, "MoQ TLS CA", pem_limits::MAX_TRUST_BUNDLE_CERTIFICATES)?;
            for certificate in certs {
                roots
                    .add(certificate)
                    .map_err(|error| format!("MoQ TLS CA: unusable certificate: {error}"))?;
            }
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    config.alpn_protocols = alpn_protocols(alpn);
    let crypto =
        QuicClientConfig::try_from(config).map_err(|error| format!("MoQ TLS client: {error}"))?;
    Ok(ClientConfig::new(Arc::new(crypto)))
}

pub fn server_config(
    alpn: &[&str],
    cert_chain_pem: &[u8],
    key_pem: &[u8],
) -> Result<ServerConfig, String> {
    let certs = certificates(
        cert_chain_pem,
        "MoQ TLS certificate",
        pem_limits::MAX_CHAIN_CERTIFICATES,
    )?;
    pem_limits::check_pem_len("MoQ TLS key", key_pem.len())?;
    let key =
        PrivateKeyDer::from_pem_slice(key_pem).map_err(|error| format!("MoQ TLS key: {error}"))?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS13])
        .map_err(|error| format!("MoQ TLS server: {error}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| format!("MoQ TLS server: {error}"))?;
    config.alpn_protocols = alpn_protocols(alpn);
    let crypto =
        QuicServerConfig::try_from(config).map_err(|error| format!("MoQ TLS server: {error}"))?;
    let mut transport = TransportConfig::default();
    transport.max_concurrent_uni_streams(VarInt::from_u32(MAX_INCOMING_UNI_STREAMS));
    transport.receive_window(VarInt::from_u32(MAX_UNREAD_BYTES_PER_CONNECTION));
    let mut server = ServerConfig::with_crypto(Arc::new(crypto));
    server.transport_config(Arc::new(transport));
    Ok(server)
}

fn alpn_protocols(alpn: &[&str]) -> Vec<Vec<u8>> {
    alpn.iter()
        .map(|protocol| protocol.as_bytes().to_vec())
        .collect()
}

fn certificates(
    pem: &[u8],
    what: &str,
    max_certificates: usize,
) -> Result<Vec<CertificateDer<'static>>, String> {
    pem_limits::check_pem_len(what, pem.len())?;
    let mut certs = Vec::new();
    for certificate in CertificateDer::pem_slice_iter(pem) {
        pem_limits::check_certificate_count(what, certs.len() + 1, max_certificates)?;
        let certificate = certificate.map_err(|error| format!("{what}: {error}"))?;
        pem_limits::check_certificate_len(what, certs.len() + 1, certificate.as_ref().len())?;
        certs.push(certificate);
    }
    if certs.is_empty() {
        return Err(format!("{what}: no certificate in PEM"));
    }
    Ok(certs)
}

pub fn leaf_sha256_hex(pem: &[u8]) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    pem_limits::check_pem_len("MoQ TLS certificate", pem.len()).ok()?;
    let leaf = CertificateDer::pem_slice_iter(pem).next()?.ok()?;
    pem_limits::check_certificate_len("MoQ TLS certificate", 1, leaf.as_ref().len()).ok()?;
    let digest = Sha256::digest(leaf.as_ref());
    Some(
        digest
            .iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            }),
    )
}

#[derive(Debug)]
struct SignatureOnlyVerifier(Arc<CryptoProvider>);

impl ServerCertVerifier for SignatureOnlyVerifier {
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    fn pem_section(der: &[u8]) -> Vec<u8> {
        let encoded = STANDARD.encode(der);
        let mut pem = b"-----BEGIN CERTIFICATE-----\n".to_vec();
        for line in encoded.as_bytes().chunks(64) {
            pem.extend_from_slice(line);
            pem.push(b'\n');
        }
        pem.extend_from_slice(b"-----END CERTIFICATE-----\n");
        pem
    }

    #[test]
    fn certificate_loader_enforces_total_pem_certificate_and_count_boundaries() {
        let mut exact_pem = pem_section(b"certificate");
        let cert_len = exact_pem.len();
        exact_pem.resize(pem_limits::MAX_PEM_BYTES, b'\n');
        let chain = pem_limits::MAX_CHAIN_CERTIFICATES;
        assert_eq!(
            certificates(&exact_pem, "test", chain).unwrap().len(),
            1,
            "padding after the section is ignored"
        );
        assert!(cert_len < pem_limits::MAX_PEM_BYTES);
        exact_pem.push(b'\n');
        let error = certificates(&exact_pem, "test", chain).unwrap_err();
        assert!(error.contains("PEM limit"), "{error}");

        let exact_cert = pem_section(&vec![0_u8; pem_limits::MAX_CERTIFICATE_BYTES]);
        assert_eq!(certificates(&exact_cert, "test", chain).unwrap().len(), 1);
        let oversized_cert = pem_section(&vec![0_u8; pem_limits::MAX_CERTIFICATE_BYTES + 1]);
        let error = certificates(&oversized_cert, "test", chain).unwrap_err();
        assert!(error.contains("certificate limit"), "{error}");

        let one = pem_section(b"certificate");
        let exact_count = one.repeat(pem_limits::MAX_CHAIN_CERTIFICATES);
        assert_eq!(
            certificates(&exact_count, "test", chain).unwrap().len(),
            pem_limits::MAX_CHAIN_CERTIFICATES
        );
        let too_many = one.repeat(pem_limits::MAX_CHAIN_CERTIFICATES + 1);
        let error = certificates(&too_many, "test", chain).unwrap_err();
        assert!(error.contains("certificate limit"), "{error}");
    }

    #[test]
    fn trust_bundle_loader_accepts_os_scale_bundles_and_rejects_above_the_limit() {
        let one = pem_section(b"certificate");
        let trust = pem_limits::MAX_TRUST_BUNDLE_CERTIFICATES;

        let os_like = one.repeat(112);
        assert!(os_like.len() < pem_limits::MAX_PEM_BYTES);
        assert_eq!(certificates(&os_like, "test", trust).unwrap().len(), 112);

        let exact_count = one.repeat(trust);
        assert!(exact_count.len() < pem_limits::MAX_PEM_BYTES);
        assert_eq!(
            certificates(&exact_count, "test", trust).unwrap().len(),
            trust
        );

        let too_many = one.repeat(trust + 1);
        assert!(too_many.len() < pem_limits::MAX_PEM_BYTES);
        let error = certificates(&too_many, "test", trust).unwrap_err();
        assert!(error.contains("certificate limit"), "{error}");
    }

    #[test]
    fn certificate_loader_rejects_malformed_pem() {
        let malformed = b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n";
        let error =
            certificates(malformed, "test", pem_limits::MAX_CHAIN_CERTIFICATES).unwrap_err();
        assert!(error.contains("test:"), "{error}");
    }

    #[test]
    fn client_trust_store_rejects_a_bundle_with_an_unusable_certificate() {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let mut bundle = certified.cert.pem().into_bytes();
        bundle.extend_from_slice(&pem_section(b"not a certificate"));
        let error = client_config(&["moq-lite-06"], Some(&bundle), false).unwrap_err();
        assert!(error.contains("MoQ TLS CA"), "{error}");
        assert!(error.contains("unusable certificate"), "{error}");
        assert!(
            client_config(
                &["moq-lite-06"],
                Some(certified.cert.pem().as_bytes()),
                false
            )
            .is_ok()
        );
    }
}
