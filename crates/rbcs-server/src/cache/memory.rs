//! In-memory cache backend.
//!
//! Values are stored (optionally deflated) in a hash map. Entries expire after
//! `max-age`; when the total stored size exceeds `max-size` the entries with
//! the earliest expiry are evicted first.

use std::collections::{BinaryHeap, HashMap};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_compression::tokio::write::ZlibEncoder;
use bytes::Bytes;
use flate2::read::ZlibDecoder;
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::task::JoinHandle;

use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
use rbcs_common::config::InMemoryCacheConfig;
use rbcs_common::digest::{Digest as _, Md5, hex};

use super::{KeyMapper, compression_level};

struct Entry {
    metadata: CacheValueMetadata,
    payload: Bytes,
    sequence: u64,
}

struct Expiry {
    at: Instant,
    sequence: u64,
    key: String,
}

impl PartialEq for Expiry {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.sequence) == (other.at, other.sequence)
    }
}

impl Eq for Expiry {}

impl PartialOrd for Expiry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Expiry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.at, self.sequence).cmp(&(other.at, other.sequence))
    }
}

#[derive(Default)]
struct Inner {
    map: HashMap<String, Entry>,
    expiry: BinaryHeap<std::cmp::Reverse<Expiry>>,
    size: u64,
    sequence: u64,
}

pub struct MemoryCache {
    max_age: Duration,
    max_size: u64,
    compression: Option<i32>,
    keys: KeyMapper,
    inner: Arc<Mutex<Inner>>,
    gc: Mutex<Option<JoinHandle<()>>>,
    stop: tokio::sync::watch::Sender<bool>,
}

impl MemoryCache {
    pub fn new(config: &InMemoryCacheConfig) -> Result<Self, ConfigError> {
        let (stop, mut stop_rx) = tokio::sync::watch::channel(false);
        let inner = std::sync::Arc::new(Mutex::new(Inner::default()));
        let gc_inner = std::sync::Arc::clone(&inner);
        let gc = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    _ = ticker.tick() => {
                        let mut state = gc_inner.lock().unwrap_or_else(|e| e.into_inner());
                        prune_expired(&mut state, Instant::now());
                    }
                }
            }
        });
        let cache = Self {
            max_age: config.max_age,
            max_size: config.max_size.bytes(),
            compression: config
                .enable_compression
                .then_some(config.compression_level),
            keys: KeyMapper::new(None, config.digest.as_ref()),
            inner,
            gc: Mutex::new(Some(gc)),
            stop,
        };
        Ok(cache)
    }

    /// Collects `body` into the stored payload, returning it with the MD5
    /// hasher fed with the uncompressed value.
    async fn store(&self, body: ByteStream) -> Result<(Bytes, Md5), CacheError> {
        let mut etag = Md5::new();
        match self.compression {
            None => {
                let mut collected = Vec::new();
                let mut body = body;
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    collected.extend_from_slice(&chunk);
                }
                Ok((Bytes::from(collected), etag))
            }
            Some(level) => {
                let mut encoder = ZlibEncoder::with_quality(Vec::new(), compression_level(level));
                let mut body = body;
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    encoder.write_all(&chunk).await?;
                }
                tokio::io::AsyncWriteExt::shutdown(&mut encoder)
                    .await
                    .map_err(|e| CacheError::backend(format!("failed to compress value: {e}")))?;
                Ok((Bytes::from(encoder.into_inner()), etag))
            }
        }
    }
}

fn prune_expired(state: &mut Inner, now: Instant) {
    while let Some(std::cmp::Reverse(expiry)) = state.expiry.peek() {
        if expiry.at > now {
            break;
        }
        let expiry = state.expiry.pop().expect("peeked entry exists").0;
        if let Some(entry) = state.map.get(&expiry.key)
            && entry.sequence == expiry.sequence
        {
            let entry = state.map.remove(&expiry.key).expect("entry exists");
            state.size = state.size.saturating_sub(entry.payload.len() as u64);
        }
    }
}

#[async_trait::async_trait]
impl CacheBackend for MemoryCache {
    async fn get(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        let key = self.keys.map(key);
        let payload = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            prune_expired(&mut state, Instant::now());
            state.map.get(&key).map(|entry| {
                (
                    entry.metadata.clone(),
                    entry.payload.clone(),
                    self.compression.is_some(),
                )
            })
        };
        let Some((metadata, payload, compressed)) = payload else {
            return Ok(None);
        };
        let body = if compressed {
            let mut decoder = ZlibDecoder::new(payload.as_ref());
            let mut decompressed = Vec::new();
            decoder.read_to_end(&mut decompressed).map_err(|e| {
                CacheError::backend(format!("failed to decompress cached value: {e}"))
            })?;
            std::io::Result::Ok(Bytes::from(decompressed))
        } else {
            std::io::Result::Ok(payload)
        };
        Ok(Some(CachedValue {
            metadata,
            body: Box::pin(futures_util::stream::once(async move { body })),
        }))
    }

    async fn put(
        &self,
        key: &str,
        mut metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError> {
        let key = self.keys.map(key);
        let (payload, etag) = self.store(body).await?;
        metadata.etag = Some(hex(&etag.finalize()));
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.sequence += 1;
        let sequence = state.sequence;
        let old = state.map.insert(
            key.clone(),
            Entry {
                metadata,
                payload: payload.clone(),
                sequence,
            },
        );
        state.size += payload.len() as u64;
        if let Some(old) = old {
            state.size = state.size.saturating_sub(old.payload.len() as u64);
        }
        state.expiry.push(std::cmp::Reverse(Expiry {
            at: Instant::now() + self.max_age,
            sequence,
            key: key.clone(),
        }));
        while state.size > self.max_size {
            let Some(std::cmp::Reverse(expiry)) = state.expiry.pop() else {
                break;
            };
            if let Some(entry) = state.map.get(&expiry.key)
                && entry.sequence == expiry.sequence
            {
                let entry = state.map.remove(&expiry.key).expect("entry exists");
                state.size = state.size.saturating_sub(entry.payload.len() as u64);
            }
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), CacheError> {
        let _ = self.stop.send(true);
        let task = self.gc.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(task) = task {
            let _ = task.await;
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::stream;

    fn config(max_age: Duration, max_size: u64, compression: bool) -> InMemoryCacheConfig {
        InMemoryCacheConfig {
            max_age,
            digest: None,
            enable_compression: compression,
            compression_level: -1,
            max_size: rbcs_common::bytesize::ByteSize(max_size),
        }
    }

    fn body(data: &'static [u8]) -> ByteStream {
        Box::pin(stream::once(async move { Ok(Bytes::from_static(data)) }))
    }

    async fn collect(cache: &MemoryCache, key: &str) -> Option<(CacheValueMetadata, Vec<u8>)> {
        let value = cache.get(key).await.unwrap()?;
        let mut body = value.body;
        let mut result = Vec::new();
        while let Some(chunk) = body.next().await {
            result.extend_from_slice(&chunk.unwrap());
        }
        Some((value.metadata, result))
    }

    #[tokio::test]
    async fn put_and_get_roundtrip() {
        for compression in [false, true] {
            let cache =
                MemoryCache::new(&config(Duration::from_secs(60), 1 << 20, compression)).unwrap();
            let metadata =
                CacheValueMetadata::new(Some("inline".into()), Some("text/plain".into()));
            cache
                .put("key", metadata.clone(), body(b"hello world"))
                .await
                .unwrap();
            let (found_metadata, value) = collect(&cache, "key").await.unwrap();
            let mut expected = metadata.clone();
            expected.etag = Some(rbcs_common::digest::digest_hex("MD5", b"hello world").unwrap());
            assert_eq!(found_metadata, expected);
            assert_eq!(value, b"hello world");
            assert!(collect(&cache, "missing").await.is_none());
            cache.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn expires_entries() {
        let cache = MemoryCache::new(&config(Duration::from_millis(20), 1 << 20, false)).unwrap();
        cache
            .put("key", CacheValueMetadata::default(), body(b"value"))
            .await
            .unwrap();
        assert!(collect(&cache, "key").await.is_some());
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(collect(&cache, "key").await.is_none());
        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn evicts_oldest_when_full() {
        let cache = MemoryCache::new(&config(Duration::from_secs(60), 10, false)).unwrap();
        for index in 0..5u8 {
            let payload = vec![index; 5];
            cache
                .put(
                    &format!("key-{index}"),
                    CacheValueMetadata::default(),
                    Box::pin(stream::once(async move { Ok(Bytes::from(payload)) })),
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Only the two most recent entries fit in 10 bytes.
        assert!(collect(&cache, "key-0").await.is_none());
        assert!(collect(&cache, "key-4").await.is_some());
        cache.close().await.unwrap();
    }
}
