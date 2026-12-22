//! S3 cache backend.
//!
//! Stores cache entries as objects in an S3 bucket (AWS S3 or compatible
//! services like Garage and MinIO) using the shared [`rbcs_api::envelope`]
//! format with an optional zlib-compressed payload.
//!
//! Uploads are spooled to a temporary file while compressing and hashing so
//! `Content-Length` and the SigV4 `x-amz-content-sha256` header are known
//! without buffering the entire payload in memory. Expiry is tracked via
//! `x-amz-meta-expires` metadata on read, with best-effort background deletion
//! of expired objects.

use std::io::{Cursor, SeekFrom};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use async_compression::tokio::bufread::ZlibDecoder;
use async_compression::tokio::write::ZlibEncoder;
use bytes::Bytes;
use futures_core::Stream;
use futures_util::{StreamExt, TryStreamExt};
use reqwest::{Response, StatusCode};
use sha2::{Digest as _, Sha256};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter, Chain,
    Take,
};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::io::{ReaderStream, StreamReader};
use tracing::{Instrument as _, debug, warn};

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
use rbcs_common::config::S3CacheConfig;
use rbcs_common::digest::{self, Md5};

mod client;
pub mod sigv4;

use client::{EXPIRES_METADATA, S3Client, STREAM_CHUNK_SIZE, error_chain};

const ERROR_BODY_LIMIT: usize = 1024;
const DRAIN_LIMIT: usize = 64 * 1024;

/// Maps the configured compression level to an `async-compression` level.
fn compression_level(level: i32) -> async_compression::Level {
    match level {
        -1 => async_compression::Level::Default,
        0 => async_compression::Level::Precise(0),
        other => async_compression::Level::Precise(other),
    }
}

pub struct S3Backend {
    client: Arc<S3Client>,
    key_prefix: Option<String>,
    digest: Option<String>,
    compression: Option<i32>,
    max_age: Duration,
}

impl S3Backend {
    pub fn new(config: &S3CacheConfig) -> Result<Self, ConfigError> {
        if let Some(algorithm) = &config.digest
            && digest::canonical_algorithm(algorithm).is_none()
        {
            return Err(ConfigError::Validation(format!(
                "unsupported digest algorithm '{algorithm}' for cache backend 's3'"
            )));
        }
        if !(-1..=9).contains(&config.compression_level) {
            return Err(ConfigError::Validation(format!(
                "compression-level must be between -1 and 9, got {}",
                config.compression_level
            )));
        }
        let client = Arc::new(S3Client::new(config)?);
        let key_prefix = config
            .key_prefix
            .as_deref()
            .map(|prefix| prefix.trim_end_matches('/'))
            .filter(|prefix| !prefix.is_empty())
            .map(str::to_owned);
        Ok(Self {
            client,
            key_prefix,
            digest: config.digest.clone(),
            compression: config
                .enable_compression
                .then_some(config.compression_level),
            max_age: config.max_age,
        })
    }

    fn object_key(&self, key: &str) -> String {
        let cache_key = match &self.digest {
            Some(algorithm) => digest::digest_hex(algorithm, key.as_bytes())
                .expect("digest algorithm is validated at construction time"),
            None => key.to_string(),
        };
        match &self.key_prefix {
            Some(prefix) => format!("{prefix}/{cache_key}"),
            None => cache_key,
        }
    }

    /// Best-effort removal of an expired entry; unread expired entries are left
    /// to a bucket lifecycle rule.
    fn spawn_delete(&self, key: String, object_key: String) {
        let client = Arc::clone(&self.client);
        tokio::spawn(async move {
            match client.delete(&object_key).await {
                Ok((response, _permit)) => {
                    let status = response.status();
                    if status.is_success() {
                        let _ = drain_response(response).await;
                    } else {
                        let description = describe_error(response).await;
                        debug!(
                            key = %key,
                            status = status.as_u16(),
                            "failed to delete expired entry from S3: {description}"
                        );
                    }
                }
                Err(error) => {
                    debug!(key = %key, "failed to delete expired entry from S3: {error}");
                }
            }
        });
    }
}

#[async_trait::async_trait]
impl CacheBackend for S3Backend {
    async fn get(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        self.get_inner(key)
            .instrument(tracing::debug_span!(
                "s3.get",
                "rpc.system" = "aws-api",
                "rpc.service" = "S3",
                "rpc.method" = "GetObject"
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
                "s3.put",
                "rpc.system" = "aws-api",
                "rpc.service" = "S3",
                "rpc.method" = "PutObject"
            ))
            .await
    }
}

impl S3Backend {
    async fn get_inner(&self, key: &str) -> Result<Option<CachedValue>, CacheError> {
        let object_key = self.object_key(key);
        debug!(key = %key, object_key = %object_key, "fetching key from S3");
        let (response, permit) = self.client.get(&object_key).await?;
        let status = response.status();
        match status {
            StatusCode::NOT_FOUND => {
                debug!(key = %key, "cache miss on S3");
                let _ = drain_response(response).await;
                Ok(None)
            }
            StatusCode::OK => {
                if let Some(expires) = response
                    .headers()
                    .get(EXPIRES_METADATA)
                    .and_then(|value| value.to_str().ok())
                    && let Ok(expires_at) = humantime::parse_rfc3339(expires)
                    && SystemTime::now() > expires_at
                {
                    debug!(key = %key, "discarding expired entry from S3");
                    // Drop the response and permit before deleting so the body is not downloaded.
                    drop(response);
                    drop(permit);
                    self.spawn_delete(key.to_owned(), object_key);
                    return Ok(None);
                }

                let mut stream = response.bytes_stream();
                let mut header_buf = Vec::new();
                let (header, leftover) = loop {
                    match stream.next().await {
                        Some(Ok(chunk)) => {
                            header_buf.extend_from_slice(&chunk);
                            if header_buf.len() < envelope::HEADER_LEN {
                                continue;
                            }
                            let metadata_len = match envelope::peek_metadata_len(&header_buf) {
                                Ok(len) => len as usize,
                                Err(error) => {
                                    warn!(
                                        key = %key,
                                        "discarding entry from S3: {error}"
                                    );
                                    return Ok(None);
                                }
                            };
                            let total_header_len = envelope::HEADER_LEN + metadata_len;
                            if header_buf.len() < total_header_len {
                                continue;
                            }
                            let header =
                                match envelope::decode_header(&header_buf[..total_header_len]) {
                                    Ok(header) => header,
                                    Err(error) => {
                                        warn!(
                                            key = %key,
                                            "discarding entry from S3: {error}"
                                        );
                                        return Ok(None);
                                    }
                                };
                            let leftover = Bytes::from(header_buf.split_off(total_header_len));
                            break (header, leftover);
                        }
                        Some(Err(error)) => {
                            return Err(CacheError::backend(format!(
                                "S3 GET of object '{object_key}' returned status {status} but the body could not be read: {}",
                                error_chain(&error)
                            )));
                        }
                        None => {
                            warn!(
                                key = %key,
                                "discarding entry from S3: the object carries no complete header"
                            );
                            return Ok(None);
                        }
                    }
                };

                let rest = stream.map_err(std::io::Error::other);
                let payload: ByteStream = if leftover.is_empty() {
                    Box::pin(rest)
                } else {
                    Box::pin(futures_util::stream::once(async move { Ok(leftover) }).chain(rest))
                };
                // Hold the semaphore permit until the streamed body finishes or is dropped.
                let guarded: ByteStream = Box::pin(GuardedStream {
                    inner: payload,
                    _permit: permit,
                });
                let body: ByteStream = if header.compressed {
                    let reader =
                        BufReader::with_capacity(STREAM_CHUNK_SIZE, StreamReader::new(guarded));
                    let decoder = ZlibDecoder::new(reader);
                    Box::pin(
                        ReaderStream::with_capacity(decoder, STREAM_CHUNK_SIZE).map_ok(Bytes::from),
                    )
                } else {
                    guarded
                };
                Ok(Some(CachedValue {
                    metadata: header.metadata,
                    body,
                }))
            }
            _ => Err(CacheError::backend(format!(
                "S3 GET of object '{object_key}' failed with {}",
                describe_error(response).await
            ))),
        }
    }

    async fn put_inner(
        &self,
        key: &str,
        metadata: CacheValueMetadata,
        body: ByteStream,
    ) -> Result<(), CacheError> {
        let object_key = self.object_key(key);
        let (file, guard) = create_temp_file().await?;
        let (reader, payload_hash, content_length) =
            write_envelope_to_file(file, metadata, body, self.compression).await?;

        let expires = humantime::format_rfc3339(SystemTime::now() + self.max_age).to_string();
        let (response, _permit) = self
            .client
            .put(&object_key, reader, content_length, &payload_hash, &expires)
            .await?;
        let status = response.status();
        if status.is_success() {
            let drained = drain_response(response).await;
            guard.remove().await;
            drained.map_err(|error| {
                CacheError::backend(format!(
                    "S3 PUT of object '{object_key}' returned status {status} but the response could not be read: {}",
                    error_chain(&error)
                ))
            })?;
            debug!(key = %key, object_key = %object_key, "stored key in S3");
            Ok(())
        } else {
            let description = describe_error(response).await;
            guard.remove().await;
            Err(CacheError::backend(format!(
                "S3 PUT of object '{object_key}' failed with {description}"
            )))
        }
    }
}

/// Spools the envelope for `metadata` and `body` to `file` and returns a
/// reader of the value in upload order along with the SHA-256 hex and the
/// length of what it yields, which the signed upload needs up front. The
/// header is written behind the payload because it carries the ETag, which is
/// only known once the whole value has been read.
async fn write_envelope_to_file(
    file: File,
    mut metadata: CacheValueMetadata,
    mut body: ByteStream,
    compression: Option<i32>,
) -> Result<(impl AsyncRead + Unpin + Send, String, u64), CacheError> {
    let mut etag = Md5::new();
    let mut file = BufWriter::with_capacity(STREAM_CHUNK_SIZE, file);
    let mut file = match compression {
        Some(level) => {
            let mut encoder = ZlibEncoder::with_quality(file, compression_level(level));
            while let Some(chunk) = body.next().await {
                let chunk = chunk?;
                etag.update(&chunk);
                encoder.write_all(&chunk).await?;
            }
            encoder.shutdown().await.map_err(|error| {
                CacheError::backend(format!("failed to compress value: {error}"))
            })?;
            encoder.into_inner()
        }
        None => {
            while let Some(chunk) = body.next().await {
                let chunk = chunk?;
                etag.update(&chunk);
                file.write_all(&chunk).await?;
            }
            file
        }
    };
    file.flush().await?;
    metadata.etag = Some(digest::hex(&etag.finalize()));
    let header = envelope::encode_header(&metadata, compression.is_some())?;
    let mut file = file.into_inner();
    file.write_all(&header).await?;
    // tokio completes writes in the background, so the file's length is only
    // final once flushed.
    file.flush().await?;
    let payload_len = file
        .metadata()
        .await?
        .len()
        .checked_sub(header.len() as u64)
        .ok_or_else(|| CacheError::backend("spooled value is shorter than its header"))?;
    // The upload is signed over its final bytes, so the value is hashed in one
    // pass in the order it is sent, now that the header is complete.
    file.seek(SeekFrom::Start(0)).await?;
    let mut hashing = HashingWriter::new(tokio::io::sink());
    let content_length = tokio::io::copy(
        &mut upload_body(&header, &mut file, payload_len),
        &mut hashing,
    )
    .await?;
    let (_, payload_hash, _) = hashing.finish();
    file.seek(SeekFrom::Start(0)).await?;
    Ok((
        upload_body(header, file, payload_len),
        payload_hash,
        content_length,
    ))
}

/// The spooled value in the order it is uploaded: the header, written behind
/// the payload, comes first.
fn upload_body<H, R>(header: H, payload: R, payload_len: u64) -> Chain<Cursor<H>, Take<R>>
where
    H: AsRef<[u8]> + Unpin,
    R: AsyncRead,
{
    Cursor::new(header).chain(payload.take(payload_len))
}

async fn create_temp_file() -> Result<(File, TempFileGuard), std::io::Error> {
    let dir = std::env::temp_dir();
    loop {
        let path = dir.join(format!("rbcs-server-s3-{:016x}.tmp", rand::random::<u64>()));
        match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .await
        {
            Ok(file) => return Ok((file, TempFileGuard { path: Some(path) })),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Removes the temporary upload file on error or future cancellation.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    async fn remove(mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path).await;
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

/// Wraps an `AsyncWrite` to compute SHA-256 and byte count of everything
/// written through it, as done when hashing the spooled upload file.
struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    fn finish(self) -> (W, String, u64) {
        let hash = rbcs_common::digest::hex(&self.hasher.finalize());
        (self.inner, hash, self.written)
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for HashingWriter<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                this.hasher.update(&buf[..n]);
                this.written += n as u64;
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Keeps the S3 semaphore permit alive for the lifetime of a streamed body.
struct GuardedStream {
    inner: ByteStream,
    _permit: OwnedSemaphorePermit,
}

impl Stream for GuardedStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

/// Collects the start of an error response to include in the returned error.
async fn read_error_body(response: Response) -> String {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        let remaining = ERROR_BODY_LIMIT.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if body.len() >= ERROR_BODY_LIMIT {
            break;
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// Reads the start of a failed response and describes it: the HTTP status,
/// the S3 `<Code>`/`<Message>` when the body is an S3 error document, and
/// the raw body either way.
async fn describe_error(response: Response) -> String {
    let status = response.status();
    let body = read_error_body(response).await;
    match (xml_text(&body, "Code"), xml_text(&body, "Message")) {
        (Some(code), Some(message)) => {
            format!("status {status} ({code}): {message}; response body: {body}")
        }
        (Some(code), None) => format!("status {status} ({code}); response body: {body}"),
        _ => format!("status {status}; response body: {body}"),
    }
}

/// Extracts the text of a simple `<tag>text</tag>` element, if present.
fn xml_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let rest = xml.get(xml.find(&open)? + open.len()..)?;
    let end = rest.find(&format!("</{tag}>"))?;
    Some(rest[..end].to_owned())
}

/// Drains small responses so the underlying keep-alive connection returns to
/// the pool, propagating any framing/connection errors.
async fn drain_response(response: Response) -> Result<(), reqwest::Error> {
    let mut drained = 0usize;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        drained += chunk?.len();
        if drained >= DRAIN_LIMIT {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[tokio::test]
    async fn spooled_file_keeps_the_header_behind_the_payload() {
        for compression in [None, Some(-1)] {
            let (file, guard) = create_temp_file().await.unwrap();
            let (mut reader, payload_hash, content_length) = write_envelope_to_file(
                file,
                CacheValueMetadata::default(),
                Box::pin(futures_util::stream::once(async move {
                    Ok(Bytes::from_static(b"payload payload payload"))
                })),
                compression,
            )
            .await
            .unwrap();
            let mut uploaded = Vec::new();
            reader.read_to_end(&mut uploaded).await.unwrap();
            // Reading through tokio's file flushes its buffer; this is the
            // complete file, which the upload must have described exactly.
            let on_disk = std::fs::read(guard.path.as_ref().unwrap()).unwrap();
            assert_eq!(content_length, on_disk.len() as u64);
            assert_eq!(content_length, uploaded.len() as u64);
            assert_eq!(
                payload_hash,
                digest::digest_hex("SHA-256", &uploaded).unwrap()
            );
            let data = b"payload payload payload";
            let header = envelope::decode_header(&uploaded).unwrap();
            let payload = &uploaded[header.len..];
            let decoded = match compression {
                Some(_) => {
                    let mut decoded = Vec::new();
                    flate2::read::ZlibDecoder::new(payload)
                        .read_to_end(&mut decoded)
                        .unwrap();
                    decoded
                }
                None => payload.to_vec(),
            };
            assert_eq!(decoded, data);
            // On disk the header, whose ETag is only known once the value is
            // complete, sits behind the payload.
            assert_eq!(
                on_disk,
                [&uploaded[header.len..], &uploaded[..header.len]].concat()
            );
            guard.remove().await;
        }
    }
}
