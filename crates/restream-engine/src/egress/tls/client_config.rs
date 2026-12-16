//! Rustls client configuration shared by RTMPS and HTTPS HLS transports.
//! Only AES-GCM suites are offered, because those are the suites the kernel
//! can take over (`super::ktls`).
//!
//! Extra trust roots come from one bounded, process-shared cache keyed by
//! configured PEM path. Each refresh reads the file off the Tokio worker and
//! shard threads, compares the SHA-256 fingerprint of the exact bytes, and
//! installs a new `ClientConfig` only when the content changed. A bad or
//! missing update keeps the last-known-good roots and logs a warning; an
//! initial bad path has no last-known-good and still fails validation.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use arc_swap::ArcSwap;
use restream_core::pem_limits;
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{CipherSuite, ClientConfig, ProtocolVersion, RootCertStore};
use sha2::{Digest, Sha256};

pub(crate) fn supports_cipher_suite(version: ProtocolVersion, suite: CipherSuite) -> bool {
    matches!(
        (version, suite),
        (
            ProtocolVersion::TLSv1_2,
            CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
                | CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                | CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
                | CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
        ) | (
            ProtocolVersion::TLSv1_3,
            CipherSuite::TLS13_AES_128_GCM_SHA256 | CipherSuite::TLS13_AES_256_GCM_SHA384
        )
    )
}

fn crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = aws_lc_rs::default_provider();
    provider.cipher_suites.retain(|suite| {
        supports_cipher_suite(ProtocolVersion::TLSv1_2, suite.suite())
            || supports_cipher_suite(ProtocolVersion::TLSv1_3, suite.suite())
    });
    Arc::new(provider)
}

#[allow(clippy::disallowed_methods)]
fn client_config_with_roots(roots: RootCertStore) -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("egress TLS cipher suites support TLS 1.2 and TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

fn default_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

static DEFAULT_CLIENT_CONFIG: LazyLock<Arc<ClientConfig>> =
    LazyLock::new(|| client_config_with_roots(default_roots()));

pub(crate) fn rustls_client_config() -> Arc<ClientConfig> {
    DEFAULT_CLIENT_CONFIG.clone()
}

/// A live handle to one configured trust-root set. Reading the current config
/// is a lock-free `ArcSwap` load plus an `Arc` clone; callers on connection
/// setup never touch the filesystem. Refresh happens through
/// [`resolve_trust_roots`] or [`resolve_trust_roots_async`].
#[derive(Clone)]
pub(crate) struct TrustRootHandle {
    entry: Arc<TrustRootEntry>,
}

impl std::fmt::Debug for TrustRootHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TrustRootHandle")
            .finish_non_exhaustive()
    }
}

impl TrustRootHandle {
    fn fixed(config: Arc<ClientConfig>) -> Self {
        Self {
            entry: Arc::new(TrustRootEntry::fixed(config)),
        }
    }

    /// The roots currently installed for this handle. An existing open TLS
    /// connection keeps the handshake it made; a new connection created after
    /// a refresh reads the new config here.
    pub(crate) fn client_config(&self) -> Arc<ClientConfig> {
        self.entry.current.load().config.clone()
    }

    /// The current config and its monotonic install generation. Caches keyed
    /// by this handle's path use the generation so an older observation that
    /// finishes late cannot replace clients built from a newer config.
    pub(crate) fn config_and_generation(&self) -> (Arc<ClientConfig>, u64) {
        let current = self.entry.current.load();
        (current.config.clone(), current.generation)
    }
}

impl From<Arc<ClientConfig>> for TrustRootHandle {
    fn from(config: Arc<ClientConfig>) -> Self {
        Self::fixed(config)
    }
}

struct TrustRootState {
    config: Arc<ClientConfig>,
    fingerprint: Option<[u8; 32]>,
    generation: u64,
}

#[derive(Default)]
struct InstallState {
    /// Last failed refresh key, so a persistent bad file warns once rather
    /// than on every upload or connection attempt.
    last_failure: Option<String>,
}

struct TrustRootEntry {
    current: ArcSwap<TrustRootState>,
    install: Mutex<InstallState>,
}

enum Observation {
    Unchanged {
        fingerprint: [u8; 32],
    },
    Changed {
        fingerprint: [u8; 32],
        config: Arc<ClientConfig>,
    },
    Failed {
        failure_key: String,
        error: String,
    },
}

enum ApplyOutcome {
    Done(Result<Arc<ClientConfig>, TrustRootError>),
    Retry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrustRootError {
    message: String,
    already_warned: bool,
}

impl TrustRootError {
    fn new(message: String, already_warned: bool) -> Self {
        Self {
            message,
            already_warned,
        }
    }

    fn without_warning(message: String) -> Self {
        Self::new(message, false)
    }

    /// Whether the shared cache already logged this failure's warning.
    pub(crate) fn already_warned(&self) -> bool {
        self.already_warned
    }
}

impl std::fmt::Display for TrustRootError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TrustRootError {}

impl std::ops::Deref for TrustRootError {
    type Target = str;

    fn deref(&self) -> &str {
        &self.message
    }
}

impl TrustRootEntry {
    fn pending() -> Self {
        Self {
            current: ArcSwap::from_pointee(TrustRootState {
                config: rustls_client_config(),
                fingerprint: None,
                generation: 0,
            }),
            install: Mutex::new(InstallState::default()),
        }
    }

    fn fixed(config: Arc<ClientConfig>) -> Self {
        Self {
            current: ArcSwap::from_pointee(TrustRootState {
                config,
                fingerprint: None,
                generation: 0,
            }),
            install: Mutex::new(InstallState::default()),
        }
    }

    fn refresh(&self, path: &str) -> Result<Arc<ClientConfig>, TrustRootError> {
        let mut last_error = None;
        for _ in 0..4 {
            let observed_generation = self.current.load().generation;
            let observation = self.observe(path);
            if let Observation::Failed { error, .. } = &observation {
                last_error = Some(error.clone());
            }
            after_observe(path);
            match self.apply(path, observed_generation, observation) {
                ApplyOutcome::Done(result) => return result,
                ApplyOutcome::Retry => {}
            }
        }
        let current = self.current.load();
        if current.fingerprint.is_some() {
            Ok(current.config.clone())
        } else {
            Err(TrustRootError::without_warning(last_error.unwrap_or_else(
                || "egress TLS trust roots refresh raced with concurrent updates".to_string(),
            )))
        }
    }

    fn observe(&self, path: &str) -> Observation {
        let pem = match read_extra_trust_roots_pem(path) {
            Ok(pem) => pem,
            Err(error) => {
                return Observation::Failed {
                    failure_key: format!("read:{error}"),
                    error,
                };
            }
        };
        let fingerprint: [u8; 32] = Sha256::digest(&pem).into();
        if self.current.load().fingerprint == Some(fingerprint) {
            return Observation::Unchanged { fingerprint };
        }
        match build_extra_roots_config(path, &pem) {
            Ok(config) => Observation::Changed {
                fingerprint,
                config,
            },
            Err(error) => Observation::Failed {
                failure_key: format!("content:{fingerprint:02x?}:{error}"),
                error,
            },
        }
    }

    fn apply(
        &self,
        path: &str,
        observed_generation: u64,
        observation: Observation,
    ) -> ApplyOutcome {
        let mut install = restream_sync::lock::lock(&self.install);
        let current = self.current.load_full();
        match observation {
            Observation::Unchanged { fingerprint } => {
                if current.fingerprint == Some(fingerprint) {
                    if install.last_failure.is_some() {
                        install.last_failure = None;
                    }
                    ApplyOutcome::Done(Ok(current.config.clone()))
                } else {
                    ApplyOutcome::Retry
                }
            }
            Observation::Changed {
                fingerprint,
                config,
            } => {
                if current.fingerprint == Some(fingerprint) {
                    install.last_failure = None;
                    ApplyOutcome::Done(Ok(current.config.clone()))
                } else if current.generation == observed_generation {
                    self.current.store(Arc::new(TrustRootState {
                        config: config.clone(),
                        fingerprint: Some(fingerprint),
                        generation: current.generation.wrapping_add(1),
                    }));
                    install.last_failure = None;
                    ApplyOutcome::Done(Ok(config))
                } else {
                    ApplyOutcome::Retry
                }
            }
            Observation::Failed { failure_key, error } => {
                if current.generation != observed_generation {
                    return ApplyOutcome::Retry;
                }
                let has_last_known_good = current.fingerprint.is_some();
                let is_new_failure = install.last_failure.as_deref() != Some(failure_key.as_str());
                if is_new_failure {
                    install.last_failure = Some(failure_key);
                }
                let config = current.config.clone();
                drop(current);
                drop(install);
                if has_last_known_good {
                    if is_new_failure {
                        tracing::warn!(
                            path,
                            error = %error,
                            "egress TLS extra trust roots unusable; keeping last-known-good roots"
                        );
                    }
                    ApplyOutcome::Done(Ok(config))
                } else {
                    if is_new_failure {
                        tracing::warn!(
                            path,
                            error = %error,
                            "egress TLS extra trust roots unusable; validation failed"
                        );
                    }
                    ApplyOutcome::Done(Err(TrustRootError::new(error, true)))
                }
            }
        }
    }
}

#[cfg(test)]
type AfterObserveHook = Box<dyn FnOnce(&str)>;

#[cfg(test)]
std::thread_local! {
    static AFTER_OBSERVE: std::cell::RefCell<Option<AfterObserveHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn set_after_observe(hook: impl FnOnce(&str) + 'static) {
    AFTER_OBSERVE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
fn after_observe(path: &str) {
    let hook = AFTER_OBSERVE.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook(path);
    }
}

#[cfg(not(test))]
fn after_observe(_path: &str) {}

static TRUST_ROOTS_BY_PATH: LazyLock<Mutex<HashMap<String, Arc<TrustRootEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static DEFAULT_TRUST_ROOTS: LazyLock<TrustRootHandle> =
    LazyLock::new(|| TrustRootHandle::fixed(rustls_client_config()));

pub(crate) fn default_trust_roots_handle() -> TrustRootHandle {
    DEFAULT_TRUST_ROOTS.clone()
}

fn trust_roots_entry(path: &str) -> Arc<TrustRootEntry> {
    let mut entries = restream_sync::lock::lock(&TRUST_ROOTS_BY_PATH);
    if let Some(entry) = entries.get(path) {
        return entry.clone();
    }
    let entry = Arc::new(TrustRootEntry::pending());
    entries.insert(path.to_owned(), entry.clone());
    entry
}

/// Resolves and refreshes the trust roots for `extra_trust_roots_pem_path`.
///
/// With `None`, returns the shared default webpki-roots handle and touches no
/// filesystem. With a configured path, reads that path (the caller must be
/// off Tokio worker and shard threads; use [`resolve_trust_roots_async`]
/// there) and returns a handle whose later reads observe any successful
/// refresh. A failed refresh after a good load keeps the last-known-good
/// roots and logs a warning; a failed initial load returns the validation
/// error.
pub(crate) fn resolve_trust_roots(
    extra_trust_roots_pem_path: Option<&str>,
) -> Result<TrustRootHandle, TrustRootError> {
    let Some(path) = extra_trust_roots_pem_path else {
        return Ok(default_trust_roots_handle());
    };
    let entry = trust_roots_entry(path);
    entry.refresh(path)?;
    Ok(TrustRootHandle { entry })
}

/// [`resolve_trust_roots`] for Tokio control paths: a configured PEM path is
/// read and parsed on the blocking pool, never on the Tokio worker.
pub(crate) async fn resolve_trust_roots_async(
    extra_trust_roots_pem_path: Option<&str>,
) -> Result<TrustRootHandle, TrustRootError> {
    let Some(path) = extra_trust_roots_pem_path else {
        return Ok(default_trust_roots_handle());
    };
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || resolve_trust_roots(Some(&path)))
        .await
        .map_err(|error| {
            TrustRootError::without_warning(format!(
                "egress TLS trust-root read task failed: {error}"
            ))
        })?
}

/// Same trust store as [`rustls_client_config`] plus any CA certificates
/// found in `extra_trust_roots_pem_path`, for private-CA TLS
/// destinations (and, incidentally, for testing against a locally
/// generated cert). Builds a fresh config from the bounded PEM file; production
/// paths use the shared cache through [`resolve_trust_roots`].
#[cfg(test)]
pub(crate) fn rustls_client_config_with_extra_roots(
    extra_trust_roots_pem_path: &str,
) -> Result<Arc<ClientConfig>, String> {
    let pem = read_extra_trust_roots_pem(extra_trust_roots_pem_path)?;
    build_extra_roots_config(extra_trust_roots_pem_path, &pem)
}

fn read_extra_trust_roots_pem(path: &str) -> Result<Vec<u8>, String> {
    let what = format!("egress TLS extra trust roots {path}");
    pem_limits::read_pem_file(Path::new(path))
        .map_err(|error| format!("failed to read {what}: {error}"))
}

fn parse_extra_trust_roots(path: &str, pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let what = format!("egress TLS extra trust roots {path}");
    let mut certs = Vec::new();
    for certificate in CertificateDer::pem_slice_iter(pem) {
        pem_limits::check_certificate_count(
            &what,
            certs.len() + 1,
            pem_limits::MAX_TRUST_BUNDLE_CERTIFICATES,
        )?;
        let certificate =
            certificate.map_err(|error| format!("failed to parse {what}: {error}"))?;
        pem_limits::check_certificate_len(&what, certs.len() + 1, certificate.as_ref().len())?;
        certs.push(certificate);
    }
    if certs.is_empty() {
        return Err(format!(
            "egress TLS extra trust roots file {path} contained no certificates"
        ));
    }
    Ok(certs)
}

fn build_extra_roots_config(path: &str, pem: &[u8]) -> Result<Arc<ClientConfig>, String> {
    let certs = parse_extra_trust_roots(path, pem)?;
    let mut roots = default_roots();
    for certificate in certs {
        roots.add(certificate).map_err(|error| {
            format!(
                "egress TLS extra trust roots file {path} contained an unusable certificate: {error}"
            )
        })?;
    }
    Ok(client_config_with_roots(roots))
}

#[cfg(test)]
fn extra_trust_roots_from_pem_file(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let pem = read_extra_trust_roots_pem(path)?;
    parse_extra_trust_roots(path, &pem)
}

/// Resolves the trust store to use for TLS egress connections: the default
/// webpki-roots-only config when `extra_trust_roots_pem_path` is `None`
/// (the overwhelmingly common case, unchanged cost), or that plus the
/// configured extra CA certificates otherwise. Reads the configured path on
/// the calling thread; async paths must use [`resolve_trust_roots_async`].
pub(crate) fn resolve_client_config(
    extra_trust_roots_pem_path: Option<&str>,
) -> Result<Arc<ClientConfig>, TrustRootError> {
    match extra_trust_roots_pem_path {
        Some(path) => resolve_trust_roots(Some(path)).map(|handle| handle.client_config()),
        None => Ok(rustls_client_config()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt as _;

    struct ScratchDir(std::path::PathBuf);

    impl ScratchDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "restream-rtmps-trust-roots-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, file_name: &str, contents: &[u8]) -> std::path::PathBuf {
            let path = self.0.join(file_name);
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn self_signed_cert_and_key() -> (Vec<u8>, Vec<u8>) {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        (
            certified.cert.pem().into_bytes(),
            certified.signing_key.serialize_pem().into_bytes(),
        )
    }

    fn self_signed_cert_pem() -> Vec<u8> {
        self_signed_cert_and_key().0
    }

    fn self_signed_with(algorithm: &'static rcgen::SignatureAlgorithm) -> (Vec<u8>, Vec<u8>) {
        let key = rcgen::KeyPair::generate_for(algorithm).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        (cert.pem().into_bytes(), key.serialize_pem().into_bytes())
    }

    /// Run a TLS handshake in memory. Returns whether both peers finished the
    /// handshake without a certificate or protocol error.
    fn tls_handshake_accepts(
        client_config: Arc<ClientConfig>,
        cert_pem: &[u8],
        key_pem: &[u8],
        server_name: &str,
    ) -> bool {
        use rustls::pki_types::{PrivateKeyDer, ServerName};
        use rustls::{ClientConnection, ServerConfig, ServerConnection};

        let Some(cert) = CertificateDer::pem_slice_iter(cert_pem)
            .next()
            .and_then(Result::ok)
        else {
            return false;
        };
        let Ok(key) = PrivateKeyDer::from_pem_slice(key_pem) else {
            return false;
        };
        let server_config =
            ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key);
        let Ok(server_config) = server_config else {
            return false;
        };
        let Ok(server_name) = ServerName::try_from(server_name.to_owned()) else {
            return false;
        };
        let Ok(mut server) = ServerConnection::new(Arc::new(server_config)) else {
            return false;
        };
        let Ok(mut client) = ClientConnection::new(client_config, server_name) else {
            return false;
        };
        macro_rules! transfer {
            ($buffer:expr, $connection:expr) => {{
                let mut cursor = std::io::Cursor::new(std::mem::take($buffer));
                loop {
                    match $connection.read_tls(&mut cursor) {
                        Ok(0) => break true,
                        Ok(_) => {
                            if $connection.process_new_packets().is_err() {
                                break false;
                            }
                        }
                        Err(_) => break false,
                    }
                }
            }};
        }
        let mut client_to_server = Vec::new();
        let mut server_to_client = Vec::new();
        for _ in 0..64 {
            if !client.is_handshaking() && !server.is_handshaking() {
                return true;
            }
            if client.write_tls(&mut client_to_server).is_err()
                || server.write_tls(&mut server_to_client).is_err()
            {
                return false;
            }
            if !transfer!(&mut client_to_server, &mut server)
                || !transfer!(&mut server_to_client, &mut client)
            {
                return false;
            }
        }
        !client.is_handshaking() && !server.is_handshaking()
    }

    fn oversized_cert_pem() -> Vec<u8> {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params
            .custom_extensions
            .push(rcgen::CustomExtension::from_oid_content(
                &[1, 3, 6, 1, 4, 1, 57264, 99],
                vec![0_u8; pem_limits::MAX_CERTIFICATE_BYTES],
            ));
        params.self_signed(&key).unwrap().pem().into_bytes()
    }

    #[derive(Clone, Default)]
    struct CapturedWarnings(Arc<Mutex<Vec<String>>>);

    impl CapturedWarnings {
        fn matching(&self, needle: &str) -> Vec<String> {
            restream_sync::lock::lock(&self.0)
                .iter()
                .filter(|line| line.contains(needle))
                .cloned()
                .collect()
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturedWarnings {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() == tracing::Level::WARN {
                struct Fields(String);
                impl tracing::field::Visit for Fields {
                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        self.0.push_str(&format!(" {}={value}", field.name()));
                    }

                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        self.0.push_str(&format!(" {}={value:?}", field.name()));
                    }
                }
                let mut fields = Fields(String::new());
                event.record(&mut fields);
                restream_sync::lock::lock(&self.0).push(fields.0);
            }
        }
    }

    #[test]
    fn resolve_client_config_succeeds_with_no_override_configured() {
        // No filesystem access is attempted for the `None` case; this just
        // proves the default path still builds a usable config.
        assert!(resolve_client_config(None).is_ok());
    }

    #[test]
    fn extra_trust_roots_accept_self_signed_and_pq_ml_dsa_certificates() {
        let dir = ScratchDir::new("handshake");
        let (cert, key) = self_signed_cert_and_key();
        let path = dir.write("self-signed.pem", &cert);
        let handle = resolve_trust_roots(Some(path.to_str().unwrap())).unwrap();
        assert!(tls_handshake_accepts(
            handle.client_config(),
            &cert,
            &key,
            "localhost"
        ));
        assert!(
            !tls_handshake_accepts(rustls_client_config(), &cert, &key, "localhost"),
            "the default roots must not trust an unconfigured extra CA"
        );

        let (cert, key) = self_signed_with(&rcgen::PKCS_ML_DSA_65);
        let path = dir.write("ml-dsa.pem", &cert);
        let handle = resolve_trust_roots(Some(path.to_str().unwrap())).unwrap();
        assert!(tls_handshake_accepts(
            handle.client_config(),
            &cert,
            &key,
            "localhost"
        ));
        assert!(
            !tls_handshake_accepts(rustls_client_config(), &cert, &key, "localhost"),
            "the default roots must not trust an unconfigured ML-DSA CA"
        );
    }

    #[test]
    fn concurrent_refresh_cannot_install_an_older_observation_over_newer_content() {
        let dir = ScratchDir::new("ordering");
        let path = dir.write("roots.pem", &self_signed_cert_pem());
        let path_str = path.to_str().unwrap().to_owned();

        let (observed_tx, observed_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let reader_path = path_str.clone();
        let late_reader = std::thread::spawn(move || {
            let hook_path = reader_path.clone();
            set_after_observe(move |seen| {
                assert_eq!(seen, hook_path);
                observed_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            resolve_trust_roots(Some(&reader_path))
                .unwrap()
                .client_config()
        });
        observed_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the older refresh read the old file before blocking");
        let second_pem = self_signed_cert_pem();
        std::fs::write(&path, &second_pem).unwrap();
        let newer = resolve_trust_roots(Some(&path_str))
            .unwrap()
            .client_config();
        release_tx.send(()).unwrap();
        let older = late_reader.join().unwrap();
        assert!(
            Arc::ptr_eq(&older, &newer),
            "a late older observation must not replace the newer trust roots"
        );
        assert!(Arc::ptr_eq(
            &resolve_trust_roots(Some(&path_str))
                .unwrap()
                .client_config(),
            &newer
        ));
    }

    #[test]
    fn egress_tls_client_offers_all_and_only_ktls_aes_gcm_suites() {
        let expected = [
            CipherSuite::TLS13_AES_128_GCM_SHA256,
            CipherSuite::TLS13_AES_256_GCM_SHA384,
            CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        ];
        let config = rustls_client_config();
        let suites = &config.crypto_provider().cipher_suites;
        assert_eq!(suites.len(), expected.len());
        for suite in expected {
            assert!(
                suites.iter().any(|offered| offered.suite() == suite),
                "missing {suite:?}"
            );
        }
    }

    #[test]
    fn extra_trust_roots_from_pem_file_parses_the_configured_certificate() {
        let dir = ScratchDir::new("adds-root");
        let pem_path = dir.write("extra-root.pem", &self_signed_cert_pem());

        let certs = extra_trust_roots_from_pem_file(pem_path.to_str().unwrap()).unwrap();

        assert_eq!(certs.len(), 1);
    }

    #[test]
    fn rustls_client_config_with_extra_roots_succeeds_for_a_valid_certificate() {
        let dir = ScratchDir::new("builds-config");
        let pem_path = dir.write("extra-root.pem", &self_signed_cert_pem());

        assert!(rustls_client_config_with_extra_roots(pem_path.to_str().unwrap()).is_ok());
    }

    #[test]
    fn rustls_client_config_with_extra_roots_rejects_a_missing_file() {
        let error = rustls_client_config_with_extra_roots("/nonexistent/rtmps-trust-roots.pem")
            .unwrap_err();
        assert!(
            error.contains("failed to read"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn rustls_client_config_with_extra_roots_rejects_a_file_with_no_certificates() {
        let dir = ScratchDir::new("no-certs");
        let path = dir.write("not-a-cert.pem", b"this is not PEM data\n");

        let error = rustls_client_config_with_extra_roots(path.to_str().unwrap()).unwrap_err();
        assert!(
            error.contains("no certificates"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn extra_trust_roots_enforce_file_byte_and_certificate_limits_at_the_boundary() {
        let dir = ScratchDir::new("limits");
        let cert = self_signed_cert_pem();

        let mut exact = cert.clone();
        exact.resize(pem_limits::MAX_PEM_BYTES, b'\n');
        let path = dir.write("exact-limit.pem", &exact);
        assert_eq!(
            extra_trust_roots_from_pem_file(path.to_str().unwrap())
                .unwrap()
                .len(),
            1
        );
        let mut oversized = exact;
        oversized.push(b'\n');
        let path = dir.write("oversized.pem", &oversized);
        let error = extra_trust_roots_from_pem_file(path.to_str().unwrap()).unwrap_err();
        assert!(error.contains("PEM limit"), "{error}");

        let os_like = cert.repeat(112);
        assert!(os_like.len() < pem_limits::MAX_PEM_BYTES);
        let path = dir.write("os-like.pem", &os_like);
        assert_eq!(
            extra_trust_roots_from_pem_file(path.to_str().unwrap())
                .unwrap()
                .len(),
            112
        );

        let exact_count = cert.repeat(pem_limits::MAX_TRUST_BUNDLE_CERTIFICATES);
        assert!(exact_count.len() < pem_limits::MAX_PEM_BYTES);
        let path = dir.write("exact-count.pem", &exact_count);
        assert_eq!(
            extra_trust_roots_from_pem_file(path.to_str().unwrap())
                .unwrap()
                .len(),
            pem_limits::MAX_TRUST_BUNDLE_CERTIFICATES
        );
        let too_many = cert.repeat(pem_limits::MAX_TRUST_BUNDLE_CERTIFICATES + 1);
        assert!(too_many.len() < pem_limits::MAX_PEM_BYTES);
        let path = dir.write("too-many.pem", &too_many);
        let error = extra_trust_roots_from_pem_file(path.to_str().unwrap()).unwrap_err();
        assert!(error.contains("certificate limit"), "{error}");

        let path = dir.write("oversized-cert.pem", &oversized_cert_pem());
        let error = extra_trust_roots_from_pem_file(path.to_str().unwrap()).unwrap_err();
        assert!(error.contains("certificate limit"), "{error}");
    }

    #[test]
    fn extra_trust_roots_reject_malformed_pem() {
        let dir = ScratchDir::new("malformed");
        let path = dir.write(
            "malformed.pem",
            b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        );
        let error = extra_trust_roots_from_pem_file(path.to_str().unwrap()).unwrap_err();
        assert!(error.contains("failed to parse"), "{error}");
    }

    #[test]
    fn shared_cache_keeps_paths_separate_and_default_unchanged() {
        let dir = ScratchDir::new("separate-paths");
        let first = dir.write("first.pem", &self_signed_cert_pem());
        let second = dir.write("second.pem", &self_signed_cert_pem());

        let default = rustls_client_config();
        let first_handle = resolve_trust_roots(Some(first.to_str().unwrap())).unwrap();
        let second_handle = resolve_trust_roots(Some(second.to_str().unwrap())).unwrap();
        let first_config = first_handle.client_config();
        let second_config = second_handle.client_config();

        assert!(!Arc::ptr_eq(&first_config, &second_config));
        assert!(!Arc::ptr_eq(&first_config, &default));
        assert!(Arc::ptr_eq(&resolve_client_config(None).unwrap(), &default));
        assert!(Arc::ptr_eq(
            &resolve_trust_roots(None).unwrap().client_config(),
            &default
        ));
    }

    #[test]
    fn shared_cache_reloads_on_content_change_and_keeps_last_known_good() {
        let dir = ScratchDir::new("reload");
        let initial_bytes = self_signed_cert_pem();
        let path = dir.write("roots.pem", &initial_bytes);
        let path = path.to_str().unwrap();
        let handle = resolve_trust_roots(Some(path)).unwrap();
        let initial = handle.client_config();

        // Same bytes: rewriting the file (new mtime) does not build a new
        // config and leaves the live handle unchanged.
        std::fs::write(path, &initial_bytes).unwrap();
        let unchanged = resolve_trust_roots(Some(path)).unwrap().client_config();
        assert!(Arc::ptr_eq(&initial, &unchanged));

        // New valid content: a new config is installed and the existing
        // handle observes it on its next new connection.
        let second = self_signed_cert_pem();
        std::fs::write(path, &second).unwrap();
        let reloaded = resolve_trust_roots(Some(path)).unwrap().client_config();
        assert!(!Arc::ptr_eq(&initial, &reloaded));
        assert!(Arc::ptr_eq(&handle.client_config(), &reloaded));

        // Corrupt replacement: prior good roots stay installed and a warning
        // is logged once for that bad content.
        let warnings = CapturedWarnings::default();
        let dispatch =
            tracing::Dispatch::new(tracing_subscriber::registry().with(warnings.clone()));
        let _guard = tracing::dispatcher::set_default(&dispatch);
        std::fs::write(
            path,
            b"-----BEGIN CERTIFICATE-----\nbad\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let retained = resolve_trust_roots(Some(path)).unwrap().client_config();
        let _ = resolve_trust_roots(Some(path)).unwrap();
        drop(_guard);
        assert!(Arc::ptr_eq(&retained, &reloaded));
        assert!(Arc::ptr_eq(&handle.client_config(), &reloaded));
        let warnings = warnings.matching("last-known-good");
        assert_eq!(warnings.len(), 1, "corrupt update warns once: {warnings:?}");
        assert!(warnings[0].contains(path), "{warnings:?}");

        // Missing replacement also keeps the last-known-good roots.
        let warnings = CapturedWarnings::default();
        let dispatch =
            tracing::Dispatch::new(tracing_subscriber::registry().with(warnings.clone()));
        let _guard = tracing::dispatcher::set_default(&dispatch);
        std::fs::remove_file(path).unwrap();
        let retained = resolve_trust_roots(Some(path)).unwrap().client_config();
        drop(_guard);
        assert!(Arc::ptr_eq(&retained, &reloaded));
        let warnings = warnings.matching("last-known-good");
        assert_eq!(warnings.len(), 1, "missing update warns: {warnings:?}");
    }

    #[test]
    fn malformed_initial_path_still_fails_validation_and_warns_once() {
        let dir = ScratchDir::new("initial-invalid");
        let warnings = CapturedWarnings::default();
        let dispatch =
            tracing::Dispatch::new(tracing_subscriber::registry().with(warnings.clone()));
        let _guard = tracing::dispatcher::set_default(&dispatch);

        let missing = dir.0.join("missing.pem");
        let missing_path = missing.to_str().unwrap();
        let first = resolve_trust_roots(Some(missing_path)).unwrap_err();
        assert!(first.contains("failed to read"), "{first}");
        assert!(first.already_warned());
        let second = resolve_client_config(Some(missing_path)).unwrap_err();
        assert_eq!(first.to_string(), second.to_string());
        assert!(second.contains("failed to read"), "{second}");
        assert!(second.already_warned());

        let malformed = dir.write(
            "malformed.pem",
            b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        );
        let malformed_path = malformed.to_str().unwrap();
        let first = resolve_trust_roots(Some(malformed_path)).unwrap_err();
        assert!(first.contains("failed to parse"), "{first}");
        let second = resolve_trust_roots(Some(malformed_path)).unwrap_err();
        assert_eq!(first.to_string(), second.to_string());
        let third = resolve_client_config(Some(malformed_path)).unwrap_err();
        assert_eq!(first.to_string(), third.to_string());
        assert!(third.contains("failed to parse"), "{third}");

        let oversized = dir.write("oversized.pem", &vec![b'x'; pem_limits::MAX_PEM_BYTES + 1]);
        let oversized_path = oversized.to_str().unwrap();
        let first = resolve_trust_roots(Some(oversized_path)).unwrap_err();
        assert!(first.contains("PEM limit"), "{first}");
        let second = resolve_trust_roots(Some(oversized_path)).unwrap_err();
        assert_eq!(first.to_string(), second.to_string());
        assert!(second.contains("PEM limit"), "{second}");
        drop(_guard);

        for path in [missing_path, malformed_path, oversized_path] {
            let matches = warnings.matching(path);
            assert_eq!(matches.len(), 1, "one warning for {path}: {matches:?}");
            assert!(matches[0].contains("validation failed"), "{matches:?}");
        }
    }
}
