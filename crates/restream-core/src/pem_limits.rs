//! Shared bounds for TLS certificate chains and PEM bundles.
//!
//! Every certificate loader in Restream (MoQ ingest chains and client trust
//! roots, HTTP PEM roots, and egress extra trust roots) enforces the same
//! limits before parsing or after a bounded file read, so an oversized chain
//! or bundle cannot allocate or decode without bound and no loader silently
//! truncates one.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Maximum certificates accepted in one server certificate chain or leaf.
pub const MAX_CHAIN_CERTIFICATES: usize = 16;
/// Maximum certificates accepted in one CA trust-root PEM bundle. System
/// bundles such as Ubuntu's `SSL_CERT_FILE` carry more than 100 roots.
pub const MAX_TRUST_BUNDLE_CERTIFICATES: usize = 512;
/// Maximum DER bytes for one certificate. Generous for RSA, ECDSA and
/// post-quantum certificate signatures while bounding per-certificate parsing.
pub const MAX_CERTIFICATE_BYTES: usize = 64 * 1024;
/// Maximum bytes read or parsed for one PEM input (certificate chain, trust
/// bundle, or private key).
pub const MAX_PEM_BYTES: usize = 2 * 1024 * 1024;

/// Reject PEM input larger than [`MAX_PEM_BYTES`] before decoding it.
pub fn check_pem_len(what: &str, bytes: usize) -> Result<(), String> {
    if bytes > MAX_PEM_BYTES {
        return Err(format!(
            "{what}: {bytes} bytes exceeds the {MAX_PEM_BYTES}-byte PEM limit"
        ));
    }
    Ok(())
}

/// Reject a certificate chain or trust bundle with more than `limit` entries.
/// Use [`MAX_CHAIN_CERTIFICATES`] for a server chain and
/// [`MAX_TRUST_BUNDLE_CERTIFICATES`] for CA roots.
pub fn check_certificate_count(what: &str, count: usize, limit: usize) -> Result<(), String> {
    if count > limit {
        return Err(format!(
            "{what}: {count} certificates exceeds the {limit}-certificate limit"
        ));
    }
    Ok(())
}

/// Reject a decoded certificate larger than [`MAX_CERTIFICATE_BYTES`].
pub fn check_certificate_len(what: &str, index: usize, bytes: usize) -> Result<(), String> {
    if bytes > MAX_CERTIFICATE_BYTES {
        return Err(format!(
            "{what}: certificate {index} is {bytes} bytes, exceeding the {MAX_CERTIFICATE_BYTES}-byte certificate limit"
        ));
    }
    Ok(())
}

/// Read a PEM file while holding at most [`MAX_PEM_BYTES`] in memory.
///
/// Reads one byte past the limit to distinguish an exact-boundary file from an
/// oversized one without trusting a filesystem's reported length.
pub fn read_pem_file(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let mut reader = file.take((MAX_PEM_BYTES as u64) + 1);
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_PEM_BYTES {
        return Err(format!("file exceeds the {MAX_PEM_BYTES}-byte PEM limit"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScratchFile(std::path::PathBuf);

    impl ScratchFile {
        fn new(name: &str, contents: &[u8]) -> Self {
            let path = std::env::temp_dir()
                .join(format!("restream-pem-limits-{name}-{}", std::process::id()));
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }
    }

    impl Drop for ScratchFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn exact_boundary_lengths_are_accepted_and_one_byte_over_is_rejected() {
        assert!(check_pem_len("test", MAX_PEM_BYTES).is_ok());
        assert!(
            check_pem_len("test", MAX_PEM_BYTES + 1)
                .unwrap_err()
                .contains("PEM limit")
        );
        assert!(
            check_certificate_count("test", MAX_CHAIN_CERTIFICATES, MAX_CHAIN_CERTIFICATES).is_ok()
        );
        assert!(
            check_certificate_count("test", MAX_CHAIN_CERTIFICATES + 1, MAX_CHAIN_CERTIFICATES)
                .unwrap_err()
                .contains("certificate limit")
        );
        assert!(
            check_certificate_count(
                "test",
                MAX_TRUST_BUNDLE_CERTIFICATES,
                MAX_TRUST_BUNDLE_CERTIFICATES
            )
            .is_ok()
        );
        assert!(
            check_certificate_count(
                "test",
                MAX_TRUST_BUNDLE_CERTIFICATES + 1,
                MAX_TRUST_BUNDLE_CERTIFICATES
            )
            .unwrap_err()
            .contains("certificate limit")
        );
        assert!(check_certificate_len("test", 1, MAX_CERTIFICATE_BYTES).is_ok());
        assert!(
            check_certificate_len("test", 1, MAX_CERTIFICATE_BYTES + 1)
                .unwrap_err()
                .contains("certificate limit")
        );
    }

    #[test]
    fn read_pem_file_accepts_the_exact_limit_and_rejects_one_byte_over() {
        let exact = ScratchFile::new("exact", &vec![b'x'; MAX_PEM_BYTES]);
        assert_eq!(read_pem_file(&exact.0).unwrap().len(), MAX_PEM_BYTES);

        let over = ScratchFile::new("over", &vec![b'x'; MAX_PEM_BYTES + 1]);
        let error = read_pem_file(&over.0).unwrap_err();
        assert!(error.contains("PEM limit"), "{error}");
    }
}
