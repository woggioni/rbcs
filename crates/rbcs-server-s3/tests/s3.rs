//! Integration tests for the S3 cache backend against an in-process S3 stub
//! that verifies AWS Signature Version 4 and payload SHA-256 hashes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use flate2::read::ZlibDecoder;
use futures_util::{StreamExt, stream};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper::header::CONTENT_LENGTH;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use rbcs_api::{
    ByteStream, CacheBackend, CacheError, CacheValueMetadata, CachedValue, ContentTooLargeError,
    envelope,
};
use rbcs_common::config::S3CacheConfig;
use rbcs_common::digest;
use rbcs_server_s3::S3Backend;
use rbcs_server_s3::sigv4::{SigV4Signer, sha256_hex};

const ACCESS_KEY: &str = "AKIAIOSFODNN7EXAMPLE";
const SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
const REGION: &str = "us-east-1";
const BUCKET: &str = "test-bucket";
const EXPIRES_METADATA: &str = "x-amz-meta-expires";

#[derive(Clone)]
struct StoredObject {
    content: Vec<u8>,
    expires: Option<String>,
}

struct StubState {
    objects: Mutex<HashMap<String, StoredObject>>,
    requests: Mutex<Vec<String>>,
    connections: AtomicUsize,
    active_requests: AtomicUsize,
    peak_active_requests: AtomicUsize,
    failing_status: Mutex<Option<u16>>,
    gate: Mutex<Option<Arc<Notify>>>,
    gate_arrived: Mutex<Option<Arc<Notify>>>,
    truncate_next_response: AtomicBool,
    response_delay: Mutex<Option<Duration>>,
}

struct StubS3 {
    endpoint: String,
    state: Arc<StubState>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl StubS3 {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let state = Arc::new(StubState {
            objects: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            connections: AtomicUsize::new(0),
            active_requests: AtomicUsize::new(0),
            peak_active_requests: AtomicUsize::new(0),
            failing_status: Mutex::new(None),
            gate: Mutex::new(None),
            gate_arrived: Mutex::new(None),
            truncate_next_response: AtomicBool::new(false),
            response_delay: Mutex::new(None),
        });
        let (shutdown, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let server_state = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let state = Arc::clone(&server_state);
                        state.connections.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(async move {
                            let service = service_fn(move |request| {
                                let state = Arc::clone(&state);
                                async move {
                                    Ok::<_, std::convert::Infallible>(
                                        handle_request(state, request).await,
                                    )
                                }
                            });
                            let _ = http1::Builder::new()
                                .keep_alive(true)
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        });
                    }
                }
            }
        });
        Self {
            endpoint: format!("http://{addr}"),
            state,
            shutdown,
        }
    }

    fn config(&self) -> S3CacheConfig {
        S3CacheConfig {
            bucket: BUCKET.to_string(),
            region: REGION.to_string(),
            endpoint: Some(self.endpoint.clone()),
            access_key: ACCESS_KEY.to_string(),
            secret_key: SECRET_KEY.to_string(),
            key_prefix: None,
            digest: None,
            max_age: Duration::from_secs(24 * 60 * 60),
            enable_compression: true,
            compression_level: -1,
            max_connections: 8,
            connection_timeout: Duration::from_secs(5),
        }
    }

    fn backend(&self) -> S3Backend {
        S3Backend::new(&self.config()).unwrap()
    }
}

impl Drop for StubS3 {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

type StubBody = UnsyncBoxBody<Bytes, std::io::Error>;

fn full_body(bytes: impl Into<Bytes>) -> StubBody {
    BodyExt::boxed_unsync(Full::new(bytes.into()).map_err(|never| match never {}))
}

async fn handle_request(state: Arc<StubState>, request: Request<Incoming>) -> Response<StubBody> {
    let active = state.active_requests.fetch_add(1, Ordering::SeqCst) + 1;
    state
        .peak_active_requests
        .fetch_max(active, Ordering::SeqCst);
    let _active_guard = ActiveGuard(&state.active_requests);

    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let mut headers = HashMap::new();
    for (name, value) in request.headers() {
        if let Ok(text) = value.to_str() {
            headers.insert(name.as_str().to_ascii_lowercase(), text.to_string());
        }
    }

    state
        .requests
        .lock()
        .unwrap()
        .push(format!("{} {path}", method.as_str()));

    let gate = state.gate.lock().unwrap().clone();
    let gate_arrived = state.gate_arrived.lock().unwrap().clone();
    if let Some(arrived) = gate_arrived {
        arrived.notify_waiters();
    }
    if let Some(gate) = gate {
        gate.notified().await;
    }

    let delay = *state.response_delay.lock().unwrap();
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }

    let content = match request.into_body().collect().await {
        Ok(collected) => collected.to_bytes().to_vec(),
        Err(_) => return xml_error(StatusCode::BAD_REQUEST, "IncompleteBody"),
    };

    if state.truncate_next_response.swap(false, Ordering::SeqCst) {
        // The pause before the failure lets the client receive the response
        // head and the first chunk, so the truncation surfaces as a body
        // error instead of a connection abort.
        let body = StreamBody::new(
            stream::once(async { Ok(Frame::data(Bytes::from(vec![0u8; 4]))) }).chain(stream::once(
                async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Err(std::io::Error::other("truncated response"))
                },
            )),
        );
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, "1000")
            .body(BodyExt::boxed_unsync(body))
            .unwrap();
    }

    let authorization = headers.get("authorization").map(String::as_str);
    if authorization.is_none_or(|auth| !verify_signature(method.as_str(), &path, &headers, auth)) {
        return xml_error(StatusCode::FORBIDDEN, "SignatureDoesNotMatch");
    }

    if headers.get("x-amz-content-sha256").map(String::as_str)
        != Some(sha256_hex(&content).as_str())
    {
        return xml_error(StatusCode::BAD_REQUEST, "XAmzContentSHA256Mismatch");
    }

    if let Some(code) = *state.failing_status.lock().unwrap() {
        let status = StatusCode::from_u16(code).unwrap();
        return xml_error(status, "InternalError");
    }

    let prefix = format!("/{BUCKET}/");
    let key = path.strip_prefix(&prefix).unwrap_or("").to_string();

    match method {
        Method::PUT => {
            let expires = headers.get(EXPIRES_METADATA).cloned();
            state
                .objects
                .lock()
                .unwrap()
                .insert(key, StoredObject { content, expires });
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_LENGTH, "0")
                .body(full_body(Bytes::new()))
                .unwrap()
        }
        Method::GET => {
            let found = state.objects.lock().unwrap().get(&key).cloned();
            match found {
                None => xml_error(StatusCode::NOT_FOUND, "NoSuchKey"),
                Some(stored) => {
                    let mut builder = Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_LENGTH, stored.content.len().to_string());
                    if let Some(expires) = stored.expires {
                        builder = builder.header(EXPIRES_METADATA, expires);
                    }
                    builder.body(full_body(stored.content)).unwrap()
                }
            }
        }
        Method::DELETE => {
            state.objects.lock().unwrap().remove(&key);
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header(CONTENT_LENGTH, "0")
                .body(full_body(Bytes::new()))
                .unwrap()
        }
        _ => xml_error(StatusCode::METHOD_NOT_ALLOWED, "MethodNotAllowed"),
    }
}

struct ActiveGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn verify_signature(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    authorization: &str,
) -> bool {
    let Some(rest) = authorization.split("SignedHeaders=").nth(1) else {
        return false;
    };
    let Some(signed_list) = rest.split(',').next() else {
        return false;
    };
    let mut signed = BTreeMap::new();
    for name in signed_list.split(';') {
        let Some(value) = headers.get(name) else {
            return false;
        };
        signed.insert(name.to_string(), value.clone());
    }
    let signer = SigV4Signer::new(
        ACCESS_KEY.to_string(),
        SECRET_KEY.to_string(),
        REGION.to_string(),
    );
    signer.authorization_header(method, path, &signed) == authorization
}

fn xml_error(status: StatusCode, code: &str) -> Response<StubBody> {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>stub error message</Message></Error>"
    );
    Response::builder()
        .status(status)
        .header(CONTENT_LENGTH, body.len().to_string())
        .body(full_body(body))
        .unwrap()
}

fn byte_stream(data: Vec<u8>) -> ByteStream {
    let chunks: Vec<std::io::Result<Bytes>> = data
        .chunks(1024)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    Box::pin(stream::iter(chunks))
}

async fn collect_value(value: CachedValue) -> Vec<u8> {
    let mut body = value.body;
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        out.extend_from_slice(&chunk.unwrap());
    }
    out
}

fn deterministic_bytes(size: usize) -> Vec<u8> {
    let mut state: u64 = size as u64 ^ 0x9e37_79b9_7f4a_7c15;
    (0..size)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xff) as u8
        })
        .collect()
}

fn list_s3_temp_files() -> HashSet<PathBuf> {
    std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rbcs-server-s3-"))
        })
        .collect()
}

#[tokio::test]
async fn put_stores_signed_object_with_envelope_layout() {
    let stub = StubS3::start().await;
    let backend = stub.backend();
    let content = deterministic_bytes(10_000);
    let metadata = CacheValueMetadata::new(
        Some("attachment; filename=\"result.zip\"".into()),
        Some("application/zip".into()),
    );

    backend
        .put("key1", metadata.clone(), byte_stream(content.clone()))
        .await
        .unwrap();

    let stored = stub
        .state
        .objects
        .lock()
        .unwrap()
        .get("key1")
        .cloned()
        .expect("object was not stored");

    let header = envelope::decode_header(&stored.content).unwrap();
    assert!(header.compressed);
    let mut expected = metadata;
    expected.etag = Some(digest::digest_hex("MD5", &content).unwrap());
    assert_eq!(header.metadata, expected);
    let mut decoded = Vec::new();
    ZlibDecoder::new(&stored.content[header.len..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, content);

    let expires = humantime::parse_rfc3339(stored.expires.as_deref().expect("missing expires"))
        .expect("valid RFC 3339 expires");
    let now = SystemTime::now();
    assert!(expires > now);
    assert!(expires < now + Duration::from_secs(2 * 24 * 60 * 60));

    assert_eq!(
        *stub.state.requests.lock().unwrap(),
        vec!["PUT /test-bucket/key1"]
    );
}

#[tokio::test]
async fn get_streams_back_what_was_put() {
    for compression in [true, false] {
        let stub = StubS3::start().await;
        let mut config = stub.config();
        config.enable_compression = compression;
        let backend = S3Backend::new(&config).unwrap();

        let content = deterministic_bytes(10_000);
        let metadata = CacheValueMetadata::new(
            Some("attachment; filename=\"result.zip\"".into()),
            Some("application/zip".into()),
        );
        backend
            .put(
                "some key/with space",
                metadata.clone(),
                byte_stream(content.clone()),
            )
            .await
            .unwrap();

        let value = backend.get("some key/with space").await.unwrap().unwrap();
        let mut expected = metadata;
        expected.etag = Some(digest::digest_hex("MD5", &content).unwrap());
        assert_eq!(value.metadata, expected);
        assert_eq!(collect_value(value).await, content);
        assert_eq!(
            stub.state
                .requests
                .lock()
                .unwrap()
                .last()
                .map(String::as_str),
            Some("GET /test-bucket/some%20key/with%20space")
        );
    }
}

#[tokio::test]
async fn empty_entry_round_trips() {
    for compression in [true, false] {
        let stub = StubS3::start().await;
        let mut config = stub.config();
        config.enable_compression = compression;
        let backend = S3Backend::new(&config).unwrap();

        backend
            .put(
                "key",
                CacheValueMetadata::default(),
                byte_stream(Vec::new()),
            )
            .await
            .unwrap();

        let value = backend.get("key").await.unwrap().unwrap();
        // The ETag of an empty value is the MD5 of zero bytes.
        assert_eq!(
            value.metadata.etag.as_deref(),
            Some("d41d8cd98f00b204e9800998ecf8427e")
        );
        assert!(collect_value(value).await.is_empty());
    }
}

#[tokio::test]
async fn keys_are_prefixed_and_digested() {
    let stub = StubS3::start().await;
    let mut config = stub.config();
    config.key_prefix = Some("rbcs".to_string());
    config.digest = Some("SHA-256".to_string());
    let backend = S3Backend::new(&config).unwrap();

    backend
        .put("key", CacheValueMetadata::default(), byte_stream(vec![1]))
        .await
        .unwrap();

    let expected_digest = digest::digest_hex("SHA-256", b"key").unwrap();
    let expected_key = format!("rbcs/{expected_digest}");
    assert!(
        stub.state
            .objects
            .lock()
            .unwrap()
            .contains_key(&expected_key)
    );
    assert_eq!(
        stub.state
            .requests
            .lock()
            .unwrap()
            .last()
            .map(String::as_str),
        Some(format!("PUT /test-bucket/{expected_key}").as_str())
    );
}

#[tokio::test]
async fn concurrent_requests_respect_max_connections() {
    let stub = StubS3::start().await;
    *stub.state.response_delay.lock().unwrap() = Some(Duration::from_millis(20));
    let mut config = stub.config();
    config.max_connections = 4;
    let backend = Arc::new(S3Backend::new(&config).unwrap());

    let mut handles = Vec::new();
    for index in 0..12 {
        let backend = Arc::clone(&backend);
        handles.push(tokio::spawn(async move {
            let key = format!("concurrent-{index}");
            let content = deterministic_bytes(20_000 + index * 17);
            backend
                .put(
                    &key,
                    CacheValueMetadata::default(),
                    byte_stream(content.clone()),
                )
                .await
                .unwrap();
            let value = backend.get(&key).await.unwrap().unwrap();
            assert_eq!(collect_value(value).await, content);
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    assert!(stub.state.peak_active_requests.load(Ordering::SeqCst) <= 4);
}

#[tokio::test]
async fn get_reports_missing_object() {
    let stub = StubS3::start().await;
    let backend = stub.backend();
    assert!(backend.get("missing").await.unwrap().is_none());
}

#[tokio::test]
async fn expired_object_is_reported_missing_and_deleted() {
    let stub = StubS3::start().await;
    let backend = stub.backend();
    backend
        .put("key", CacheValueMetadata::default(), byte_stream(vec![1]))
        .await
        .unwrap();

    let past = humantime::format_rfc3339(SystemTime::now() - Duration::from_secs(60)).to_string();
    stub.state
        .objects
        .lock()
        .unwrap()
        .get_mut("key")
        .unwrap()
        .expires = Some(past);

    assert!(backend.get("key").await.unwrap().is_none());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if stub
            .state
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|req| req == "DELETE /test-bucket/key")
            && !stub.state.objects.lock().unwrap().contains_key("key")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expired entry was not deleted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn corrupt_object_is_reported_missing() {
    let stub = StubS3::start().await;
    let backend = stub.backend();

    for corrupt in [Vec::new(), b"not-an-rbcs-envelope".to_vec()] {
        stub.state.objects.lock().unwrap().insert(
            "key".to_string(),
            StoredObject {
                content: corrupt,
                expires: None,
            },
        );
        assert!(backend.get("key").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn s3_failure_becomes_cache_error() {
    let stub = StubS3::start().await;
    *stub.state.failing_status.lock().unwrap() = Some(500);
    let backend = stub.backend();

    let error = backend.get("key").await.err().expect("expected error");
    let message = error.to_string();
    assert!(
        matches!(error, CacheError::Backend(_))
            && message.contains(
                "S3 GET of object 'key' failed with status 500 Internal Server Error (InternalError): stub error message"
            ),
        "unexpected error: {message}"
    );

    let error = backend
        .put("key", CacheValueMetadata::default(), byte_stream(vec![1]))
        .await
        .expect_err("expected error");
    let message = error.to_string();
    assert!(
        matches!(error, CacheError::Backend(_))
            && message.contains("S3 PUT of object 'key' failed with status 500"),
        "unexpected error: {message}"
    );
}

#[tokio::test]
async fn wrong_credentials_are_rejected() {
    let stub = StubS3::start().await;
    let mut config = stub.config();
    config.secret_key = "not-the-secret-key".to_string();
    let backend = S3Backend::new(&config).unwrap();

    let error = backend.get("key").await.err().expect("expected error");
    let message = error.to_string();
    assert!(
        matches!(error, CacheError::Backend(_)) && message.contains("SignatureDoesNotMatch"),
        "unexpected error: {message}"
    );
}

#[tokio::test]
async fn connection_dropped_by_s3_fails_and_pool_recovers() {
    let stub = StubS3::start().await;
    let backend = stub.backend();
    stub.state
        .truncate_next_response
        .store(true, Ordering::SeqCst);

    let put_err = backend
        .put("key", CacheValueMetadata::default(), byte_stream(vec![1]))
        .await
        .expect_err("expected truncated PUT response to fail");
    assert!(
        put_err
            .to_string()
            .contains("returned status 200 OK but the response could not be read"),
        "unexpected error: {put_err}"
    );

    stub.state
        .truncate_next_response
        .store(true, Ordering::SeqCst);
    let get_err = backend.get("key").await.err().expect("expected error");
    assert!(
        get_err
            .to_string()
            .contains("returned status 200 OK but the body could not be read"),
        "unexpected error: {get_err}"
    );

    let content = deterministic_bytes(10_000);
    backend
        .put(
            "key",
            CacheValueMetadata::default(),
            byte_stream(content.clone()),
        )
        .await
        .unwrap();
    let value = backend.get("key").await.unwrap().unwrap();
    assert_eq!(collect_value(value).await, content);
}

#[tokio::test]
async fn cancelled_upload_discards_temporary_file() {
    let stub = StubS3::start().await;
    let gate = Arc::new(Notify::new());
    let arrived = Arc::new(Notify::new());
    *stub.state.gate.lock().unwrap() = Some(Arc::clone(&gate));
    *stub.state.gate_arrived.lock().unwrap() = Some(Arc::clone(&arrived));

    let before = list_s3_temp_files();
    let backend = Arc::new(stub.backend());
    let task = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move {
            let _ = backend
                .put(
                    "key",
                    CacheValueMetadata::default(),
                    byte_stream(deterministic_bytes(10_000)),
                )
                .await;
        })
    };

    tokio::time::timeout(Duration::from_secs(5), arrived.notified())
        .await
        .expect("stub did not receive the upload");

    let created: Vec<PathBuf> = list_s3_temp_files()
        .into_iter()
        .filter(|path| !before.contains(path))
        .collect();
    assert!(
        !created.is_empty(),
        "expected a temporary upload file while upload is in progress"
    );

    task.abort();
    let _ = task.await;
    gate.notify_waiters();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if created.iter().all(|path| !path.exists()) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "temporary file was not deleted after cancellation"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn oversized_body_preserves_content_too_large() {
    let stub = StubS3::start().await;
    let backend = stub.backend();
    let body: ByteStream = Box::pin(stream::iter(vec![
        Ok(Bytes::from_static(b"prefix")),
        Err(std::io::Error::other(ContentTooLargeError)),
    ]));

    let error = backend
        .put("too-big", CacheValueMetadata::default(), body)
        .await
        .unwrap_err();
    assert!(error.is_content_too_large(), "got: {error}");
    assert!(stub.state.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unreachable_s3_reports_no_response_and_the_cause() {
    // Bind and drop a listener to obtain a port with nothing listening on it.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let config = S3CacheConfig {
        bucket: BUCKET.to_string(),
        region: REGION.to_string(),
        endpoint: Some(format!("http://{addr}")),
        access_key: ACCESS_KEY.to_string(),
        secret_key: SECRET_KEY.to_string(),
        key_prefix: None,
        digest: None,
        max_age: Duration::from_secs(3600),
        enable_compression: true,
        compression_level: -1,
        max_connections: 1,
        connection_timeout: Duration::from_secs(5),
    };
    let backend = S3Backend::new(&config).unwrap();

    let error = backend.get("key").await.err().expect("expected error");
    let message = error.to_string();
    assert!(
        matches!(error, CacheError::Backend(_))
            && message.contains("without an HTTP response")
            && message.contains("Connection refused"),
        "unexpected error: {message}"
    );
}

#[tokio::test]
async fn connection_is_reused_across_requests() {
    let stub = StubS3::start().await;
    let mut config = stub.config();
    config.max_connections = 1;
    let backend = S3Backend::new(&config).unwrap();

    backend
        .put(
            "k1",
            CacheValueMetadata::default(),
            byte_stream(b"hello".to_vec()),
        )
        .await
        .unwrap();
    let value = backend.get("k1").await.unwrap().unwrap();
    assert_eq!(collect_value(value).await, b"hello");
    assert!(backend.get("missing").await.unwrap().is_none());
    let value = backend.get("k1").await.unwrap().unwrap();
    assert_eq!(collect_value(value).await, b"hello");

    assert_eq!(
        stub.state.connections.load(Ordering::SeqCst),
        1,
        "expected sequential requests to reuse a single keep-alive connection"
    );
}

#[tokio::test]
async fn aws_default_endpoint_initializes_without_error() {
    let config = S3CacheConfig {
        bucket: BUCKET.to_string(),
        region: REGION.to_string(),
        endpoint: None,
        access_key: ACCESS_KEY.to_string(),
        secret_key: SECRET_KEY.to_string(),
        key_prefix: None,
        digest: None,
        max_age: Duration::from_secs(3600),
        enable_compression: true,
        compression_level: -1,
        max_connections: 16,
        connection_timeout: Duration::from_secs(10),
    };
    assert!(S3Backend::new(&config).is_ok());
}
