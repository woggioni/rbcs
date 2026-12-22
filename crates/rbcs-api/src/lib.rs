//! Core types and traits shared by the RBCS server and its cache backends.
//!
//! Cache backends implement [`CacheBackend`], which is a small asynchronous
//! key/value interface with streaming values. Both in-process caches
//! (in-memory, filesystem) and remote caches (Redis, memcache, S3) implement the
//! same trait, so the HTTP layer does not know where data is stored.

use std::pin::Pin;

use bytes::Bytes;
use futures_core::Stream;

pub mod envelope;
pub mod role;

pub use role::Role;

/// An asynchronous stream of byte chunks.
///
/// Backend and request-body streams share this type so that values can be
/// streamed end to end without being fully buffered in memory.
pub type ByteStream = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

/// Metadata stored alongside a cache value.
///
/// The metadata mirrors the information carried by the headers of the `PUT`
/// request that created the value, plus the `ETag` the backend derives from
/// the value while storing it.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CacheValueMetadata {
    /// Value of the `Content-Disposition` header of the original request.
    pub content_disposition: Option<String>,
    /// Value of the `Content-Type` header of the original request.
    pub mime_type: Option<String>,
    /// Lowercase MD5 hex digest of the value, served as the `ETag` on reads.
    ///
    /// Set by the cache backend while the value is stored. It is absent for
    /// values written before the field existed.
    pub etag: Option<String>,
}

impl CacheValueMetadata {
    pub fn new(content_disposition: Option<String>, mime_type: Option<String>) -> Self {
        Self {
            content_disposition,
            mime_type,
            etag: None,
        }
    }
}

/// A value retrieved from a cache backend.
pub struct CachedValue {
    pub metadata: CacheValueMetadata,
    /// Streaming body of the value.
    pub body: ByteStream,
}

/// Errors produced by cache backends.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// The backend is temporarily unavailable (network failure, remote error...).
    #[error("cache backend error: {0}")]
    Backend(String),
    /// The request body exceeded the configured limit while being stored.
    #[error("request body is too large")]
    ContentTooLarge,
    /// A local I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Any other error.
    #[error(transparent)]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

impl CacheError {
    /// Convenience constructor for backend failures.
    pub fn backend(message: impl Into<String>) -> Self {
        Self::Backend(message.into())
    }

    /// Returns `true` when the error was caused by a request body exceeding
    /// the configured size limit.
    pub fn is_content_too_large(&self) -> bool {
        match self {
            CacheError::ContentTooLarge => true,
            CacheError::Io(error) => error
                .get_ref()
                .is_some_and(|inner| inner.is::<ContentTooLargeError>()),
            _ => false,
        }
    }
}

/// Marker error used to signal that a stream exceeded the size limit.
#[derive(Debug)]
pub struct ContentTooLargeError;

impl std::fmt::Display for ContentTooLargeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request body is too large")
    }
}

impl std::error::Error for ContentTooLargeError {}

/// A storage backend for cached build outputs.
///
/// Methods take the *logical* key as sent by the client; each backend is
/// responsible for applying its own key mapping (prefix, digest, ...) and
/// value encoding.
#[async_trait::async_trait]
pub trait CacheBackend: Send + Sync {
    /// Retrieves the value stored under `key`, or `None` when it does not
    /// exist (or has expired).
    async fn get(&self, key: &str) -> Result<Option<CachedValue>, CacheError>;

    /// Stores `body` under `key`, replacing any previous value.
    ///
    /// Implementations must not report success unless the value has been
    /// durably stored (or, for remote backends, acknowledged).
    async fn put(
        &self,
        key: &str,
        metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError>;

    /// Releases the resources held by the backend. Called once on shutdown.
    async fn close(&self) -> Result<(), CacheError> {
        Ok(())
    }
}
