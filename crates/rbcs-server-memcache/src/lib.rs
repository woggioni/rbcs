//! Memcache cache backend.
//!
//! Implements the memcached binary protocol directly (GET and SET) with a
//! small per-server connection pool. Values use the shared
//! [`rbcs_api::envelope`] format with an optional zlib-compressed payload,
//! and are distributed among multiple servers with the XOR checksum used by
//! the original RBCS implementation.
//!
//! Values are encoded as they arrive and kept in memory only up to 1 MiB;
//! larger ones are spooled to a temporary file before being sent. Retrieved
//! values are streamed and decompressed on the fly.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::Instrument as _;
use tracing::trace;

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
use rbcs_common::backend::{self, ServerPool};
use rbcs_common::config::MemcacheCacheConfig;
use rbcs_common::keys::KeyMapper;

const REQUEST_MAGIC: u8 = 0x80;
const RESPONSE_MAGIC: u8 = 0x81;
const OP_GET: u8 = 0x00;
const OP_SET: u8 = 0x01;
const STATUS_SUCCESS: u16 = 0x0000;
const STATUS_KEY_NOT_FOUND: u16 = 0x0001;
const MAX_KEY_LEN: usize = 250;
const RELATIVE_EXPIRY_LIMIT: u64 = 60 * 60 * 24 * 30;

pub struct MemcacheBackend {
    servers: Vec<Arc<ServerPool>>,
    max_age: Duration,
    compression: Option<i32>,
    keys: KeyMapper,
}

impl MemcacheBackend {
    pub fn new(config: &MemcacheCacheConfig) -> Result<Self, ConfigError> {
        let servers = config
            .servers
            .iter()
            .map(|server| {
                Arc::new(ServerPool::new(
                    server.host.clone(),
                    server.port,
                    server.connection_timeout,
                    server.max_connections,
                ))
            })
            .collect();
        Ok(Self {
            servers,
            max_age: config.max_age,
            compression: config
                .enable_compression
                .then_some(config.compression_level),
            keys: KeyMapper::new(config.key_prefix.clone(), config.digest.as_ref()),
        })
    }

    fn select(&self, key: &[u8]) -> &Arc<ServerPool> {
        &self.servers[backend::select_index(key, self.servers.len())]
    }
}

/// Sends a request carrying `value_len` bytes read from `value` and
/// returns the complete response, releasing the connection afterwards.
async fn execute<V: AsyncRead + Unpin + Send>(
    pool: &ServerPool,
    opcode: u8,
    key: &[u8],
    extras: &[u8],
    value: &mut V,
    value_len: u64,
) -> Result<(u16, Vec<u8>), CacheError> {
    let (mut stream, _) = pool.acquire().await?;
    let result = tokio::time::timeout(pool.timeout(), async {
        write_request(&mut stream, opcode, key, extras, value, value_len).await?;
        let (status, body_len) = read_response_header(&mut stream).await?;
        let mut body = vec![0u8; body_len];
        stream.read_exact(&mut body).await?;
        Ok((status, body))
    })
    .await;
    match result {
        Ok(Ok(response)) => {
            pool.release(stream);
            Ok(response)
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(CacheError::backend(format!(
            "memcache request to {} timed out",
            pool.endpoint()
        ))),
    }
}

/// Writes a request header followed by extras, key and `value_len` bytes
/// streamed from `value`.
async fn write_request<V: AsyncRead + Unpin>(
    stream: &mut TcpStream,
    opcode: u8,
    key: &[u8],
    extras: &[u8],
    value: &mut V,
    value_len: u64,
) -> Result<(), CacheError> {
    let total_body = extras.len() as u64 + key.len() as u64 + value_len;
    let total_body = u32::try_from(total_body)
        .map_err(|_| CacheError::backend("memcache value is too large"))?;
    let mut header = [0u8; 24];
    header[0] = REQUEST_MAGIC;
    header[1] = opcode;
    header[2..4].copy_from_slice(&(key.len() as u16).to_be_bytes());
    header[4] = extras.len() as u8;
    header[8..12].copy_from_slice(&total_body.to_be_bytes());
    stream.write_all(&header).await?;
    stream.write_all(extras).await?;
    stream.write_all(key).await?;
    let mut remaining = value_len;
    let mut buf = vec![0u8; backend::STREAM_CHUNK_SIZE.min(remaining as usize)];
    while remaining > 0 {
        let read = value.read(&mut buf).await?;
        if read == 0 {
            return Err(CacheError::backend(
                "spooled value is shorter than its length",
            ));
        }
        stream.write_all(&buf[..read]).await?;
        remaining -= read as u64;
    }
    stream.flush().await?;
    Ok(())
}

/// Reads a response header and returns the status and the body length.
async fn read_response_header(stream: &mut TcpStream) -> Result<(u16, usize), CacheError> {
    let mut response = [0u8; 24];
    stream.read_exact(&mut response).await?;
    if response[0] != RESPONSE_MAGIC {
        return Err(CacheError::backend("invalid memcache response magic"));
    }
    let status = u16::from_be_bytes([response[6], response[7]]);
    let body_len =
        u32::from_be_bytes([response[8], response[9], response[10], response[11]]) as usize;
    trace!(status, body_len, "memcache response received");
    Ok((status, body_len))
}

/// Encodes the expiry for the memcached protocol: values up to 30 days are
/// relative, larger values are absolute Unix timestamps.
fn encode_expiry(max_age: Duration) -> u32 {
    let seconds = max_age.as_secs();
    if seconds <= RELATIVE_EXPIRY_LIMIT {
        seconds as u32
    } else {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        (now + seconds) as u32
    }
}

fn status_error(status: u16) -> CacheError {
    let message = match status {
        0x0002 => "key not stored".to_string(),
        0x0003 => "key exists".to_string(),
        0x0004 => "value too large".to_string(),
        0x0005 => "invalid arguments".to_string(),
        0x0006 => "item not stored".to_string(),
        0x0081 => "unknown command".to_string(),
        0x0082 => "out of memory".to_string(),
        other => format!("memcache status 0x{other:04x}"),
    };
    CacheError::backend(message)
}

#[async_trait::async_trait]
impl CacheBackend for MemcacheBackend {
    async fn get(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        self.get_inner(key)
            .instrument(tracing::debug_span!(
                "memcache.get",
                "db.system" = "memcached",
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
                "memcache.set",
                "db.system" = "memcached",
                "db.operation.name" = "SET"
            ))
            .await
    }
}

impl MemcacheBackend {
    async fn get_inner(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        let storage_key = self.keys.map(key);
        let storage_key = storage_key.as_bytes();
        if storage_key.len() > MAX_KEY_LEN {
            return Err(CacheError::backend(format!(
                "memcache key is too long ({} bytes, maximum is {MAX_KEY_LEN})",
                storage_key.len()
            )));
        }
        let pool = Arc::clone(self.select(storage_key));
        let (mut stream, _) = pool.acquire().await?;
        let fetched = tokio::time::timeout(pool.timeout(), async {
            write_request(
                &mut stream,
                OP_GET,
                storage_key,
                &[],
                &mut tokio::io::empty(),
                0,
            )
            .await?;
            let (status, body_len) = read_response_header(&mut stream).await?;
            match status {
                STATUS_SUCCESS => {
                    // memcached prepends 4 bytes of extras to the value.
                    if body_len < 4 + envelope::HEADER_LEN {
                        return Err(CacheError::backend("truncated memcache GET response"));
                    }
                    let header = backend::read_envelope_header(&mut stream, 4).await?;
                    if header.len + 4 > body_len {
                        return Err(CacheError::backend("truncated memcache GET response"));
                    }
                    Ok(Some((header, body_len)))
                }
                STATUS_KEY_NOT_FOUND => {
                    let mut body = vec![0u8; body_len];
                    stream.read_exact(&mut body).await?;
                    Ok(None)
                }
                other => Err(status_error(other)),
            }
        })
        .await
        .map_err(|_| {
            CacheError::backend(format!("memcache request to {} timed out", pool.endpoint()))
        })??;
        let Some((header, body_len)) = fetched else {
            pool.release(stream);
            return Ok(None);
        };
        let payload_len = body_len - 4 - header.len;
        Ok(Some(CachedValue {
            metadata: header.metadata,
            body: backend::stream_payload(
                stream,
                payload_len,
                0,
                header.compressed,
                pool.timeout(),
                move |stream| pool.release(stream),
            ),
        }))
    }

    async fn put_inner(
        &self,
        key: &str,
        metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError> {
        let storage_key = self.keys.map(key);
        let storage_key = storage_key.as_bytes();
        if storage_key.len() > MAX_KEY_LEN {
            return Err(CacheError::backend(format!(
                "memcache key is too long ({} bytes, maximum is {MAX_KEY_LEN})",
                storage_key.len()
            )));
        }
        let (spool, header_len) = backend::spool_value(metadata, body, self.compression).await?;
        let (len, mut value, tmp_file) = spool.into_reader(header_len).await?;
        let mut extras = [0u8; 8];
        extras[4..8].copy_from_slice(&encode_expiry(self.max_age).to_be_bytes());
        let result = execute(
            self.select(storage_key),
            OP_SET,
            storage_key,
            &extras,
            &mut value,
            len,
        )
        .await;
        tmp_file.remove().await;
        let (status, _) = result?;
        if status != STATUS_SUCCESS {
            return Err(status_error(status));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::StreamExt;
    use rbcs_common::backend::{SPOOL_MEMORY_LIMIT, STREAM_CHUNK_SIZE, select_index};
    use rbcs_common::config::MemcacheServerConfig;
    use std::collections::HashMap;
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn key_selection_matches_xor_checksum() {
        assert_eq!(select_index(b"anything", 1), 0);
        let key = b"0123456789abcdef";
        let first = select_index(key, 3);
        for _ in 0..10 {
            assert_eq!(select_index(key, 3), first);
        }
        let mut seen = [false; 4];
        for index in 0..64u32 {
            seen[select_index(format!("key-{index}").as_bytes(), 4)] = true;
        }
        assert!(seen.iter().all(|used| *used));
    }

    #[test]
    fn expiry_encoding() {
        assert_eq!(encode_expiry(Duration::from_secs(60)), 60);
        let absolute = encode_expiry(Duration::from_secs(RELATIVE_EXPIRY_LIMIT + 1000));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        assert!(absolute > now);
    }

    /// Minimal in-process memcached binary protocol server used to test the
    /// backend without an external dependency. Returns its address and the
    /// number of connections it has accepted.
    async fn spawn_mock_server() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            let store: Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let store = Arc::clone(&store);
                tokio::spawn(async move {
                    loop {
                        let mut header = [0u8; 24];
                        if stream.read_exact(&mut header).await.is_err() {
                            break;
                        }
                        let opcode = header[1];
                        let key_len = u16::from_be_bytes([header[2], header[3]]) as usize;
                        let extras_len = header[4] as usize;
                        let total =
                            u32::from_be_bytes([header[8], header[9], header[10], header[11]])
                                as usize;
                        let mut body = vec![0u8; total];
                        if stream.read_exact(&mut body).await.is_err() {
                            break;
                        }
                        let key = body[extras_len..extras_len + key_len].to_vec();
                        let value = body[extras_len + key_len..].to_vec();
                        // A client abandoning a streamed response closes the
                        // connection, which makes the write fail below.
                        let written = match opcode {
                            // Announces a body larger than the one written, then hangs up.
                            OP_GET if key == b"truncated" => {
                                async {
                                    let mut header = [0u8; 24];
                                    header[0] = RESPONSE_MAGIC;
                                    header[1] = opcode;
                                    header[8..12].copy_from_slice(&100u32.to_be_bytes());
                                    stream.write_all(&header).await?;
                                    stream.write_all(&[0u8; 4]).await?;
                                    let header = envelope::encode_header(
                                        &CacheValueMetadata::default(),
                                        false,
                                    )
                                    .unwrap();
                                    stream.write_all(&header).await?;
                                    Err(io::ErrorKind::ConnectionAborted.into())
                                }
                                .await
                            }
                            OP_GET => {
                                let found = store.lock().unwrap().get(&key).cloned();
                                match found {
                                    Some(value) => {
                                        let mut body = vec![0u8; 4];
                                        body.extend_from_slice(&value);
                                        write_response(&mut stream, opcode, STATUS_SUCCESS, &body)
                                            .await
                                    }
                                    None => {
                                        write_response(
                                            &mut stream,
                                            opcode,
                                            STATUS_KEY_NOT_FOUND,
                                            &[],
                                        )
                                        .await
                                    }
                                }
                            }
                            OP_SET => {
                                store.lock().unwrap().insert(key, value);
                                write_response(&mut stream, opcode, STATUS_SUCCESS, &[]).await
                            }
                            _ => write_response(&mut stream, opcode, 0x0081, &[]).await,
                        };
                        if written.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (address, accepted)
    }

    async fn write_response(
        stream: &mut TcpStream,
        opcode: u8,
        status: u16,
        body: &[u8],
    ) -> io::Result<()> {
        let mut header = [0u8; 24];
        header[0] = RESPONSE_MAGIC;
        header[1] = opcode;
        header[6..8].copy_from_slice(&status.to_be_bytes());
        header[8..12].copy_from_slice(&(body.len() as u32).to_be_bytes());
        stream.write_all(&header).await?;
        stream.write_all(body).await?;
        stream.flush().await
    }

    fn config(address: std::net::SocketAddr) -> MemcacheCacheConfig {
        MemcacheCacheConfig {
            servers: vec![MemcacheServerConfig {
                host: address.ip().to_string(),
                port: address.port(),
                max_connections: 2,
                connection_timeout: Duration::from_secs(5),
            }],
            max_age: Duration::from_secs(60),
            digest: None,
            enable_compression: true,
            compression_level: -1,
            key_prefix: None,
        }
    }

    fn body(data: &'static [u8]) -> ByteStream {
        Box::pin(futures_util::stream::once(async move {
            Ok(Bytes::from_static(data))
        }))
    }

    /// Body stream delivering `data` in chunks of `STREAM_CHUNK_SIZE` bytes.
    fn chunked_body(data: Vec<u8>) -> ByteStream {
        let chunks: Vec<_> = data
            .chunks(STREAM_CHUNK_SIZE)
            .map(Bytes::copy_from_slice)
            .collect();
        Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok)))
    }

    fn random_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|_| rand::random::<u8>()).collect()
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
    async fn roundtrip_against_mock_server() {
        for compression in [false, true] {
            let (address, _) = spawn_mock_server().await;
            let mut config = config(address);
            config.enable_compression = compression;
            let backend = MemcacheBackend::new(&config).unwrap();
            let metadata =
                CacheValueMetadata::new(Some("inline".into()), Some("text/plain".into()));
            backend
                .put("some/key", metadata.clone(), body(b"memcache payload"))
                .await
                .unwrap();
            let value = backend.get("some/key").await.unwrap().unwrap();
            let mut expected = metadata.clone();
            expected.etag =
                Some(rbcs_common::digest::digest_hex("MD5", b"memcache payload").unwrap());
            assert_eq!(value.metadata, expected);
            assert_eq!(collect(value).await, b"memcache payload");
            assert!(backend.get("missing").await.unwrap().is_none());
            backend
                .put("empty", metadata.clone(), body(b""))
                .await
                .unwrap();
            let empty = backend.get("empty").await.unwrap().unwrap();
            assert_eq!(
                empty.metadata.etag,
                Some(rbcs_common::digest::digest_hex("MD5", b"").unwrap())
            );
            assert!(collect(empty).await.is_empty());
        }
    }

    #[tokio::test]
    async fn rejects_oversized_keys() {
        let (address, _) = spawn_mock_server().await;
        let backend = MemcacheBackend::new(&config(address)).unwrap();
        let key = "x".repeat(MAX_KEY_LEN + 1);
        assert!(backend.get(&key).await.is_err());
        assert!(
            backend
                .put(&key, CacheValueMetadata::default(), body(b"value"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn round_trips_large_values_through_spool_and_stream() {
        for compression in [false, true] {
            let (address, _) = spawn_mock_server().await;
            let mut config = config(address);
            config.enable_compression = compression;
            let backend = MemcacheBackend::new(&config).unwrap();
            // Random data outgrows the memory limit once encoded in both
            // modes, the zeros only when compression is off, so both spool
            // paths are taken.
            for data in [
                random_bytes(SPOOL_MEMORY_LIMIT + 500_000),
                vec![0u8; 3 * SPOOL_MEMORY_LIMIT],
            ] {
                backend
                    .put(
                        "some/key",
                        CacheValueMetadata::default(),
                        chunked_body(data.clone()),
                    )
                    .await
                    .unwrap();
                let value = backend.get("some/key").await.unwrap().unwrap();
                // The header was spooled behind the payload; both spool kinds
                // must hand it back in front, with the ETag of the raw value.
                assert_eq!(
                    value.metadata.etag,
                    Some(rbcs_common::digest::digest_hex("MD5", &data).unwrap())
                );
                assert_eq!(collect(value).await, data);
            }
        }
    }

    #[tokio::test]
    async fn streamed_get_returns_the_connection_to_the_pool() {
        let (address, accepted) = spawn_mock_server().await;
        let backend = MemcacheBackend::new(&config(address)).unwrap();
        let data = random_bytes(300_000);
        backend
            .put(
                "some/key",
                CacheValueMetadata::default(),
                chunked_body(data.clone()),
            )
            .await
            .unwrap();
        for _ in 0..3 {
            let value = backend.get("some/key").await.unwrap().unwrap();
            assert_eq!(collect(value).await, data);
        }
        assert!(backend.get("missing").await.unwrap().is_none());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    /// Stores under `key` a value large enough to span several streamed
    /// chunks. The payload never contains `0x81`, the response magic byte, so
    /// that stale bytes of an undrained response cannot pass as a header.
    async fn put_large(backend: &MemcacheBackend, key: &str) {
        let data: Vec<u8> = (0..300_000).map(|_| rand::random::<u8>() & 0x7f).collect();
        backend
            .put(key, CacheValueMetadata::default(), chunked_body(data))
            .await
            .unwrap();
    }

    /// Waits until the connection used by a streamed GET is back in the pool
    /// and checks that it is still usable: the response must have been
    /// consumed completely before the connection was handed back.
    async fn assert_connection_reused(backend: &MemcacheBackend) {
        let pool = Arc::clone(backend.select(b"some/key"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while pool.idle_connections() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let value = backend.get("small").await.unwrap().unwrap();
        assert_eq!(collect(value).await, b"small value");
    }

    #[tokio::test]
    async fn unread_get_drains_the_response_so_head_keeps_the_connection() {
        let (address, accepted) = spawn_mock_server().await;
        let backend = MemcacheBackend::new(&config(address)).unwrap();
        put_large(&backend, "some/key").await;
        backend
            .put("small", CacheValueMetadata::default(), body(b"small value"))
            .await
            .unwrap();

        // A HEAD request drops the body without reading a single chunk.
        drop(backend.get("some/key").await.unwrap().unwrap());
        assert_connection_reused(&backend).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn abandoning_a_streamed_get_drains_the_connection_before_reuse() {
        let (address, accepted) = spawn_mock_server().await;
        let mut config = config(address);
        // Uncompressed, so that the stale bytes on the wire are the payload's.
        config.enable_compression = false;
        let backend = MemcacheBackend::new(&config).unwrap();
        put_large(&backend, "some/key").await;
        backend
            .put("small", CacheValueMetadata::default(), body(b"small value"))
            .await
            .unwrap();

        // Stop reading after the first chunk, leaving the response unfinished.
        let mut value = backend.get("some/key").await.unwrap().unwrap();
        assert!(!value.body.next().await.unwrap().unwrap().is_empty());
        drop(value);

        assert_connection_reused(&backend).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn truncated_response_surfaces_as_a_stream_error_and_closes_the_connection() {
        let (address, accepted) = spawn_mock_server().await;
        let backend = MemcacheBackend::new(&config(address)).unwrap();
        backend
            .put("small", CacheValueMetadata::default(), body(b"small value"))
            .await
            .unwrap();

        let mut value = backend.get("truncated").await.unwrap().unwrap();
        let mut failed = false;
        while let Some(chunk) = value.body.next().await {
            failed |= chunk.is_err();
        }
        assert!(failed);

        let value = backend.get("small").await.unwrap().unwrap();
        assert_eq!(collect(value).await, b"small value");
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }
}
