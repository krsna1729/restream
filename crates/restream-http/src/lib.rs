//! The one constructor of Restream's `reqwest` clients.
//!
//! reqwest is built with `rustls-no-provider`. A client left to reqwest's own
//! rustls setup takes the rustls process-default crypto provider, panics when
//! none is installed, and trusts the platform store. Every builder here hands
//! reqwest a finished rustls `ClientConfig` instead, so no client depends on
//! process state: AWS-LC is its provider, and it trusts webpki-roots plus the
//! roots its caller names. `clippy.toml` bans reqwest's own constructors, and
//! the builder methods that would bring its rustls setup back, everywhere else.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

use std::sync::Arc;

use reqwest::{Client, ClientBuilder};
use restream_core::pem_limits;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};

/// A client builder that trusts webpki-roots.
pub fn client_builder() -> ClientBuilder {
    client_builder_with_tls(tls_config(webpki_roots()))
}

/// A client builder that trusts webpki-roots and every certificate in the PEM
/// bundle `pem`.
pub fn client_builder_with_pem_roots(pem: &[u8]) -> Result<ClientBuilder, String> {
    const WHAT: &str = "HTTP TLS root bundle";
    pem_limits::check_pem_len(WHAT, pem.len())?;
    let mut roots = webpki_roots();
    for (index, certificate) in CertificateDer::pem_slice_iter(pem).enumerate() {
        let position = index + 1;
        pem_limits::check_certificate_count(
            WHAT,
            position,
            pem_limits::MAX_TRUST_BUNDLE_CERTIFICATES,
        )?;
        let certificate =
            certificate.map_err(|error| format!("not a PEM certificate bundle: {error}"))?;
        pem_limits::check_certificate_len(WHAT, position, certificate.as_ref().len())?;
        roots
            .add(certificate)
            .map_err(|error| format!("unusable root certificate: {error}"))?;
    }
    Ok(client_builder_with_tls(tls_config(roots)))
}

/// A client builder that uses `tls` as it is, for a caller that owns its TLS
/// policy (the egress cipher suites and trust roots).
pub fn client_builder_with_tls(tls: ClientConfig) -> ClientBuilder {
    #[expect(
        clippy::disallowed_methods,
        reason = "the single reqwest client constructor (clippy.toml)"
    )]
    Client::builder().tls_backend_preconfigured(tls)
}

/// [`client_builder`] with no other settings. Like `reqwest::Client::new`, it
/// panics only if the connector cannot be built; it never needs a crypto
/// provider installed.
pub fn client() -> Client {
    client_builder()
        .build()
        .expect("an HTTP client with preconfigured TLS builds")
}

fn webpki_roots() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

#[allow(clippy::disallowed_methods)]
fn tls_config(roots: RootCertStore) -> ClientConfig {
    let mut config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("the AWS-LC provider supports TLS 1.2 and TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    // What reqwest offers on its own without the `http2` feature; it leaves a
    // preconfigured config's ALPN alone.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use restream_core::pem_limits::{
        MAX_CERTIFICATE_BYTES, MAX_PEM_BYTES, MAX_TRUST_BUNDLE_CERTIFICATES,
    };

    fn self_signed_pem() -> Vec<u8> {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        certified.cert.pem().into_bytes()
    }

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

    #[test]
    fn pem_root_bundle_enforces_byte_and_certificate_limits_at_the_boundary() {
        let cert = self_signed_pem();
        assert!(client_builder_with_pem_roots(&cert).is_ok());

        let mut exact = cert.clone();
        exact.resize(MAX_PEM_BYTES, b'\n');
        assert!(client_builder_with_pem_roots(&exact).is_ok());
        let mut oversized = exact;
        oversized.push(b'\n');
        let error = client_builder_with_pem_roots(&oversized).unwrap_err();
        assert!(error.contains("PEM limit"), "{error}");

        // System CA bundles carry well over the 16-certificate chain bound.
        let os_like = cert.repeat(112);
        assert!(os_like.len() < MAX_PEM_BYTES);
        assert!(client_builder_with_pem_roots(&os_like).is_ok());

        let exact_count = cert.repeat(MAX_TRUST_BUNDLE_CERTIFICATES);
        assert!(exact_count.len() < MAX_PEM_BYTES);
        assert!(client_builder_with_pem_roots(&exact_count).is_ok());
        let too_many = cert.repeat(MAX_TRUST_BUNDLE_CERTIFICATES + 1);
        assert!(too_many.len() < MAX_PEM_BYTES);
        let error = client_builder_with_pem_roots(&too_many).unwrap_err();
        assert!(error.contains("certificate limit"), "{error}");

        let oversized_cert = oversized_cert_pem();
        assert!(oversized_cert.len() < MAX_PEM_BYTES);
        let error = client_builder_with_pem_roots(&oversized_cert).unwrap_err();
        assert!(error.contains("certificate limit"), "{error}");
    }

    #[test]
    fn pem_root_bundle_rejects_malformed_pem() {
        let error = client_builder_with_pem_roots(
            b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        )
        .unwrap_err();
        assert!(error.contains("not a PEM certificate bundle"), "{error}");
    }
}
