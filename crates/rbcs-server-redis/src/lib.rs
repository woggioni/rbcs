//! Redis cache backend.
//!
//! Values are stored under the configured key mapping (optional prefix and
//! digest) using the shared [`rbcs_api::envelope`] format, with an optional
//! zlib-compressed payload. Expiry is delegated to Redis through
//! `SET key value EX seconds`.
//!
//! When several servers are configured, keys are distributed among them with
//! the same XOR checksum used by the original RBCS implementation.
//!
//! The backend speaks RESP2 itself on pooled connections, because the `redis`
//! crate can neither send a value in pieces nor read a reply incrementally.
//! Stored values are encoded as they arrive, kept in memory up to 1 MiB and
//! spooled to a temporary file beyond that, then sent in chunks. Retrieved
//! values are streamed and decompressed on the fly.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tracing::Instrument as _;

use rbcs_api::envelope;
use rbcs_api::{ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue};
use rbcs_common::ConfigError;
use rbcs_common::backend::{self, ServerPool, select_index};
use rbcs_common::config::{RedisCacheConfig, RedisServerConfig};
use rbcs_common::keys::KeyMapper;

/// Longest reply line accepted, far above what a status or a length needs.
const MAX_REPLY_LINE: usize = 512;

pub struct RedisBackend {
    servers: Vec<Arc<Server>>,
    max_age: Duration,
    compression: Option<i32>,
    keys: KeyMapper,
}

/// One configured Redis server: its connection pool and, when a password is
/// configured, the `AUTH` command every new connection is greeted with.
struct Server {
    pool: ServerPool,
    auth: Option<Vec<u8>>,
}

impl Server {
    fn new(config: &RedisServerConfig) -> Self {
        Self {
            pool: ServerPool::new(
                config.host.clone(),
                config.port,
                config.connection_timeout,
                config.max_connections,
            ),
            auth: config
                .password
                .as_deref()
                .map(|password| encode_command(&[b"AUTH", password.as_bytes()])),
        }
    }

    /// Opens a connection and authenticates on it, proving that the server is
    /// reachable and accepts the credentials. The connection is kept for use.
    async fn check(&self) -> Result<(), CacheError> {
        let (mut stream, _) = self.pool.acquire().await?;
        self.authenticate(&mut stream).await?;
        self.pool.release(stream);
        Ok(())
    }

    /// Authenticates a new connection; existing ones were authenticated when
    /// they were opened.
    async fn authenticate(&self, stream: &mut TcpStream) -> Result<(), CacheError> {
        let Some(auth) = &self.auth else {
            return Ok(());
        };
        write(stream, auth, self.pool.timeout()).await?;
        expect_ok(stream, self.pool.timeout()).await
    }
}

impl RedisBackend {
    /// Connects to the configured Redis servers and authenticates on them.
    pub async fn new(config: &RedisCacheConfig) -> Result<Self, ConfigError> {
        let mut servers = Vec::with_capacity(config.servers.len());
        for server in &config.servers {
            let connected = Server::new(server);
            connected.check().await.map_err(|error| {
                ConfigError::Validation(format!(
                    "cannot connect to redis server '{}:{}': {error}",
                    server.host, server.port
                ))
            })?;
            servers.push(Arc::new(connected));
        }
        Ok(Self {
            servers,
            max_age: config.max_age,
            compression: config
                .enable_compression
                .then_some(config.compression_level),
            keys: KeyMapper::new(config.key_prefix.clone(), config.digest.as_ref()),
        })
    }

    fn select(&self, key: &[u8]) -> &Arc<Server> {
        &self.servers[select_index(key, self.servers.len())]
    }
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
        let server = Arc::clone(self.select(storage_key.as_bytes()));
        let (mut stream, fresh) = server.pool.acquire().await?;
        if fresh {
            server.authenticate(&mut stream).await?;
        }
        let timeout = server.pool.timeout();
        let mut reader = BufReader::with_capacity(backend::STREAM_CHUNK_SIZE, stream);
        write(
            reader.get_mut(),
            &encode_command(&[b"GET", storage_key.as_bytes()]),
            timeout,
        )
        .await?;
        let Some(len) = bulk_length(&mut reader, timeout).await? else {
            server.pool.release(reader.into_inner());
            return Ok(None);
        };
        if len < envelope::HEADER_LEN {
            return Err(CacheError::backend("truncated redis reply"));
        }
        let header = backend::read_envelope_header(&mut reader, 0).await?;
        if header.len > len {
            return Err(CacheError::backend("truncated redis reply"));
        }
        Ok(Some(CachedValue {
            metadata: header.metadata,
            body: backend::stream_payload(
                reader,
                len - header.len,
                2,
                header.compressed,
                timeout,
                // The trailing CRLF of the bulk string is consumed with the
                // payload; anything still buffered would be read as the next
                // reply, so only a fully drained connection goes back.
                move |reader| {
                    if reader.buffer().is_empty() {
                        server.pool.release(reader.into_inner());
                    }
                },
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
        let (spool, header_len) = backend::spool_value(metadata, body, self.compression).await?;
        let (len, mut value, tmp_file) = spool.into_reader(header_len).await?;
        let server = Arc::clone(self.select(storage_key.as_bytes()));
        let result = store(
            &server,
            &mut value,
            len,
            storage_key.as_bytes(),
            self.max_age,
        )
        .await;
        tmp_file.remove().await;
        result
    }
}

/// Sends `SET key value EX max_age`, streaming `len` bytes of value, and
/// waits for the confirmation. The command is written in pieces because RESP
/// needs the length of the value before its bytes.
async fn store<V: AsyncRead + Unpin>(
    server: &Server,
    value: &mut V,
    len: u64,
    key: &[u8],
    max_age: Duration,
) -> Result<(), CacheError> {
    let (mut stream, fresh) = server.pool.acquire().await?;
    if fresh {
        server.authenticate(&mut stream).await?;
    }
    let timeout = server.pool.timeout();
    let seconds = max_age.as_secs();
    let mut command = format!("*{}\r\n", if seconds > 0 { 5 } else { 3 }).into_bytes();
    push_bulk(&mut command, b"SET");
    push_bulk(&mut command, key);
    command.extend_from_slice(format!("${len}\r\n").as_bytes());
    write(&mut stream, &command, timeout).await?;
    let mut remaining = len;
    let mut buf = vec![0u8; backend::STREAM_CHUNK_SIZE.min(remaining as usize)];
    while remaining > 0 {
        let read = value.read(&mut buf).await?;
        if read == 0 {
            return Err(CacheError::backend(
                "spooled value is shorter than its length",
            ));
        }
        write(&mut stream, &buf[..read], timeout).await?;
        remaining -= read as u64;
    }
    command.clear();
    command.extend_from_slice(b"\r\n");
    if seconds > 0 {
        push_bulk(&mut command, b"EX");
        push_bulk(&mut command, seconds.to_string().as_bytes());
    }
    write(&mut stream, &command, timeout).await?;
    expect_ok(&mut stream, timeout).await?;
    server.pool.release(stream);
    Ok(())
}

/// Appends `arg` to `command` as a RESP bulk string.
fn push_bulk(command: &mut Vec<u8>, arg: &[u8]) {
    command.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
    command.extend_from_slice(arg);
    command.extend_from_slice(b"\r\n");
}

/// Encodes `args` as the RESP array of bulk strings that sends them.
fn encode_command(args: &[&[u8]]) -> Vec<u8> {
    let mut command = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        push_bulk(&mut command, arg);
    }
    command
}

/// Writes `bytes` to the connection, failing when it does not take them
/// within `timeout`.
async fn write(stream: &mut TcpStream, bytes: &[u8], timeout: Duration) -> Result<(), CacheError> {
    tokio::time::timeout(timeout, stream.write_all(bytes))
        .await
        .map_err(|_| CacheError::backend("redis server did not answer in time"))?
        .map_err(redis_error)
}

/// Reads one line of a reply, without its CRLF.
async fn read_line<R: AsyncRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
) -> Result<Vec<u8>, CacheError> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        tokio::time::timeout(timeout, reader.read_exact(&mut byte))
            .await
            .map_err(|_| CacheError::backend("redis server did not answer in time"))?
            .map_err(redis_error)?;
        match byte[0] {
            b'\n' => {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            byte => line.push(byte),
        }
        if line.len() > MAX_REPLY_LINE {
            return Err(CacheError::backend("redis reply line is too long"));
        }
    }
}

/// Reads the `+OK` that confirms a write.
async fn expect_ok<R: AsyncRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
) -> Result<(), CacheError> {
    let line = read_line(reader, timeout).await?;
    match line.first() {
        Some(b'+') => Ok(()),
        _ => Err(reply_error(&line)),
    }
}

/// Reads the first line of a `GET` reply: the length of the bulk string that
/// follows, or `None` for a missing key.
async fn bulk_length<R: AsyncRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
) -> Result<Option<usize>, CacheError> {
    let line = read_line(reader, timeout).await?;
    if line == b"$-1" {
        return Ok(None);
    }
    match (line.first(), line.get(1..)) {
        (Some(b'$'), Some(digits)) => std::str::from_utf8(digits)
            .ok()
            .and_then(|digits| digits.parse::<usize>().ok())
            .map(Some)
            .ok_or_else(|| reply_error(&line)),
        _ => Err(reply_error(&line)),
    }
}

/// Turns a reply line of an unexpected kind into an error.
fn reply_error(line: &[u8]) -> CacheError {
    match line.first() {
        Some(b'-') => CacheError::backend(format!(
            "redis error: {}",
            String::from_utf8_lossy(&line[1..])
        )),
        _ => CacheError::backend(format!(
            "unexpected redis reply: {}",
            String::from_utf8_lossy(line)
        )),
    }
}

fn redis_error(error: io::Error) -> CacheError {
    CacheError::backend(format!("redis error: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::StreamExt;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncBufReadExt;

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

    fn body(data: &'static [u8]) -> ByteStream {
        Box::pin(futures_util::stream::once(async move {
            Ok(Bytes::from_static(data))
        }))
    }

    /// Body stream delivering `data` in chunks of `STREAM_CHUNK_SIZE` bytes.
    fn chunked_body(data: Vec<u8>) -> ByteStream {
        let chunks: Vec<_> = data
            .chunks(backend::STREAM_CHUNK_SIZE)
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

    fn config(address: std::net::SocketAddr, password: Option<&str>) -> RedisCacheConfig {
        RedisCacheConfig {
            servers: vec![RedisServerConfig {
                host: address.ip().to_string(),
                port: address.port(),
                max_connections: 2,
                connection_timeout: Duration::from_secs(5),
                password: password.map(str::to_owned),
            }],
            max_age: Duration::from_secs(60),
            digest: None,
            enable_compression: true,
            compression_level: -1,
            key_prefix: None,
        }
    }

    /// What the mock Redis server has seen and holds.
    #[derive(Default)]
    struct MockState {
        password: Option<&'static str>,
        values: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
        accepted: AtomicUsize,
        auths: AtomicUsize,
        /// Seconds of the `EX` argument of the last `SET`, if any.
        expiry: Mutex<Option<u64>>,
    }

    /// Minimal in-process Redis server speaking RESP2, covering `AUTH`, `GET`
    /// and `SET` with `EX`. The key `wrongtype` always answers with an error
    /// and the key `truncated` with a reply that ends mid-value. Returns the
    /// server's address and its state.
    async fn spawn_mock_redis(
        password: Option<&'static str>,
    ) -> (std::net::SocketAddr, Arc<MockState>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(MockState {
            password,
            ..Default::default()
        });
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                shared.accepted.fetch_add(1, Ordering::SeqCst);
                let state = Arc::clone(&shared);
                tokio::spawn(async move { serve(stream, state).await });
            }
        });
        (address, state)
    }

    async fn serve(stream: TcpStream, state: Arc<MockState>) {
        let mut stream = BufReader::new(stream);
        while let Some(args) = read_command(&mut stream).await {
            let reply = match args.first().map(Vec::as_slice) {
                Some(b"GET") if args[1] == b"truncated" => {
                    // A complete envelope header, then the value stops.
                    let header =
                        envelope::encode_header(&CacheValueMetadata::default(), false).unwrap();
                    let _ = stream
                        .get_mut()
                        .write_all(format!("${}\r\n", header.len() + 50).as_bytes())
                        .await;
                    let _ = stream.get_mut().write_all(&header).await;
                    break;
                }
                _ => handle(&state, &args),
            };
            if stream.get_mut().write_all(&reply).await.is_err() {
                break;
            }
        }
    }

    /// Reads one RESP command as its arguments, or `None` when the client
    /// closes the connection.
    async fn read_command(stream: &mut BufReader<TcpStream>) -> Option<Vec<Vec<u8>>> {
        let mut line = Vec::new();
        if stream.read_until(b'\n', &mut line).await.ok()? == 0 {
            return None;
        }
        let count: usize = std::str::from_utf8(&line[1..]).ok()?.trim().parse().ok()?;
        let mut args = Vec::with_capacity(count);
        for _ in 0..count {
            let mut line = Vec::new();
            if stream.read_until(b'\n', &mut line).await.ok()? == 0 {
                return None;
            }
            let len: usize = std::str::from_utf8(&line[1..]).ok()?.trim().parse().ok()?;
            let mut arg = vec![0u8; len + 2];
            stream.read_exact(&mut arg).await.ok()?;
            arg.truncate(len);
            args.push(arg);
        }
        Some(args)
    }

    fn handle(state: &MockState, args: &[Vec<u8>]) -> Vec<u8> {
        let arg = |index: usize| args.get(index).map(Vec::as_slice);
        match arg(0) {
            Some(b"AUTH") => {
                state.auths.fetch_add(1, Ordering::SeqCst);
                if state.password.is_some() && arg(1) == state.password.map(str::as_bytes) {
                    b"+OK\r\n".to_vec()
                } else {
                    b"-WRONGPASS invalid username-password pair or user is disabled.\r\n".to_vec()
                }
            }
            Some(b"GET") => {
                if arg(1) == Some(b"wrongtype") {
                    return b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec();
                }
                match state.values.lock().unwrap().get(arg(1).unwrap()).cloned() {
                    Some(value) => {
                        let mut reply = format!("${}\r\n", value.len()).into_bytes();
                        reply.extend_from_slice(&value);
                        reply.extend_from_slice(b"\r\n");
                        reply
                    }
                    None => b"$-1\r\n".to_vec(),
                }
            }
            Some(b"SET") => {
                state
                    .values
                    .lock()
                    .unwrap()
                    .insert(arg(1).unwrap().to_vec(), arg(2).unwrap().to_vec());
                if arg(3) == Some(b"EX") {
                    let seconds = std::str::from_utf8(arg(4).unwrap()).unwrap();
                    *state.expiry.lock().unwrap() = Some(seconds.parse().unwrap());
                }
                b"+OK\r\n".to_vec()
            }
            _ => b"-ERR unknown command\r\n".to_vec(),
        }
    }

    #[tokio::test]
    async fn roundtrips_with_and_without_compression() {
        for compression in [false, true] {
            let (address, state) = spawn_mock_redis(None).await;
            let mut config = config(address, None);
            config.enable_compression = compression;
            let backend = RedisBackend::new(&config).await.unwrap();
            let metadata =
                CacheValueMetadata::new(Some("inline".into()), Some("text/plain".into()));
            backend
                .put(
                    "some/key",
                    metadata.clone(),
                    chunked_body(b"redis payload".to_vec()),
                )
                .await
                .unwrap();
            let value = backend.get("some/key").await.unwrap().unwrap();
            let mut expected = metadata;
            expected.etag = Some(rbcs_common::digest::digest_hex("MD5", b"redis payload").unwrap());
            assert_eq!(value.metadata, expected);
            assert_eq!(collect(value).await, b"redis payload");
            assert!(backend.get("missing").await.unwrap().is_none());
            backend
                .put("empty", CacheValueMetadata::default(), body(b""))
                .await
                .unwrap();
            assert!(
                collect(backend.get("empty").await.unwrap().unwrap())
                    .await
                    .is_empty()
            );
            assert_eq!(*state.expiry.lock().unwrap(), Some(60));
            // The connection opened at startup serves everything that follows.
            assert_eq!(state.accepted.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn large_value_roundtrips_through_spool_and_stream() {
        let (address, _) = spawn_mock_redis(None).await;
        for compression in [false, true] {
            let mut config = config(address, None);
            config.enable_compression = compression;
            let backend = RedisBackend::new(&config).await.unwrap();
            let data = random_bytes(backend::SPOOL_MEMORY_LIMIT + 500_000);
            backend
                .put(
                    "some/key",
                    CacheValueMetadata::default(),
                    chunked_body(data.clone()),
                )
                .await
                .unwrap();
            let value = backend.get("some/key").await.unwrap().unwrap();
            assert_eq!(
                value.metadata.etag,
                Some(rbcs_common::digest::digest_hex("MD5", &data).unwrap())
            );
            assert_eq!(collect(value).await, data);
        }
    }

    #[tokio::test]
    async fn unread_get_drains_the_reply_so_head_keeps_the_connection() {
        let (address, state) = spawn_mock_redis(None).await;
        let backend = RedisBackend::new(&config(address, None)).await.unwrap();
        backend
            .put(
                "some/key",
                CacheValueMetadata::default(),
                chunked_body(random_bytes(300_000)),
            )
            .await
            .unwrap();
        backend
            .put("small", CacheValueMetadata::default(), body(b"small value"))
            .await
            .unwrap();

        // A HEAD request drops the body without reading a single chunk.
        drop(backend.get("some/key").await.unwrap().unwrap());
        let server = Arc::clone(backend.select(b"some/key"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.pool.idle_connections() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        // The bulk string's trailing CRLF must have gone with the payload.
        let value = backend.get("small").await.unwrap().unwrap();
        assert_eq!(collect(value).await, b"small value");
        assert_eq!(state.accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn truncated_reply_is_a_stream_error_and_closes_the_connection() {
        let (address, state) = spawn_mock_redis(None).await;
        let backend = RedisBackend::new(&config(address, None)).await.unwrap();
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
        assert_eq!(state.accepted.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn error_reply_is_a_backend_error() {
        let (address, _) = spawn_mock_redis(None).await;
        let backend = RedisBackend::new(&config(address, None)).await.unwrap();
        let error = backend
            .get("wrongtype")
            .await
            .err()
            .expect("a key of the wrong type is an error");
        assert!(error.to_string().contains("WRONGTYPE"), "{error}");
    }

    #[tokio::test]
    async fn authenticates_new_connections_only() {
        let (address, state) = spawn_mock_redis(Some("secret")).await;
        let backend = RedisBackend::new(&config(address, Some("secret")))
            .await
            .unwrap();
        backend
            .put("small", CacheValueMetadata::default(), body(b"small value"))
            .await
            .unwrap();
        assert_eq!(
            collect(backend.get("small").await.unwrap().unwrap()).await,
            b"small value"
        );
        assert_eq!(state.auths.load(Ordering::SeqCst), 1);

        // A reply that is still being streamed holds the first connection.
        let held = backend.get("small").await.unwrap().unwrap();
        assert_eq!(
            collect(backend.get("small").await.unwrap().unwrap()).await,
            b"small value"
        );
        assert_eq!(state.auths.load(Ordering::SeqCst), 2);
        drop(held);
    }

    #[tokio::test]
    async fn wrong_password_fails_at_startup() {
        let (address, _) = spawn_mock_redis(Some("secret")).await;
        let error = RedisBackend::new(&config(address, Some("nope")))
            .await
            .err()
            .expect("a wrong password is rejected at startup");
        assert!(error.to_string().contains("WRONGPASS"), "{error}");
    }

    #[tokio::test]
    async fn unreachable_server_fails_at_startup() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = RedisBackend::new(&config(address, None))
            .await
            .err()
            .expect("an unreachable server is rejected at startup");
        assert!(
            error.to_string().contains("cannot connect to redis server"),
            "{error}"
        );
    }
}
