//! Support for the remote cache backends, which move values between the HTTP
//! layer and a cache server without buffering them.
//!
//! * [`ServerPool`] keeps the idle TCP connections to one server for reuse.
//! * [`Spool`] receives a value while it is encoded, in memory up to
//!   [`SPOOL_MEMORY_LIMIT`] and in a temporary file beyond that.
//! * [`stream_payload`] hands a response payload to the HTTP layer chunk by
//!   chunk, decompressing it on the fly, and returns the connection once the
//!   response has been consumed.

use std::io::{self, Cursor, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Duration;

use async_compression::tokio::write::{ZlibDecoder, ZlibEncoder};
use bytes::Bytes;
use futures_util::StreamExt;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::warn;

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheError, CacheValueMetadata};

use crate::digest::{Digest as _, Md5, hex};

/// Size of the chunks exchanged with cache servers.
pub const STREAM_CHUNK_SIZE: usize = 64 * 1024;
/// Spooled values are kept in memory up to this size while they are received,
/// larger ones are moved to a temporary file.
pub const SPOOL_MEMORY_LIMIT: usize = 0x10_0000;

/// Maps the configured compression level to an `async-compression` level.
pub fn compression_level(level: i32) -> async_compression::Level {
    match level {
        -1 => async_compression::Level::Default,
        0 => async_compression::Level::Precise(0),
        other => async_compression::Level::Precise(other),
    }
}

/// Distributes keys among `count` servers with the XOR checksum used by the
/// original implementation.
pub fn select_index(key: &[u8], count: usize) -> usize {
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

/// The connections to one cache server. Idle connections are reused, and at
/// most `max_connections` of them are kept.
pub struct ServerPool {
    host: String,
    port: u16,
    timeout: Duration,
    max_connections: usize,
    idle: Mutex<Vec<TcpStream>>,
}

impl ServerPool {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        timeout: Duration,
        max_connections: usize,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            timeout,
            max_connections,
            idle: Mutex::new(Vec::new()),
        }
    }

    /// Timeout applied to connections and to each read and write on them.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// `host:port`, for messages.
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Returns an idle connection, or opens a new one within the timeout. The
    /// flag tells whether the connection is new and has not been used yet.
    pub async fn acquire(&self) -> Result<(TcpStream, bool), CacheError> {
        if let Some(stream) = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Ok((stream, false));
        }
        let stream = tokio::time::timeout(
            self.timeout,
            TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| {
            CacheError::backend(format!(
                "connection to cache server {} timed out",
                self.endpoint()
            ))
        })?
        .map_err(|error| {
            CacheError::backend(format!(
                "cannot connect to cache server {}: {error}",
                self.endpoint()
            ))
        })?;
        let _ = stream.set_nodelay(true);
        Ok((stream, true))
    }

    /// Keeps `stream` for reuse. Only a connection whose last response has
    /// been read completely may be returned.
    pub fn release(&self, stream: TcpStream) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < self.max_connections {
            idle.push(stream);
        }
    }

    /// Number of connections currently kept for reuse.
    pub fn idle_connections(&self) -> usize {
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Encodes `body` into a [`Spool`] while it is being received and returns the
/// spool with the length of its envelope header. The header is written last,
/// behind the payload, because it carries the ETag, which is only known once
/// the whole value has been read; [`Spool::into_reader`] puts it back in front.
pub async fn spool_value(
    mut metadata: CacheValueMetadata,
    mut body: ByteStream,
    compression: Option<i32>,
) -> Result<(Spool, usize), CacheError> {
    let mut etag = Md5::new();
    let mut spool = Spool::default();
    match compression {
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
    let header = envelope::encode_header(&metadata, compression.is_some())?;
    spool.write_all(&header).await?;
    Ok((spool, header.len()))
}

/// Receives a value while it is encoded: bytes are kept in memory until they
/// exceed [`SPOOL_MEMORY_LIMIT`], after which they are written to a temporary
/// file that is removed once the value has been sent.
#[derive(Default)]
pub struct Spool {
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
    pub async fn spill(&mut self) -> Result<(), io::Error> {
        if self.file.is_none() && self.memory.len() > SPOOL_MEMORY_LIMIT {
            let (file, tmp_file) = create_temp_file("rbcs-cache-value").await?;
            self.tmp_file = tmp_file;
            let mut writer = BufWriter::with_capacity(STREAM_CHUNK_SIZE, file);
            writer.write_all(&self.memory).await?;
            self.memory = Vec::new();
            self.file = Some(writer);
        }
        Ok(())
    }

    /// Returns the spooled value as a reader in the order a server expects
    /// it, the `header_len` bytes of envelope header followed by the payload,
    /// together with its length and the guard of the temporary file.
    pub async fn into_reader(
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

/// Reads the envelope header at the start of a value, behind the `skip` bytes
/// its protocol prepends to it.
pub async fn read_envelope_header<R: AsyncRead + Unpin>(
    reader: &mut R,
    skip: usize,
) -> Result<envelope::Header, CacheError> {
    let mut bytes = vec![0u8; skip + envelope::HEADER_LEN];
    reader.read_exact(&mut bytes).await?;
    let metadata_len = envelope::peek_metadata_len(&bytes[skip..])? as usize;
    bytes.resize(bytes.len() + metadata_len, 0);
    reader
        .read_exact(&mut bytes[skip + envelope::HEADER_LEN..])
        .await?;
    envelope::decode_header(&bytes[skip..])
}

/// Removes a temporary file on error or future cancellation.
#[derive(Default)]
pub struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    /// Path of the guarded file, if any was created.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Removes the file now; nothing happens if there is none.
    pub async fn remove(mut self) {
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

/// Creates an empty, uniquely named file in the temporary directory, named
/// after `prefix`, and returns it with the guard that removes it.
pub async fn create_temp_file(prefix: &str) -> Result<(File, TempFileGuard), io::Error> {
    let dir = std::env::temp_dir();
    loop {
        let path = dir.join(format!("{prefix}-{:016x}.tmp", rand::random::<u64>()));
        match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .await
        {
            Ok(file) => return Ok((file, TempFileGuard { path: Some(path) })),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Streams a response payload of `len` bytes read from `reader`, decompressing
/// it on the fly, and hands `reader` back through `on_done` once the payload
/// and the `trailer` bytes following it have been consumed, so that the
/// connection can be reused. A payload that is no longer read, typically
/// because of a HEAD request, is discarded first for the same reason. A
/// payload that cannot be read to its end is an error and `on_done` is not
/// called: such a connection must not be reused.
pub fn stream_payload<R, F>(
    reader: R,
    len: usize,
    trailer: usize,
    compressed: bool,
    timeout: Duration,
    on_done: F,
) -> ByteStream
where
    R: AsyncRead + Unpin + Send + 'static,
    F: FnOnce(R) + Send + 'static,
{
    let (sender, receiver) = mpsc::channel::<io::Result<Bytes>>(1);
    tokio::spawn(async move {
        let mut decoder = if compressed {
            Some(ZlibDecoder::new(Vec::new()))
        } else {
            None
        };
        let mut reader = reader;
        let mut buf = vec![0u8; STREAM_CHUNK_SIZE.min(len + trailer)];
        let mut remaining = len;
        let result = async {
            while remaining > 0 {
                let want = buf.len().min(remaining);
                let read = read_chunk(&mut reader, timeout, &mut buf[..want]).await?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the cache server closed the connection mid-response",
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
            drain(&mut reader, timeout, &mut buf, trailer).await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => on_done(reader),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                if drain(&mut reader, timeout, &mut buf, remaining + trailer)
                    .await
                    .is_ok()
                {
                    on_done(reader);
                }
            }
            Err(error) => {
                warn!(error = %error, "failed to read a value from the cache server");
                let _ = sender.send(Err(error)).await;
            }
        }
    });
    Box::pin(futures_util::stream::unfold(
        receiver,
        |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) },
    ))
}

/// Reads from `reader`, failing when no data arrives within `timeout`.
async fn read_chunk<R: AsyncRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
    buf: &mut [u8],
) -> io::Result<usize> {
    match tokio::time::timeout(timeout, reader.read(buf)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the cache server did not answer in time",
        )),
    }
}

/// Reads and discards `len` bytes so that the connection can be reused.
async fn drain<R: AsyncRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
    buf: &mut [u8],
    mut len: usize,
) -> io::Result<()> {
    while len > 0 {
        let want = buf.len().min(len);
        let read = read_chunk(reader, timeout, &mut buf[..want]).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the cache server closed the connection mid-response",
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn random_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|_| rand::random::<u8>()).collect()
    }

    async fn zlib(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new());
        encoder.write_all(data).await.unwrap();
        encoder.shutdown().await.unwrap();
        encoder.into_inner()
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
            assert_eq!(tmp_file.path().is_some(), spills);
            let mut read_back = Vec::new();
            reader.read_to_end(&mut read_back).await.unwrap();
            assert_eq!(read_back, expected);
            let path = tmp_file.path().map(Path::to_path_buf);
            tmp_file.remove().await;
            if let Some(path) = path {
                assert!(!path.exists());
            }
        }
    }

    /// Streams `source` as a payload of `len` bytes followed by `trailer`
    /// bytes, recording where the reader was when it was handed back.
    fn stream(
        source: Vec<u8>,
        len: usize,
        trailer: usize,
        compressed: bool,
    ) -> (ByteStream, Arc<AtomicUsize>) {
        let handed_back = Arc::new(AtomicUsize::new(0));
        let record = Arc::clone(&handed_back);
        let timeout = Duration::from_secs(5);
        let body = stream_payload(
            Cursor::new(source),
            len,
            trailer,
            compressed,
            timeout,
            move |reader: Cursor<Vec<u8>>| {
                record.store(reader.position() as usize, Ordering::SeqCst)
            },
        );
        (body, handed_back)
    }

    async fn collect(mut body: ByteStream) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }

    async fn wait_until_handed_back(handed_back: &AtomicUsize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while handed_back.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stream_consumes_payload_and_trailer_before_handing_the_reader_back() {
        let data = random_bytes(200_000);
        for compressed in [false, true] {
            let mut source = if compressed {
                zlib(&data).await
            } else {
                data.clone()
            };
            let len = source.len();
            source.extend_from_slice(b"\r\n");
            let (body, handed_back) = stream(source, len, 2, compressed);
            assert_eq!(collect(body).await.unwrap(), data);
            wait_until_handed_back(&handed_back).await;
            assert_eq!(handed_back.load(Ordering::SeqCst), len + 2);
        }
    }

    #[tokio::test]
    async fn abandoned_stream_is_drained_before_the_reader_is_handed_back() {
        let mut source = random_bytes(300_000);
        let len = source.len();
        source.extend_from_slice(b"\r\n");
        let (mut body, handed_back) = stream(source, len, 2, false);
        body.next().await.unwrap().unwrap();
        drop(body);
        wait_until_handed_back(&handed_back).await;
        assert_eq!(handed_back.load(Ordering::SeqCst), len + 2);
    }

    #[tokio::test]
    async fn truncated_payload_is_an_error_and_the_reader_is_not_handed_back() {
        let (body, handed_back) = stream(vec![1, 2, 3], 100, 2, false);
        let error = collect(body).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(handed_back.load(Ordering::SeqCst), 0);
    }
}
