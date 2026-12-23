//! Filesystem cache backend.
//!
//! Values are stored in files sharded by the first two characters of the
//! encoded key, under the configured root directory. Each file starts with a
//! small binary header followed by the (optionally deflated) payload:
//!
//! ```text
//! magic "RBCS" (4 bytes) | version (1 byte) | flags (1 byte)
//! | metadata length (u32 LE) | metadata (postcard) | payload
//! ```
//!
//! Writes are atomic: data is written to a temporary file and renamed into
//! place. Reads treat an entry older than `max-age` as missing; a background
//! task deletes such entries.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use async_compression::tokio::bufread::ZlibDecoder;
use async_compression::tokio::write::ZlibEncoder;
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::io::ReaderStream;

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
use rbcs_common::config::FileSystemCacheConfig;
use rbcs_common::digest::{Digest as _, Md5, hex};

use super::{KeyMapper, compression_level};

const STREAM_CHUNK_SIZE: usize = 64 * 1024;
const GC_MAX_SLEEP: Duration = Duration::from_secs(60);

pub struct FileSystemCache {
    root: PathBuf,
    max_age: Duration,
    compression: Option<i32>,
    keys: KeyMapper,
    stop: watch::Sender<bool>,
    gc: Mutex<Option<JoinHandle<()>>>,
}

impl FileSystemCache {
    pub fn new(config: &FileSystemCacheConfig) -> Result<Self, ConfigError> {
        let root = config
            .path
            .clone()
            .unwrap_or_else(rbcs_common::config::default_cache_dir);
        std::fs::create_dir_all(&root)?;
        let (stop, mut stop_rx) = watch::channel(false);
        let gc_root = root.clone();
        let max_age = config.max_age;
        let gc = tokio::spawn(async move {
            loop {
                let oldest = gc_scan(&gc_root, max_age).await;
                let wait = oldest
                    .and_then(|oldest| (oldest + max_age).duration_since(SystemTime::now()).ok())
                    .unwrap_or(max_age)
                    .clamp(Duration::from_secs(1), GC_MAX_SLEEP);
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        });
        Ok(Self {
            root,
            max_age,
            compression: config
                .enable_compression
                .then_some(config.compression_level),
            keys: KeyMapper::new(None, config.digest.as_ref()),
            stop,
            gc: Mutex::new(Some(gc)),
        })
    }

    fn encode_key(&self, key: &str) -> String {
        if self.keys.is_identity() {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.as_bytes())
        } else {
            // KeyMapper::map returns the hex digest when a digest is set.
            self.keys.map(key)
        }
    }

    fn entry_path(&self, encoded_key: &str) -> PathBuf {
        self.root.join(&encoded_key[..2]).join(encoded_key)
    }

    async fn write_file(
        &self,
        tmp: &Path,
        destination: &Path,
        mut metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError> {
        // The ETag is only known once the body has been consumed, so the header
        // is written with a same-length placeholder and rewritten in place.
        metadata.etag = Some(envelope::PLACEHOLDER_ETAG.to_owned());
        let placeholder = envelope::encode_header(&metadata, self.compression.is_some())?;

        let mut file = fs::File::create(tmp).await?;
        file.write_all(&placeholder).await?;
        let mut etag = Md5::new();
        let mut body = body;
        let mut file = match self.compression {
            Some(level) => {
                let mut writer = ZlibEncoder::with_quality(file, compression_level(level));
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    writer.write_all(&chunk).await?;
                }
                tokio::io::AsyncWriteExt::shutdown(&mut writer)
                    .await
                    .map_err(|e| CacheError::backend(format!("failed to compress value: {e}")))?;
                writer.into_inner()
            }
            None => {
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    file.write_all(&chunk).await?;
                }
                file.flush().await?;
                file
            }
        };
        metadata.etag = Some(hex(&etag.finalize()));
        let header = envelope::encode_header(&metadata, self.compression.is_some())?;
        debug_assert_eq!(header.len(), placeholder.len());
        file.seek(SeekFrom::Start(0)).await?;
        file.write_all(&header).await?;
        // tokio completes writes in the background; the rename below must not
        // overtake the rewritten header.
        file.flush().await?;
        drop(file);
        fs::rename(tmp, destination).await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl CacheBackend for FileSystemCache {
    async fn get(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        let encoded = self.encode_key(key);
        let path = self.entry_path(&encoded);
        let file = match fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // An expired entry is a miss; the background task deletes the file.
        let metadata = file.metadata().await?;
        if entry_time(&metadata)
            .is_some_and(|created| is_expired(created, self.max_age, SystemTime::now()))
        {
            return Ok(None);
        }
        let mut file = file;
        let mut prefix = [0u8; envelope::HEADER_LEN];
        file.read_exact(&mut prefix).await.map_err(|error| {
            CacheError::backend(format!("corrupt cache entry '{}': {error}", path.display()))
        })?;
        let metadata_len = envelope::peek_metadata_len(&prefix).map_err(|error| {
            CacheError::backend(format!("corrupt cache entry '{}': {error}", path.display()))
        })?;
        let mut metadata_bytes = vec![0u8; metadata_len as usize];
        file.read_exact(&mut metadata_bytes)
            .await
            .map_err(|error| {
                CacheError::backend(format!("corrupt cache entry '{}': {error}", path.display()))
            })?;
        let mut header = prefix.to_vec();
        header.extend_from_slice(&metadata_bytes);
        let header = envelope::decode_header(&header).map_err(|error| {
            CacheError::backend(format!("corrupt cache entry '{}': {error}", path.display()))
        })?;
        let metadata = header.metadata;
        let compressed = header.compressed;
        let reader = BufReader::with_capacity(STREAM_CHUNK_SIZE, file);
        let body: ByteStream = if compressed {
            let decoder = ZlibDecoder::new(reader);
            Box::pin(ReaderStream::with_capacity(decoder, STREAM_CHUNK_SIZE).map_ok(Bytes::from))
        } else {
            Box::pin(ReaderStream::with_capacity(reader, STREAM_CHUNK_SIZE).map_ok(Bytes::from))
        };
        Ok(Some(CachedValue { metadata, body }))
    }

    async fn put(
        &self,
        key: &str,
        metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError> {
        let encoded = self.encode_key(key);
        if encoded.len() < 2 {
            return Err(CacheError::backend("cache key is too short to be stored"));
        }
        let destination = self.entry_path(&encoded);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).await?;
        }
        let tmp = self
            .root
            .join(format!(".tmp-{:016x}", rand::random::<u64>()));
        match self.write_file(&tmp, &destination, metadata, body).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = fs::remove_file(&tmp).await;
                Err(error)
            }
        }
    }

    async fn close(&self) -> Result<(), CacheError> {
        let _ = self.stop.send(true);
        let task = self.gc.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(task) = task {
            let _ = task.await;
        }
        Ok(())
    }
}

/// Deletes files older than `max_age` and returns the creation time of the
/// oldest surviving entry.
async fn gc_scan(root: &Path, max_age: Duration) -> Option<SystemTime> {
    let now = SystemTime::now();
    let mut oldest: Option<SystemTime> = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let mut entries = match fs::read_dir(&directory).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let metadata = match entry.metadata().await {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            if entry.file_name().to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            let Some(created) = entry_time(&metadata) else {
                continue;
            };
            if is_expired(created, max_age, now) {
                let _ = fs::remove_file(&path).await;
            } else if oldest.is_none_or(|current| created < current) {
                oldest = Some(created);
            }
        }
    }
    oldest
}

/// Time an entry was written: its creation time, or its modification time
/// where the file system does not record one.
fn entry_time(metadata: &std::fs::Metadata) -> Option<SystemTime> {
    metadata.created().or_else(|_| metadata.modified()).ok()
}

/// Whether an entry written at `created` has outlived `max_age` at `now`.
fn is_expired(created: SystemTime, max_age: Duration, now: SystemTime) -> bool {
    created + max_age <= now
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::stream;

    fn config(path: PathBuf, compression: bool) -> FileSystemCacheConfig {
        FileSystemCacheConfig {
            path: Some(path),
            max_age: Duration::from_secs(60),
            digest: None,
            enable_compression: compression,
            compression_level: -1,
        }
    }

    fn body(data: &'static [u8]) -> ByteStream {
        Box::pin(stream::once(async move { Ok(Bytes::from_static(data)) }))
    }

    async fn collect(value: CachedValue) -> Vec<u8> {
        let mut body = value.body;
        let mut result = Vec::new();
        while let Some(chunk) = body.next().await {
            result.extend_from_slice(&chunk.unwrap());
        }
        result
    }

    #[tokio::test]
    async fn roundtrip_with_and_without_compression() {
        for compression in [false, true] {
            let dir = tempfile_dir();
            let cache = FileSystemCache::new(&config(dir.clone(), compression)).unwrap();
            let metadata =
                CacheValueMetadata::new(Some("attachment".into()), Some("text/plain".into()));
            cache
                .put(
                    "some/key",
                    metadata.clone(),
                    body(b"payload payload payload"),
                )
                .await
                .unwrap();
            let value = cache.get("some/key").await.unwrap().unwrap();
            let mut expected = metadata.clone();
            expected.etag =
                Some(rbcs_common::digest::digest_hex("MD5", b"payload payload payload").unwrap());
            assert_eq!(value.metadata, expected);
            assert_eq!(collect(value).await, b"payload payload payload");
            assert!(cache.get("other").await.unwrap().is_none());
            cache.close().await.unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test]
    async fn persists_across_instances() {
        let dir = tempfile_dir();
        {
            let cache = FileSystemCache::new(&config(dir.clone(), true)).unwrap();
            cache
                .put("key", CacheValueMetadata::default(), body(b"persistent"))
                .await
                .unwrap();
            cache.close().await.unwrap();
        }
        {
            let cache = FileSystemCache::new(&config(dir.clone(), true)).unwrap();
            let value = cache.get("key").await.unwrap().unwrap();
            assert_eq!(collect(value).await, b"persistent");
            cache.close().await.unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn gc_removes_expired_entries() {
        let dir = tempfile_dir();
        let mut cfg = config(dir.clone(), false);
        cfg.max_age = Duration::from_millis(1);
        let cache = FileSystemCache::new(&cfg).unwrap();
        cache
            .put("key", CacheValueMetadata::default(), body(b"value"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = gc_scan(&dir, cfg.max_age).await;
        assert!(cache.get("key").await.unwrap().is_none());
        cache.close().await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn get_treats_expired_entries_as_missing() {
        let dir = tempfile_dir();
        let mut cfg = config(dir.clone(), false);
        cfg.max_age = Duration::from_millis(1);
        let cache = FileSystemCache::new(&cfg).unwrap();
        cache
            .put("key", CacheValueMetadata::default(), body(b"value"))
            .await
            .unwrap();
        let path = dir.join("a2").join("a2V5");
        assert!(path.exists());
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(cache.get("key").await.unwrap().is_none());
        // Removing the file is left to the background task.
        assert!(path.exists());
        cache.close().await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn writes_expected_header() {
        let dir = tempfile_dir();
        let cache = FileSystemCache::new(&config(dir.clone(), false)).unwrap();
        cache
            .put("key", CacheValueMetadata::default(), body(b"value"))
            .await
            .unwrap();
        let path = dir.join("a2").join("a2V5");
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            &bytes[..4],
            rbcs_api::envelope::MAGIC,
            "unexpected file header: {:?}",
            &bytes[..bytes.len().min(16)]
        );
        // Once put has returned, the entry on disk is complete: the header
        // holds the real ETag, not the placeholder written ahead of the body.
        let header = rbcs_api::envelope::decode_header(&bytes).unwrap();
        assert_eq!(
            header.metadata.etag,
            Some(rbcs_common::digest::digest_hex("MD5", b"value").unwrap())
        );
        cache.close().await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rbcs-test-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
