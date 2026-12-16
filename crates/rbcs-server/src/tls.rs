//! TLS support based on OpenSSL.
//!
//! Certificates and keys are read from PEM files. When a client CA file is
//! configured, client certificates are requested and verified against it;
//! they can be required with `require-client-certificate = true`.

use std::io;
use std::path::{Path, PathBuf};

use openssl::error::ErrorStack;
use openssl::ssl::{SslAcceptor, SslContext, SslFiletype, SslMethod, SslVerifyMode};
use openssl::stack::Stack;
use openssl::x509::{X509, X509Name};

use rbcs_common::config::TlsConfig;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("failed to read TLS file '{}': {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("invalid TLS configuration: {0}")]
    Invalid(String),
}

/// Builds the server TLS context from the configuration.
pub fn build_context(config: &TlsConfig) -> Result<SslContext, TlsError> {
    read(&config.cert_file)?;
    read(&config.key_file)?;

    let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).map_err(invalid)?;
    // OpenSSL refuses to resume sessions established with client certificates
    // when the server has no session ID context.
    builder.set_session_id_context(b"rbcs").map_err(invalid)?;
    builder
        .set_certificate_chain_file(&config.cert_file)
        .map_err(invalid)?;
    builder
        .set_private_key_file(&config.key_file, SslFiletype::PEM)
        .map_err(invalid)?;
    builder.check_private_key().map_err(invalid)?;

    if let Some(client_ca_file) = &config.client_ca_file {
        builder.set_ca_file(client_ca_file).map_err(invalid)?;
        builder.set_client_ca_list(ca_names(client_ca_file)?);
        builder.set_verify(if config.require_client_certificate {
            SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT
        } else {
            SslVerifyMode::PEER
        });
    }

    Ok(builder.build().into_context())
}

/// OpenSSL reports unreadable files as obscure error stacks, so they are read
/// first to get an error message with the path in it.
fn read(path: &Path) -> Result<Vec<u8>, TlsError> {
    std::fs::read(path).map_err(|source| TlsError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// Subject names of the CAs in `path`. They are advertised in the
/// certificate request so that clients holding several identities pick one
/// this server can verify.
fn ca_names(path: &Path) -> Result<Stack<X509Name>, TlsError> {
    let pem = read(path)?;
    let mut names = Stack::new().map_err(invalid)?;
    for certificate in X509::stack_from_pem(&pem).map_err(invalid)? {
        let name = certificate.subject_name().to_owned().map_err(invalid)?;
        names.push(name).map_err(invalid)?;
    }
    Ok(names)
}

fn invalid(error: ErrorStack) -> TlsError {
    TlsError::Invalid(error.to_string())
}
