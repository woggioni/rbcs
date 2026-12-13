//! Cache storage backends.

use std::sync::Arc;

use rbcs_api::CacheBackend;
use rbcs_common::ConfigError;
use rbcs_common::config::CacheConfig;

pub mod filesystem;
pub mod memory;

pub(crate) use rbcs_common::keys::KeyMapper;

/// Instantiates the cache backend described by `config`.
pub async fn create_backend(config: &CacheConfig) -> Result<Arc<dyn CacheBackend>, ConfigError> {
    Ok(match config {
        CacheConfig::InMemory(config) => Arc::new(memory::MemoryCache::new(config)?),
        CacheConfig::FileSystem(config) => Arc::new(filesystem::FileSystemCache::new(config)?),
        CacheConfig::Redis(config) => {
            #[cfg(feature = "redis")]
            {
                Arc::new(rbcs_server_redis::RedisBackend::new(config).await?)
            }
            #[cfg(not(feature = "redis"))]
            {
                let _ = config;
                return Err(ConfigError::Validation(
                    "the redis cache backend is not available in this build".to_string(),
                ));
            }
        }
        CacheConfig::Memcache(config) => {
            #[cfg(feature = "memcache")]
            {
                Arc::new(rbcs_server_memcache::MemcacheBackend::new(config)?)
            }
            #[cfg(not(feature = "memcache"))]
            {
                let _ = config;
                return Err(ConfigError::Validation(
                    "the memcache cache backend is not available in this build".to_string(),
                ));
            }
        }
        CacheConfig::S3(config) => {
            #[cfg(feature = "s3")]
            {
                Arc::new(rbcs_server_s3::S3Backend::new(config)?)
            }
            #[cfg(not(feature = "s3"))]
            {
                let _ = config;
                return Err(ConfigError::Validation(
                    "the s3 cache backend is not available in this build".to_string(),
                ));
            }
        }
    })
}

/// Maps the configured compression level to an `async-compression` level.
///
/// `-1` selects the library default, `0` disables compression and `1..=9`
/// selects an explicit level.
pub(crate) fn compression_level(level: i32) -> async_compression::Level {
    match level {
        -1 => async_compression::Level::Default,
        0 => async_compression::Level::Precise(0),
        other => async_compression::Level::Precise(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_mapping() {
        let identity = KeyMapper::new(None, None);
        assert_eq!(identity.map("some/key"), "some/key");

        let sha = KeyMapper::new(None, Some(&"SHA-256".to_string()));
        assert_eq!(
            sha.map("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
