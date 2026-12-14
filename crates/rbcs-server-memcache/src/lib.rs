//! Memcache cache backend.
//!
//! Implements the memcached binary protocol directly (GET and SET) with a
//! small per-server connection pool. Values use the shared
//! [`rbcs_api::envelope`] format with an optional zlib-compressed payload,
//! and are distributed among multiple servers with the XOR checksum used by
//! the original RBCS implementation.

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_compression::tokio::write::ZlibEncoder;
use bytes::Bytes;
use flate2::read::ZlibDecoder;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::Instrument as _;
use tracing::trace;

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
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

/// Maps the configured compression level to an `async-compression` level.
fn compression_level(level: i32) -> async_compression::Level {
    match level {
        -1 => async_compression::Level::Default,
        0 => async_compression::Level::Precise(0),
        other => async_compression::Level::Precise(other),
    }
}

pub struct MemcacheBackend {
    servers: Vec<ServerPool>,
    max_age: Duration,
    compression: Option<i32>,
    keys: KeyMapper,
}

impl MemcacheBackend {
    pub fn new(config: &MemcacheCacheConfig) -> Result<Self, ConfigError> {
        let servers = config
            .servers
            .iter()
            .map(|server| ServerPool {
                host: server.host.clone(),
                port: server.port,
                timeout: server.connection_timeout,
                max_connections: server.max_connections,
                idle: Mutex::new(Vec::new()),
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

    fn select(&self, key: &[u8]) -> &ServerPool {
        &self.servers[select_index(key, self.servers.len())]
    }

    async fn encode_value(
        &self,
        metadata: &CacheValueMetadata,
        body: ByteStream,
    ) -> Result<Vec<u8>, CacheError> {
        let mut value = envelope::encode_header(metadata, self.compression.is_some())?;
        let mut body = body;
        match self.compression {
            Some(level) => {
                let mut encoder = ZlibEncoder::with_quality(Vec::new(), compression_level(level));
                while let Some(chunk) = body.next().await {
                    encoder.write_all(&chunk?).await?;
                }
                tokio::io::AsyncWriteExt::shutdown(&mut encoder)
                    .await
                    .map_err(|error| CacheError::backend(format!("compression failed: {error}")))?;
                value.extend_from_slice(&encoder.into_inner());
            }
            None => {
                while let Some(chunk) = body.next().await {
                    value.extend_from_slice(&chunk?);
                }
            }
        }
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

struct ServerPool {
    host: String,
    port: u16,
    timeout: Duration,
    max_connections: usize,
    idle: Mutex<Vec<TcpStream>>,
}

impl ServerPool {
    fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    async fn acquire(&self) -> Result<TcpStream, CacheError> {
        if let Some(stream) = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Ok(stream);
        }
        let stream = tokio::time::timeout(
            self.timeout,
            TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| {
            CacheError::backend(format!(
                "connection to memcache {} timed out",
                self.endpoint()
            ))
        })?
        .map_err(|error| {
            CacheError::backend(format!(
                "cannot connect to memcache {}: {error}",
                self.endpoint()
            ))
        })?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }

    fn release(&self, stream: TcpStream) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < self.max_connections {
            idle.push(stream);
        }
    }

    async fn execute(
        &self,
        opcode: u8,
        key: &[u8],
        extras: &[u8],
        value: &[u8],
    ) -> Result<(u16, Vec<u8>), CacheError> {
        let mut stream = self.acquire().await?;
        let result = tokio::time::timeout(
            self.timeout,
            memcache_request(&mut stream, opcode, key, extras, value),
        )
        .await;
        match result {
            Ok(Ok(response)) => {
                self.release(stream);
                Ok(response)
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(CacheError::backend(format!(
                "memcache request to {} timed out",
                self.endpoint()
            ))),
        }
    }
}

async fn memcache_request(
    stream: &mut TcpStream,
    opcode: u8,
    key: &[u8],
    extras: &[u8],
    value: &[u8],
) -> Result<(u16, Vec<u8>), CacheError> {
    let total_body = extras.len() + key.len() + value.len();
    let mut header = [0u8; 24];
    header[0] = REQUEST_MAGIC;
    header[1] = opcode;
    header[2..4].copy_from_slice(&(key.len() as u16).to_be_bytes());
    header[4] = extras.len() as u8;
    header[8..12].copy_from_slice(&(total_body as u32).to_be_bytes());
    stream.write_all(&header).await?;
    stream.write_all(extras).await?;
    stream.write_all(key).await?;
    stream.write_all(value).await?;
    stream.flush().await?;

    let mut response = [0u8; 24];
    stream.read_exact(&mut response).await?;
    if response[0] != RESPONSE_MAGIC {
        return Err(CacheError::backend("invalid memcache response magic"));
    }
    let status = u16::from_be_bytes([response[6], response[7]]);
    let body_len =
        u32::from_be_bytes([response[8], response[9], response[10], response[11]]) as usize;
    let mut body = vec![0u8; body_len];
    stream.read_exact(&mut body).await?;
    trace!(status, body_len, "memcache response received");
    Ok((status, body))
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
        let (status, body) = self
            .select(storage_key)
            .execute(OP_GET, storage_key, &[], &[])
            .await?;
        match status {
            STATUS_SUCCESS => {
                if body.len() < 4 {
                    return Err(CacheError::backend("truncated memcache GET response"));
                }
                let header = envelope::decode_header(&body[4..])?;
                let payload = &body[4 + header.len..];
                let data = if header.compressed {
                    let mut decoder = ZlibDecoder::new(payload);
                    let mut decompressed = Vec::new();
                    decoder.read_to_end(&mut decompressed).map_err(|error| {
                        CacheError::backend(format!("decompression failed: {error}"))
                    })?;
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
            STATUS_KEY_NOT_FOUND => Ok(None),
            other => Err(status_error(other)),
        }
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
        let value = self.encode_value(&metadata, body).await?;
        let mut extras = [0u8; 8];
        extras[4..8].copy_from_slice(&encode_expiry(self.max_age).to_be_bytes());
        let (status, _) = self
            .select(storage_key)
            .execute(OP_SET, storage_key, &extras, &value)
            .await?;
        if status != STATUS_SUCCESS {
            return Err(status_error(status));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbcs_common::config::MemcacheServerConfig;
    use std::collections::HashMap;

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
    /// backend without an external dependency.
    async fn spawn_mock_server() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let store: std::sync::Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>> =
                std::sync::Arc::new(Mutex::new(HashMap::new()));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let store = std::sync::Arc::clone(&store);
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
                        stream.read_exact(&mut body).await.unwrap();
                        let key = body[extras_len..extras_len + key_len].to_vec();
                        let value = body[extras_len + key_len..].to_vec();
                        match opcode {
                            OP_GET => {
                                let found = store.lock().unwrap().get(&key).cloned();
                                match found {
                                    Some(value) => {
                                        let mut body = vec![0u8; 4];
                                        body.extend_from_slice(&value);
                                        write_response(&mut stream, opcode, STATUS_SUCCESS, &body)
                                            .await;
                                    }
                                    None => {
                                        write_response(
                                            &mut stream,
                                            opcode,
                                            STATUS_KEY_NOT_FOUND,
                                            &[],
                                        )
                                        .await;
                                    }
                                }
                            }
                            OP_SET => {
                                store.lock().unwrap().insert(key, value);
                                write_response(&mut stream, opcode, STATUS_SUCCESS, &[]).await;
                            }
                            _ => {
                                write_response(&mut stream, opcode, 0x0081, &[]).await;
                            }
                        }
                    }
                });
            }
        });
        address
    }

    async fn write_response(stream: &mut TcpStream, opcode: u8, status: u16, body: &[u8]) {
        let mut header = [0u8; 24];
        header[0] = RESPONSE_MAGIC;
        header[1] = opcode;
        header[6..8].copy_from_slice(&status.to_be_bytes());
        header[8..12].copy_from_slice(&(body.len() as u32).to_be_bytes());
        stream.write_all(&header).await.unwrap();
        stream.write_all(body).await.unwrap();
        stream.flush().await.unwrap();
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
            let address = spawn_mock_server().await;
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
            assert_eq!(value.metadata, metadata);
            assert_eq!(collect(value).await, b"memcache payload");
            assert!(backend.get("missing").await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn rejects_oversized_keys() {
        let address = spawn_mock_server().await;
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
}
