//! TLS support based on rustls.
//!
//! Certificates and keys are read from PEM files. When a client CA file is
//! configured, client certificates are requested and verified; they can be
//! required with `require-client-certificate = true`.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;

use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use tokio_rustls::TlsAcceptor;

use rbcs_common::config::TlsConfig;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("failed to read TLS file '{}': {source}", path.display())]
    Read {
        path: std::path::PathBuf,
        source: io::Error,
    },
    #[error("invalid TLS configuration: {0}")]
    Invalid(String),
}

/// Installs the process-wide rustls crypto provider exactly once.
pub fn install_crypto_provider() {
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Builds a TLS acceptor from the server configuration.
pub fn build_acceptor(config: &TlsConfig) -> Result<TlsAcceptor, TlsError> {
    install_crypto_provider();
    let certificates = read_certificates(&config.cert_file)?;
    if certificates.is_empty() {
        return Err(TlsError::Invalid(format!(
            "no certificates found in '{}'",
            config.cert_file.display()
        )));
    }
    let key = read_private_key(&config.key_file)?;
    let builder = rustls::ServerConfig::builder();
    let server_config = match &config.client_ca_file {
        Some(client_ca_file) => {
            let mut roots = RootCertStore::empty();
            for certificate in read_certificates(client_ca_file)? {
                roots
                    .add(certificate)
                    .map_err(|error| TlsError::Invalid(format!("invalid client CA: {error}")))?;
            }
            let verifier_builder = if config.require_client_certificate {
                WebPkiClientVerifier::builder(Arc::new(roots)).build()
            } else {
                WebPkiClientVerifier::builder(Arc::new(roots))
                    .allow_unauthenticated()
                    .build()
            };
            let verifier = verifier_builder
                .map_err(|error| TlsError::Invalid(format!("invalid client CA: {error}")))?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    let server_config = server_config
        .with_single_cert(certificates, key)
        .map_err(|error| TlsError::Invalid(format!("invalid certificate/key pair: {error}")))?;
    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

fn read_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let file = std::fs::File::open(path).map_err(|source| TlsError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = io::BufReader::new(file);
    rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| TlsError::Read {
            path: path.to_path_buf(),
            source,
        })
}

fn read_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
    let file = std::fs::File::open(path).map_err(|source| TlsError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = io::BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|source| TlsError::Read {
            path: path.to_path_buf(),
            source,
        })?
        .ok_or_else(|| TlsError::Invalid(format!("no private key found in '{}'", path.display())))
}
