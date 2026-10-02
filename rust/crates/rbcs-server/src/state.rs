//! Shared server state and HTTP error mapping.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hyper::StatusCode;
use rustls::pki_types::CertificateDer;

use rbcs_api::CacheBackend;
use rbcs_common::config::ServerConfig;

use crate::auth::{Authenticator, Rbac, build_rbac};
use crate::throttling::Throttling;

/// Information about the connection carrying a request.
#[derive(Debug)]
pub struct ConnectionInfo {
    /// Client address; the proxy-protocol address when a trusted proxy
    /// forwarded the connection.
    pub peer: SocketAddr,
    /// Certificate chain presented by the client, when TLS is enabled and the
    /// client sent one.
    pub client_cert: Option<Vec<CertificateDer<'static>>>,
    /// Whether the connection is protected by TLS.
    pub tls: bool,
}

/// Immutable state shared by all connections.
pub struct ServerState {
    pub config: ServerConfig,
    pub backend: Arc<dyn CacheBackend>,
    /// Normalized path prefix without trailing slash, when configured.
    pub prefix: Option<PathBuf>,
    pub rbac: Arc<Rbac>,
    pub authenticator: Option<Authenticator>,
    pub throttling: Arc<Throttling>,
}

impl ServerState {
    pub fn new(config: ServerConfig, backend: Arc<dyn CacheBackend>) -> Self {
        let prefix = config.normalized_path().map(|path| {
            let trimmed = path.trim_end_matches('/');
            PathBuf::from(if trimmed.is_empty() { "/" } else { trimmed })
        });
        let rbac = build_rbac(&config);
        let authenticator = Authenticator::from_config(&config);
        let throttling = Arc::new(Throttling::from_config(&config, &rbac));
        Self {
            config,
            backend,
            prefix,
            rbac,
            authenticator,
            throttling,
        }
    }
}

/// An error mapped to an HTTP response.
#[derive(Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub message: String,
    /// Whether the connection should be closed after the response.
    pub close: bool,
    /// Optional `Retry-After` value.
    pub retry_after: Option<Duration>,
}

impl HttpError {
    pub fn status(status: StatusCode) -> Self {
        Self {
            status,
            message: status.canonical_reason().unwrap_or("error").to_string(),
            close: false,
            retry_after: None,
        }
    }

    pub fn with_message(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            close: false,
            retry_after: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::with_message(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found() -> Self {
        Self::status(StatusCode::NOT_FOUND)
    }

    pub fn method_not_allowed() -> Self {
        Self::status(StatusCode::METHOD_NOT_ALLOWED)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::with_message(StatusCode::UNAUTHORIZED, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::with_message(StatusCode::FORBIDDEN, message)
    }

    pub fn too_many_requests(retry_after: Duration) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "too many requests".to_string(),
            close: false,
            retry_after: Some(retry_after),
        }
    }

    pub fn too_large() -> Self {
        let mut error =
            Self::with_message(StatusCode::PAYLOAD_TOO_LARGE, "request body is too large");
        error.close = true;
        error
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::with_message(StatusCode::SERVICE_UNAVAILABLE, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::with_message(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}
