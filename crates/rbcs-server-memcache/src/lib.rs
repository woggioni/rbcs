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

use std::io::{self, Cursor, SeekFrom};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_compression::tokio::write::{ZlibDecoder, ZlibEncoder};
use bytes::Bytes;
use futures_util::StreamExt;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::Instrument as _;
use tracing::{trace, warn};

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
use rbcs_common::config::MemcacheCacheConfig;
use rbcs_common::digest::{Digest as _, Md5, hex};
use rbcs_common::keys::KeyMapper;

const REQUEST_MAGIC: u8 = 0x80;
const RESPONSE_MAGIC: u8 = 0x81;
const OP_GET: u8 = 0x00;
const OP_SET: u8 = 0x01;
const STATUS_SUCCESS: u16 = 0x0000;
const STATUS_KEY_NOT_FOUND: u16 = 0x0001;
const MAX_KEY_LEN: usize = 250;
const RELATIVE_EXPIRY_LIMIT: u64 = 60 * 60 * 24 * 30;
/// Encoded values are kept in memory up to this size while being stored,
/// larger ones are spooled to a temporary file.
const SPOOL_MEMORY_LIMIT: usize = 0x10_0000;
/// Size of the chunks exchanged with memcached.
const STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// Maps the configured compression level to an `async-compression` level.
fn compression_level(level: i32) -> async_compression::Level {
    match level {
        -1 => async_compression::Level::Default,
        0 => async_compression::Level::Precise(0),
        other => async_compression::Level::Precise(other),
    }
}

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
                Arc::new(ServerPool {
                    host: server.host.clone(),
                    port: server.port,
                    timeout: server.connection_timeout,
                    max_connections: server.max_connections,
                    idle: Mutex::new(Vec::new()),
                })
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
        &self.servers[select_index(key, self.servers.len())]
    }

    /// Encodes the value into a [`Spool`] while it is being received and
    /// returns the spool with the length of its envelope header. The header is
    /// written last, behind the payload, because it carries the ETag, which is
    /// only known once the whole value has been read; [`Spool::into_reader`]
    /// puts it back in front.
    async fn spool_value(
        &self,
        mut metadata: CacheValueMetadata,
        mut body: ByteStream,
    ) -> Result<(Spool, usize), CacheError> {
        let mut etag = Md5::new();
        let mut spool = Spool::default();
        match self.compression {
            Some(level) => {
                let mut encoder = ZlibEncoder::with_quality(spool, compression_level(level));
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    encoder.write_all(&chunk).await?;
                    encoder.get_mut().spill().await?;
                }
                encoder
                    .shutdown()
                    .await
                    .map_err(|error| CacheError::backend(format!("compression failed: {error}")))?;
                spool = encoder.into_inner();
            }
            None => {
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    etag.update(&chunk);
                    spool.write_all(&chunk).await?;
                    spool.spill().await?;
                }
            }
        }
        metadata.etag = Some(hex(&etag.finalize()));
        let header = envelope::encode_header(&metadata, self.compression.is_some())?;
        spool.write_all(&header).await?;
        Ok((spool, header.len()))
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

/// Receives a value while it is encoded: bytes are kept in memory until they
/// exceed [`SPOOL_MEMORY_LIMIT`], after which they are written to a temporary
/// file that is removed once the value has been sent.
#[derive(Default)]
struct Spool {
    memory: Vec<u8>,
    file: Option<BufWriter<File>>,
    tmp_file: TempFileGuard,
}

impl AsyncWrite for Spool {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match &mut this.file {
            None => {
                this.memory.extend_from_slice(buf);
                Poll::Ready(Ok(buf.len()))
            }
            Some(file) => Pin::new(file).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .file
            .as_mut()
            .map_or(Poll::Ready(Ok(())), |file| Pin::new(file).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .file
            .as_mut()
            .map_or(Poll::Ready(Ok(())), |file| Pin::new(file).poll_shutdown(cx))
    }
}

impl Spool {
    /// Moves the buffered bytes to a temporary file once they have outgrown
    /// the memory limit; later writes go straight to that file.
    async fn spill(&mut self) -> Result<(), io::Error> {
        if self.file.is_none() && self.memory.len() > SPOOL_MEMORY_LIMIT {
            let (file, path) = create_temp_file().await?;
            self.tmp_file.path = Some(path);
            let mut writer = BufWriter::with_capacity(STREAM_CHUNK_SIZE, file);
            writer.write_all(&self.memory).await?;
            self.memory = Vec::new();
            self.file = Some(writer);
        }
        Ok(())
    }

    /// Returns the spooled value as a reader in the order memcached expects,
    /// the `header_len` bytes of envelope header followed by the payload,
    /// together with its length and the guard of the temporary file.
    async fn into_reader(
        self,
        header_len: usize,
    ) -> Result<(u64, Box<dyn AsyncRead + Unpin + Send>, TempFileGuard), CacheError> {
        match self.file {
            Some(mut writer) => {
                writer.flush().await?;
                let mut file = writer.into_inner();
                let len = file.metadata().await?.len();
                let payload_len = payload_len(len, header_len)?;
                file.seek(SeekFrom::Start(payload_len)).await?;
                let mut header = vec![0u8; header_len];
                file.read_exact(&mut header).await?;
                file.seek(SeekFrom::Start(0)).await?;
                let reader = Cursor::new(header).chain(file.take(payload_len));
                Ok((len, Box::new(reader), self.tmp_file))
            }
            None => {
                let bytes = Bytes::from(self.memory);
                let payload_len = payload_len(bytes.len() as u64, header_len)? as usize;
                let reader = Cursor::new(bytes.slice(payload_len..))
                    .chain(Cursor::new(bytes.slice(..payload_len)));
                Ok((bytes.len() as u64, Box::new(reader), self.tmp_file))
            }
        }
    }
}

/// Length of the payload in a spool of `total` bytes that ends with
/// `header_len` bytes of envelope header.
fn payload_len(total: u64, header_len: usize) -> Result<u64, CacheError> {
    total
        .checked_sub(header_len as u64)
        .ok_or_else(|| CacheError::backend("spooled value is shorter than its header"))
}

/// Removes the temporary spool file on error or future cancellation.
#[derive(Default)]
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    async fn remove(mut self) {
        if let Some(path) = self.path.take() {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn create_temp_file() -> Result<(File, PathBuf), io::Error> {
    let dir = std::env::temp_dir();
    loop {
        let path = dir.join(format!(
            "rbcs-server-memcache-{:016x}.tmp",
            rand::random::<u64>()
        ));
        match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .await
        {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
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

    /// Sends a request carrying `value_len` bytes read from `value` and
    /// returns the complete response, releasing the connection afterwards.
    async fn execute<V: AsyncRead + Unpin + Send>(
        &self,
        opcode: u8,
        key: &[u8],
        extras: &[u8],
        value: &mut V,
        value_len: u64,
    ) -> Result<(u16, Vec<u8>), CacheError> {
        let mut stream = self.acquire().await?;
        let result = tokio::time::timeout(self.timeout, async {
            write_request(&mut stream, opcode, key, extras, value, value_len).await?;
            let (status, body_len) = read_response_header(&mut stream).await?;
            let mut body = vec![0u8; body_len];
            stream.read_exact(&mut body).await?;
            Ok((status, body))
        })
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
    let mut buf = vec![0u8; STREAM_CHUNK_SIZE.min(remaining as usize)];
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

/// Reads the envelope header at the start of a GET response body, behind the
/// 4 bytes of extras that memcached prepends to the value.
async fn read_envelope_header(
    stream: &mut TcpStream,
    body_len: usize,
) -> Result<envelope::Header, CacheError> {
    let fixed = 4 + envelope::HEADER_LEN;
    if body_len < fixed {
        return Err(CacheError::backend("truncated memcache GET response"));
    }
    let mut bytes = vec![0u8; fixed];
    stream.read_exact(&mut bytes).await?;
    let metadata_len = envelope::peek_metadata_len(&bytes[4..])? as usize;
    if body_len - fixed < metadata_len {
        return Err(CacheError::backend("truncated memcache GET response"));
    }
    bytes.resize(fixed + metadata_len, 0);
    stream.read_exact(&mut bytes[fixed..]).await?;
    envelope::decode_header(&bytes[4..])
}

/// Reads from the connection, failing when no data arrives within `timeout`.
async fn read_chunk(
    stream: &mut TcpStream,
    timeout: Duration,
    buf: &mut [u8],
) -> io::Result<usize> {
    match tokio::time::timeout(timeout, stream.read(buf)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "memcache response timed out",
        )),
    }
}

/// Reads and discards `len` bytes so that the connection can be reused.
async fn drain(
    stream: &mut TcpStream,
    timeout: Duration,
    buf: &mut [u8],
    mut len: usize,
) -> io::Result<()> {
    while len > 0 {
        let want = buf.len().min(len);
        let read = read_chunk(stream, timeout, &mut buf[..want]).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "memcache closed the connection mid-response",
            ));
        }
        len -= read;
    }
    Ok(())
}

/// Forwards a decoded chunk, failing once the receiver has been dropped.
async fn forward(sender: &mpsc::Sender<io::Result<Bytes>>, chunk: Bytes) -> io::Result<()> {
    if !chunk.is_empty() {
        sender.send(Ok(chunk)).await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the value is no longer being read",
            )
        })?;
    }
    Ok(())
}

/// Streams the payload of a GET response, decompressing it on the fly, and
/// returns the connection to the pool once the payload has been read to the
/// end. A connection whose payload is abandoned is closed instead, so that a
/// pending response can never be mistaken for the next one.
fn stream_payload(
    stream: TcpStream,
    pool: Arc<ServerPool>,
    len: usize,
    compressed: bool,
) -> ByteStream {
    let (sender, receiver) = mpsc::channel::<io::Result<Bytes>>(1);
    tokio::spawn(async move {
        let mut decoder = if compressed {
            Some(ZlibDecoder::new(Vec::new()))
        } else {
            None
        };
        let mut stream = stream;
        let mut buf = vec![0u8; STREAM_CHUNK_SIZE.min(len)];
        let mut remaining = len;
        let result = async {
            while remaining > 0 {
                let want = buf.len().min(remaining);
                let read = read_chunk(&mut stream, pool.timeout, &mut buf[..want]).await?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "memcache closed the connection mid-response",
                    ));
                }
                remaining -= read;
                let chunk = match &mut decoder {
                    None => Bytes::copy_from_slice(&buf[..read]),
                    Some(decoder) => {
                        decoder.write_all(&buf[..read]).await?;
                        Bytes::from(std::mem::take(decoder.get_mut()))
                    }
                };
                forward(&sender, chunk).await?;
            }
            if let Some(decoder) = &mut decoder {
                decoder.shutdown().await?;
                forward(&sender, Bytes::from(std::mem::take(decoder.get_mut()))).await?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => pool.release(stream),
            // Nobody reads the value anymore, typically a HEAD request: discard
            // the rest of the response so that the connection stays reusable.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                if drain(&mut stream, pool.timeout, &mut buf, remaining)
                    .await
                    .is_ok()
                {
                    pool.release(stream);
                }
            }
            Err(error) => {
                warn!(error = %error, "failed to read a value from memcache");
                let _ = sender.send(Err(error)).await;
            }
        }
    });
    Box::pin(futures_util::stream::unfold(
        receiver,
        |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) },
    ))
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
        let mut stream = pool.acquire().await?;
        let fetched = tokio::time::timeout(pool.timeout, async {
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
                    let header = read_envelope_header(&mut stream, body_len).await?;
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
            body: stream_payload(stream, pool, payload_len, header.compressed),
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
        let (spool, header_len) = self.spool_value(metadata, body).await?;
        let (len, mut value, tmp_file) = spool.into_reader(header_len).await?;
        let mut extras = [0u8; 8];
        extras[4..8].copy_from_slice(&encode_expiry(self.max_age).to_be_bytes());
        let result = self
            .select(storage_key)
            .execute(OP_SET, storage_key, &extras, &mut value, len)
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
    use rbcs_common::config::MemcacheServerConfig;
    use std::collections::HashMap;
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
    async fn spool_keeps_small_values_in_memory_and_spills_large_ones() {
        for (data, spills) in [
            (vec![7u8; 100], false),
            (random_bytes(SPOOL_MEMORY_LIMIT + 1), true),
        ] {
            let mut spool = Spool::default();
            for chunk in data.chunks(STREAM_CHUNK_SIZE) {
                spool.write_all(chunk).await.unwrap();
                spool.spill().await.unwrap();
            }
            assert_eq!(spool.file.is_some(), spills);
            // The header is written once the value is complete, so it ends up
            // behind the payload and is read back in front of it.
            let header = envelope::encode_header(&CacheValueMetadata::default(), false).unwrap();
            spool.write_all(&header).await.unwrap();
            let mut expected = header.clone();
            expected.extend_from_slice(&data);
            let (len, mut reader, tmp_file) = spool.into_reader(header.len()).await.unwrap();
            assert_eq!(len, expected.len() as u64);
            let mut read_back = Vec::new();
            reader.read_to_end(&mut read_back).await.unwrap();
            assert_eq!(read_back, expected);
            let path = tmp_file.path.clone();
            tmp_file.remove().await;
            if let Some(path) = path {
                assert!(!path.exists());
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
            while pool.idle.lock().unwrap().is_empty() {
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
