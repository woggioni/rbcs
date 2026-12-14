//! Process-wide TLS setup.

use std::sync::OnceLock;

/// Installs the process-wide rustls crypto provider exactly once.
///
/// AWS-LC is required for ECDSA P-521 keys, which `ring` can neither sign
/// with nor verify. reqwest never selects a provider on its own, so this has
/// to run before the first HTTP client is built.
pub fn install_crypto_provider() {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}
