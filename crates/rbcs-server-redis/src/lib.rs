//! Redis cache backend.
//!
//! Values are stored under the configured key mapping (optional prefix and
//! digest) using the shared [`rbcs_api::envelope`] format, with an optional
//! zlib-compressed payload. Expiry is delegated to Redis through
//! `SET key value EX seconds`.
//!
//! When several servers are configured, keys are distributed among them with
//! the same XOR checksum used by the original RBCS implementation.

use std::io::Read;
use std::time::Duration;

use async_compression::tokio::write::ZlibEncoder;
use bytes::Bytes;
use flate2::read::ZlibDecoder;
use futures_util::StreamExt;
use redis::AsyncCommands;
use redis::aio::ConnectionManager;
use tokio::io::AsyncWriteExt;

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
use rbcs_common::config::{RedisCacheConfig, RedisServerConfig};
use rbcs_common::digest::{Digest as _, Md5, hex};
use rbcs_common::keys::KeyMapper;
use tracing::Instrument as _;

/// Maps the configured compression level to an `async-compression` level.
fn compression_level(level: i32) -> async_compression::Level {
    match level {
        -1 => async_compression::Level::Default,
        0 => async_compression::Level::Precise(0),
        other => async_compression::Level::Precise(other),
    }
}

pub struct RedisBackend {
    connections: Vec<ConnectionManager>,
    max_age: Duration,
    compression: Option<i32>,
    keys: KeyMapper,
}

impl RedisBackend {
    /// Connects to the configured Redis servers.
    pub async fn new(config: &RedisCacheConfig) -> Result<Self, ConfigError> {
        let mut connections = Vec::with_capacity(config.servers.len());
        for server in &config.servers {
            let client = redis::Client::open(connection_info(server)).map_err(|error| {
                ConfigError::Validation(format!(
                    "invalid redis server '{}:{}': {error}",
                    server.host, server.port
                ))
            })?;
            let manager = client.get_connection_manager().await.map_err(|error| {
                ConfigError::Validation(format!(
                    "cannot connect to redis server '{}:{}': {error}",
                    server.host, server.port
                ))
            })?;
            connections.push(manager);
        }
        Ok(Self {
            connections,
            max_age: config.max_age,
            compression: config
                .enable_compression
                .then_some(config.compression_level),
            keys: KeyMapper::new(config.key_prefix.clone(), config.digest.as_ref()),
        })
    }

    fn select(&self, key: &[u8]) -> &ConnectionManager {
        &self.connections[select_index(key, self.connections.len())]
    }

    async fn encode_value(
        &self,
        mut metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<Vec<u8>, CacheError> {
        // The ETag is only known once the body has been consumed, so the
        // payload is encoded first and the header is prepended below.
        let mut etag = Md5::new();
        let mut body = body;
        let payload = match self.compression {
            Some(level) => {
                let mut encoder = ZlibEncoder::with_quality(Vec::new(), compression_level(level));
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    encoder.write_all(&chunk).await?;
                }
                tokio::io::AsyncWriteExt::shutdown(&mut encoder)
                    .await
                    .map_err(|error| CacheError::backend(format!("compression failed: {error}")))?;
                encoder.into_inner()
            }
            None => {
                let mut payload = Vec::new();
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    payload.extend_from_slice(&chunk);
                }
                payload
            }
        };
        metadata.etag = Some(hex(&etag.finalize()));
        let mut value = envelope::encode_header(&metadata, self.compression.is_some())?;
        value.extend_from_slice(&payload);
        Ok(value)
    }
}

/// Distributes keys among `count` servers with the XOR checksum used by the
/// original implementation.
fn select_index(key: &[u8], count: usize) -> usize {
    if count <= 1 {
        return 0;
    }
    let mut checksum: i32 = 0;
    let mut index = 0;
    while key.len() - index > 4 {
        checksum ^= i32::from_be_bytes(key[index..index + 4].try_into().expect("4 bytes"));
        index += 4;
    }
    while index < key.len() {
        checksum ^= i32::from(key[index]);
        index += 1;
    }
    checksum.rem_euclid(count as i32) as usize
}

fn connection_info(server: &RedisServerConfig) -> redis::ConnectionInfo {
    redis::ConnectionInfo {
        addr: redis::ConnectionAddr::Tcp(server.host.clone(), server.port),
        redis: redis::RedisConnectionInfo {
            db: 0,
            username: None,
            password: server.password.clone(),
            protocol: redis::ProtocolVersion::RESP2,
        },
    }
}

fn redis_error(error: redis::RedisError) -> CacheError {
    CacheError::backend(format!("redis error: {error}"))
}

#[async_trait::async_trait]
impl CacheBackend for RedisBackend {
    async fn get(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        self.get_inner(key)
            .instrument(tracing::debug_span!(
                "redis.get",
                "db.system" = "redis",
                "db.operation.name" = "GET"
            ))
            .await
    }

    async fn put(
        &self,
        key: &str,
        metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError> {
        self.put_inner(key, metadata, body)
            .instrument(tracing::debug_span!(
                "redis.set",
                "db.system" = "redis",
                "db.operation.name" = "SET"
            ))
            .await
    }
}

impl RedisBackend {
    async fn get_inner(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        let storage_key = self.keys.map(key);
        let mut connection = self.select(storage_key.as_bytes()).clone();
        let value: Option<Vec<u8>> = connection.get(&storage_key).await.map_err(redis_error)?;
        let Some(value) = value else {
            return Ok(None);
        };
        let header = envelope::decode_header(&value)?;
        let payload = &value[header.len..];
        let data = if header.compressed {
            let mut decoder = ZlibDecoder::new(payload);
            let mut decompressed = Vec::new();
            decoder
                .read_to_end(&mut decompressed)
                .map_err(|error| CacheError::backend(format!("decompression failed: {error}")))?;
            decompressed
        } else {
            payload.to_vec()
        };
        Ok(Some(CachedValue {
            metadata: header.metadata,
            body: Box::pin(futures_util::stream::once(
                async move { Ok(Bytes::from(data)) },
            )),
        }))
    }

    async fn put_inner(
        &self,
        key: &str,
        metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError> {
        let storage_key = self.keys.map(key);
        let value = self.encode_value(metadata, body).await?;
        let mut connection = self.select(storage_key.as_bytes()).clone();
        let seconds = self.max_age.as_secs();
        if seconds > 0 {
            let _: () = connection
                .set_ex(&storage_key, value, seconds)
                .await
                .map_err(redis_error)?;
        } else {
            let _: () = connection
                .set(&storage_key, value)
                .await
                .map_err(redis_error)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_selection_is_deterministic_and_bounded() {
        let key = b"0123456789abcdef";
        let first = select_index(key, 3);
        for _ in 0..10 {
            assert_eq!(select_index(key, 3), first);
        }
        for key in [b"a".as_slice(), b"ab", b"abc", b"abcd", b"abcde"] {
            assert!(select_index(key, 3) < 3);
        }
        assert_eq!(select_index(b"anything", 1), 0);
    }

    #[test]
    fn key_selection_spreads_keys() {
        let mut seen = [false; 4];
        for index in 0..64u32 {
            let key = format!("key-{index}");
            seen[select_index(key.as_bytes(), 4)] = true;
        }
        assert!(seen.iter().all(|used| *used));
    }

    #[test]
    fn connection_info_carries_password() {
        let server = RedisServerConfig {
            host: "localhost".to_string(),
            port: 6379,
            max_connections: 1,
            connection_timeout: Duration::from_secs(1),
            password: Some("secret".to_string()),
        };
        let info = connection_info(&server);
        assert_eq!(info.redis.password.as_deref(), Some("secret"));
        match info.addr {
            redis::ConnectionAddr::Tcp(host, port) => {
                assert_eq!(host, "localhost");
                assert_eq!(port, 6379);
            }
            _ => panic!("expected TCP address"),
        }
    }
}
