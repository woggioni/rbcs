//! RBCS client library.
//!
//! Provides an asynchronous client for the RBCS HTTP cache protocol with
//! connection pooling, HTTP basic / TLS client certificate authentication,
//! transparent compression and a configurable retry policy.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rand::Rng as _;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, RETRY_AFTER};
use rustls::RootCertStore;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use url::Url;

use rbcs_api::CacheValueMetadata;
use rbcs_common::config::{ClientAuthenticationConfig, ClientProfileConfig, RetryPolicyConfig};

/// Errors raised by the RBCS client.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("HTTP request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("HTTP status {0}: {1}")]
    Status(u16, String),
    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("invalid client configuration: {0}")]
    Config(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Asynchronous client for one RBCS server profile.
pub struct Client {
    http: reqwest::Client,
    base_url: Url,
    profile: ClientProfileConfig,
}

impl Client {
    /// Builds a client from a connection profile.
    pub fn new(profile: &ClientProfileConfig) -> Result<Self, ClientError> {
        let base_url = Url::parse(&profile.base_url)?;
        let tls = build_tls_config(profile)?;
        let mut builder = reqwest::Client::builder()
            .pool_max_idle_per_host(profile.max_connections)
            .use_preconfigured_tls(tls);
        if let Some(timeout) = profile.connection_timeout {
            builder = builder.connect_timeout(timeout);
        }
        if !profile.connection.read_idle_timeout.is_zero() {
            builder = builder.read_timeout(profile.connection.read_idle_timeout);
        }
        builder = builder
            .gzip(profile.enable_compression)
            .deflate(profile.enable_compression);
        let http = builder
            .build()
            .map_err(|error| ClientError::Config(error.to_string()))?;
        Ok(Self {
            http,
            base_url,
            profile: profile.clone(),
        })
    }

    /// Base URL of the server.
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    fn url_for(&self, key: &str) -> Result<Url, ClientError> {
        Ok(self.base_url.join(key)?)
    }

    fn apply_authentication(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.profile.authentication {
            ClientAuthenticationConfig::Basic(credentials) => {
                request.basic_auth(&credentials.user, Some(&credentials.password))
            }
            _ => request,
        }
    }

    /// Fetches a value, returning `None` when the key is not present.
    pub async fn get(&self, key: &str) -> Result<Option<Bytes>, ClientError> {
        let url = self.url_for(key)?;
        let response = self
            .execute_with_retry(|| self.apply_authentication(self.http.get(url.clone())))
            .await?;
        match response.status() {
            StatusCode::OK => Ok(Some(response.bytes().await?)),
            StatusCode::NOT_FOUND => Ok(None),
            status => Err(ClientError::Status(
                status.as_u16(),
                status.canonical_reason().unwrap_or("").to_string(),
            )),
        }
    }

    /// Stores a value under `key`.
    pub async fn put(
        &self,
        key: &str,
        body: Bytes,
        metadata: &CacheValueMetadata,
    ) -> Result<(), ClientError> {
        let url = self.url_for(key)?;
        let response = self
            .execute_with_retry(|| {
                let mut request = self
                    .apply_authentication(self.http.put(url.clone()))
                    .body(body.clone());
                if let Some(mime_type) = &metadata.mime_type {
                    request = request.header(CONTENT_TYPE, mime_type);
                }
                if let Some(disposition) = &metadata.content_disposition {
                    request = request.header(CONTENT_DISPOSITION, disposition);
                }
                request
            })
            .await?;
        match response.status() {
            StatusCode::CREATED | StatusCode::OK => Ok(()),
            status => Err(ClientError::Status(
                status.as_u16(),
                status.canonical_reason().unwrap_or("").to_string(),
            )),
        }
    }

    /// Performs a `TRACE` health check and returns the echoed payload.
    pub async fn health_check(&self, nonce: &[u8]) -> Result<Bytes, ClientError> {
        let url = self.base_url.clone();
        let response = self
            .execute_with_retry(|| {
                self.apply_authentication(self.http.request(reqwest::Method::TRACE, url.clone()))
                    .body(nonce.to_vec())
            })
            .await?;
        match response.status() {
            StatusCode::OK => Ok(response.bytes().await?),
            status => Err(ClientError::Status(
                status.as_u16(),
                status.canonical_reason().unwrap_or("").to_string(),
            )),
        }
    }

    /// Executes a request applying the configured retry policy.
    async fn execute_with_retry<F>(&self, operation: F) -> Result<reqwest::Response, ClientError>
    where
        F: Fn() -> reqwest::RequestBuilder,
    {
        let Some(policy) = &self.profile.retry_policy else {
            return Ok(operation().send().await?);
        };
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match operation().send().await {
                Ok(response) if attempt < policy.max_attempts => {
                    let retry_after = retry_after(&response);
                    if !is_retryable_status(response.status()) {
                        return Ok(response);
                    }
                    sleep_before_retry(policy, attempt, retry_after).await;
                }
                Ok(response) => return Ok(response),
                Err(error) if attempt < policy.max_attempts => {
                    tracing::debug!("request failed, retrying: {error}");
                    sleep_before_retry(policy, attempt, None).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::SERVICE_UNAVAILABLE
    )
}

fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?;
    let seconds: u64 = value.to_str().ok()?.parse().ok()?;
    Some(Duration::from_secs(seconds))
}

/// Exponential backoff with jitter; a server-provided `Retry-After` caps the
/// computed delay.
async fn sleep_before_retry(
    policy: &RetryPolicyConfig,
    attempt: usize,
    retry_after: Option<Duration>,
) {
    let base = policy.initial_delay.as_secs_f64() * policy.exp.powi(attempt as i32);
    let jitter = rand::rng().random_range(0.5..1.5);
    let mut delay = Duration::from_secs_f64((base * jitter).max(0.0));
    if let Some(retry_after) = retry_after {
        delay = delay.min(retry_after);
    }
    tracing::debug!(
        attempt,
        delay_ms = delay.as_millis(),
        "retrying request after backoff"
    );
    tokio::time::sleep(delay).await;
}

/// Builds the rustls client configuration for a profile.
fn build_tls_config(profile: &ClientProfileConfig) -> Result<ClientConfig, ClientError> {
    let mut roots = RootCertStore::empty();
    let mut verify_server = true;
    match &profile.tls_trust_store {
        Some(trust_store) => {
            verify_server = trust_store.verify_server_certificate;
            let certificates = read_certificates(&trust_store.file)?;
            for certificate in certificates {
                roots.add(certificate).map_err(|error| {
                    ClientError::Config(format!("invalid CA certificate: {error}"))
                })?;
            }
        }
        None => {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
    }
    let builder = ClientConfig::builder().with_root_certificates(roots);
    let config = match &profile.authentication {
        ClientAuthenticationConfig::TlsClient(credentials) => {
            let certificates = read_certificates(&credentials.cert_file)?;
            let key = read_private_key(&credentials.key_file)?;
            builder
                .with_client_auth_cert(certificates, key)
                .map_err(|error| ClientError::Config(format!("invalid client identity: {error}")))?
        }
        _ => builder.with_no_client_auth(),
    };
    if !verify_server {
        let mut config = config;
        config
            .dangerous()
            .set_certificate_verifier(Arc::new(NoVerification));
        return Ok(config);
    }
    Ok(config)
}

fn read_certificates(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>, ClientError> {
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let certificates = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            ClientError::Config(format!("invalid PEM file '{}': {error}", path.display()))
        })?;
    if certificates.is_empty() {
        return Err(ClientError::Config(format!(
            "no certificates found in '{}'",
            path.display()
        )));
    }
    Ok(certificates)
}

fn read_private_key(path: &std::path::Path) -> Result<PrivateKeyDer<'static>, ClientError> {
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|error| {
            ClientError::Config(format!("invalid PEM file '{}': {error}", path.display()))
        })?
        .ok_or_else(|| ClientError::Config(format!("no private key found in '{}'", path.display())))
}

/// Certificate verifier that accepts any certificate; used when
/// `verify-server-certificate = false`.
#[derive(Debug)]
struct NoVerification;

impl ServerCertVerifier for NoVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbcs_common::config::ClientProfileConfig;

    fn profile() -> ClientProfileConfig {
        ClientProfileConfig {
            base_url: "http://127.0.0.1:1/".to_string(),
            max_connections: 4,
            connection_timeout: Some(Duration::from_secs(1)),
            enable_compression: true,
            authentication: ClientAuthenticationConfig::None,
            connection: Default::default(),
            retry_policy: None,
            tls_trust_store: None,
        }
    }

    #[test]
    fn builds_a_client() {
        let client = Client::new(&profile()).unwrap();
        assert_eq!(client.base_url().as_str(), "http://127.0.0.1:1/");
    }

    #[test]
    fn rejects_invalid_base_url() {
        let mut profile = profile();
        profile.base_url = "not a url".to_string();
        assert!(Client::new(&profile).is_err());
    }
}
