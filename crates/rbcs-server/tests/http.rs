//! HTTP integration tests for the RBCS server.

use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_TYPE};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use rbcs_common::bytesize::ByteSize;
use rbcs_common::config::{
    BindConfig, CacheConfig, ConnectionConfig, FileSystemCacheConfig, InMemoryCacheConfig,
    RateLimiterConfig, ServerConfig,
};
use rbcs_server::{Server, ServerHandle};

async fn start_server(prefix: Option<&str>, cache: CacheConfig) -> ServerHandle {
    start_server_with_connection(prefix, cache, ConnectionConfig::default()).await
}

async fn start_server_with_connection(
    prefix: Option<&str>,
    cache: CacheConfig,
    connection: ConnectionConfig,
) -> ServerHandle {
    let config = ServerConfig {
        path: prefix.map(str::to_owned),
        bind: BindConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            backlog: 128,
            proxy_protocol: false,
            trusted_proxies: Vec::new(),
        },
        connection,
        rate_limiter: RateLimiterConfig::default(),
        cache,
        tls: None,
        authentication: Default::default(),
        users: Vec::new(),
        anonymous: None,
        groups: Vec::new(),
    };
    Server::new(config).run().await.expect("server starts")
}

fn memory_cache() -> CacheConfig {
    CacheConfig::InMemory(InMemoryCacheConfig {
        max_age: Duration::from_secs(3600),
        digest: None,
        enable_compression: true,
        compression_level: -1,
        max_size: ByteSize(1 << 20),
    })
}

struct TestResponse {
    status: StatusCode,
    headers: hyper::HeaderMap,
    body: Bytes,
}

impl TestResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

async fn request(
    address: SocketAddr,
    method: Method,
    path: &str,
    body: impl Into<Bytes>,
    headers: &[(&str, &str)],
) -> TestResponse {
    let stream = TcpStream::connect(address).await.expect("connect");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut builder = Request::builder().method(method.clone()).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Full::new(body.into())).expect("valid request");
    let response = sender.send_request(request).await.expect("response");
    let (parts, body) = response.into_parts();
    let body = body.collect().await.expect("body").to_bytes();
    TestResponse {
        status: parts.status,
        headers: parts.headers,
        body,
    }
}

#[tokio::test]
async fn put_and_get_roundtrip() {
    let server = start_server(None, memory_cache()).await;
    let address = server.local_addr();
    let payload = b"binary payload".to_vec();

    let response = request(
        address,
        Method::PUT,
        "/some/key",
        payload.clone(),
        &[
            (CONTENT_TYPE.as_str(), "application/octet-stream"),
            (
                CONTENT_DISPOSITION.as_str(),
                "attachment; filename=\"x.bin\"",
            ),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(response.body, Bytes::from("some/key"));

    let response = request(address, Method::GET, "/some/key", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), payload.as_slice());
    assert_eq!(
        response.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(
        response.header("content-disposition"),
        Some("attachment; filename=\"x.bin\"")
    );
    assert_eq!(response.header("etag"), Some(etag_of(&payload).as_str()));

    server.shutdown().await.unwrap();
}

/// The strong `ETag` rbcs derives for `value`: its quoted MD5, as S3 and
/// RustFS do.
fn etag_of(value: &[u8]) -> String {
    format!(
        "\"{}\"",
        rbcs_common::digest::digest_hex("MD5", value).unwrap()
    )
}

#[tokio::test]
async fn missing_key_returns_404() {
    let server = start_server(None, memory_cache()).await;
    let response = request(server.local_addr(), Method::GET, "/nope", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn head_matches_get_headers_without_body() {
    let server = start_server(None, memory_cache()).await;
    let address = server.local_addr();

    let response = request(
        address,
        Method::PUT,
        "/some/key",
        Bytes::from_static(b"binary payload"),
        &[
            (CONTENT_TYPE.as_str(), "application/octet-stream"),
            (
                CONTENT_DISPOSITION.as_str(),
                "attachment; filename=\"x.bin\"",
            ),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    let response = request(address, Method::HEAD, "/some/key", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.body.is_empty());
    assert_eq!(
        response.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(
        response.header("content-disposition"),
        Some("attachment; filename=\"x.bin\"")
    );
    assert_eq!(
        response.header("etag"),
        Some(etag_of(b"binary payload").as_str())
    );

    // The negotiated encoding is announced although nothing is sent.
    let response = request(
        address,
        Method::HEAD,
        "/some/key",
        Bytes::new(),
        &[(ACCEPT_ENCODING.as_str(), "gzip")],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.header("content-encoding"), Some("gzip"));
    assert!(response.body.is_empty());

    let response = request(address, Method::HEAD, "/nope", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn unsupported_method_returns_405() {
    let server = start_server(None, memory_cache()).await;
    for method in [Method::POST, Method::TRACE, Method::DELETE] {
        let response = request(server.local_addr(), method, "/key", Bytes::new(), &[]).await;
        assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.header("allow"), Some("GET, HEAD, PUT"));
    }
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn health_check_is_a_get_without_a_key() {
    let server = start_server(None, memory_cache()).await;
    let address = server.local_addr();
    for method in [Method::GET, Method::HEAD] {
        let response = request(address, method, "/", Bytes::new(), &[]).await;
        assert_eq!(response.status, StatusCode::OK);
        assert!(response.body.is_empty());
    }
    // A GET on a key is still a cache lookup.
    let response = request(address, Method::GET, "/key", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    // The root path never stores a value and is not a supported write target;
    // POST is always rejected.
    let response = request(address, Method::PUT, "/", Bytes::from_static(b"value"), &[]).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = request(address, Method::GET, "/", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.body.is_empty());
    let response = request(address, Method::POST, "/", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.header("allow"), Some("GET, HEAD, PUT"));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn health_check_lives_at_the_base_path() {
    let server = start_server(Some("/some/nested/path"), memory_cache()).await;
    let address = server.local_addr();
    let response = request(address, Method::GET, "/some/nested/path", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.body.is_empty());
    // The bare root is outside the configured prefix.
    let response = request(address, Method::GET, "/", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn prefix_is_enforced() {
    let server = start_server(Some("/some/nested/path"), memory_cache()).await;
    let address = server.local_addr();

    let response = request(
        address,
        Method::PUT,
        "/some/nested/path/key",
        Bytes::from_static(b"value"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    let response = request(
        address,
        Method::GET,
        "/some/nested/path/key",
        Bytes::new(),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);

    let response = request(
        address,
        Method::GET,
        "/some/other/path/key",
        Bytes::new(),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    let response = request(
        address,
        Method::PUT,
        "/some/other/path/key",
        Bytes::from_static(b"value"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn relative_paths_are_normalized() {
    let server = start_server(Some("/some/nested/path"), memory_cache()).await;
    let address = server.local_addr();

    let response = request(
        address,
        Method::PUT,
        "/some/nested/path/key",
        Bytes::from_static(b"value"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    let response = request(
        address,
        Method::GET,
        "/some/other/path/../../nested/path/key",
        Bytes::new(),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);

    let response = request(
        address,
        Method::GET,
        "/some/nested/path/../../../some/other/path/key",
        Bytes::new(),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_size_limit_is_enforced() {
    let connection = ConnectionConfig {
        max_request_size: ByteSize(16),
        ..Default::default()
    };
    let server = start_server_with_connection(None, memory_cache(), connection).await;
    let address = server.local_addr();

    let response = request(
        address,
        Method::PUT,
        "/small",
        Bytes::from_static(b"0123456789"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    let response = request(
        address,
        Method::PUT,
        "/large",
        Bytes::from_static(b"0123456789abcdef0123456789"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn responses_are_compressed_when_accepted() {
    let server = start_server(None, memory_cache()).await;
    let address = server.local_addr();
    let payload = b"compressible payload ".repeat(200);

    let response = request(
        address,
        Method::PUT,
        "/key",
        payload.clone(),
        &[(CONTENT_TYPE.as_str(), "text/plain")],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    let response = request(
        address,
        Method::GET,
        "/key",
        Bytes::new(),
        &[(ACCEPT_ENCODING.as_str(), "gzip")],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.header("content-encoding"), Some("gzip"));
    // The encoding changes the bytes, so the ETag is the weak form.
    assert_eq!(
        response.header("etag"),
        Some(format!("W/{}", etag_of(&payload)).as_str())
    );
    let mut decoder = flate2::read::GzDecoder::new(response.body.as_ref());
    let mut decompressed = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decompressed).unwrap();
    assert_eq!(decompressed, payload);

    let response = request(address, Method::GET, "/key", Bytes::new(), &[]).await;
    assert_eq!(response.header("content-encoding"), None);
    assert_eq!(response.header("etag"), Some(etag_of(&payload).as_str()));
    assert_eq!(response.body.as_ref(), payload.as_slice());

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn if_none_match_answers_304_for_a_known_etag() {
    let server = start_server(None, memory_cache()).await;
    let address = server.local_addr();
    let payload = b"binary payload";
    let etag = etag_of(payload);

    let response = request(
        address,
        Method::PUT,
        "/some/key",
        Bytes::from_static(payload),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // `*` and the weak form match too (weak comparison, RFC 9110 §13.1.2).
    for condition in ["*", etag.as_str(), &format!("W/{etag}")] {
        let response = request(
            address,
            Method::GET,
            "/some/key",
            Bytes::new(),
            &[("if-none-match", condition)],
        )
        .await;
        assert_eq!(response.status, StatusCode::NOT_MODIFIED, "{condition}");
        assert!(response.body.is_empty(), "{condition}");
        assert_eq!(response.header("etag"), Some(etag.as_str()), "{condition}");
    }

    // HEAD revalidates the same way.
    let response = request(
        address,
        Method::HEAD,
        "/some/key",
        Bytes::new(),
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_MODIFIED);
    assert!(response.body.is_empty());

    // A stale tag gets the current value.
    let response = request(
        address,
        Method::GET,
        "/some/key",
        Bytes::new(),
        &[("if-none-match", "\"00000000000000000000000000000000\"")],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), payload);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn values_stored_before_etags_are_served_without_one() {
    use base64::Engine as _;

    let directory =
        std::env::temp_dir().join(format!("rbcs-http-test-{:016x}", rand::random::<u64>()));
    // Envelope written before the `etag` field existed: the two metadata
    // fields of the original layout, both `None`.
    let mut entry = b"RBCS\x01\x00\x02\x00\x00\x00\x00\x00".to_vec();
    entry.extend_from_slice(b"legacy value");
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("legacy");
    let path = directory.join(&encoded[..2]).join(&encoded);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &entry).unwrap();

    let cache = CacheConfig::FileSystem(FileSystemCacheConfig {
        path: Some(directory.clone()),
        max_age: Duration::from_secs(3600),
        digest: None,
        enable_compression: true,
        compression_level: -1,
    });
    let server = start_server(None, cache).await;
    let response = request(
        server.local_addr(),
        Method::GET,
        "/legacy",
        Bytes::new(),
        &[("if-none-match", "*")],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body, Bytes::from_static(b"legacy value"));
    assert_eq!(response.header("etag"), None);

    server.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn filesystem_cache_persists_across_restarts() {
    let directory =
        std::env::temp_dir().join(format!("rbcs-http-test-{:016x}", rand::random::<u64>()));
    let cache = || {
        CacheConfig::FileSystem(FileSystemCacheConfig {
            path: Some(directory.clone()),
            max_age: Duration::from_secs(3600),
            digest: None,
            enable_compression: true,
            compression_level: -1,
        })
    };

    let server = start_server(None, cache()).await;
    let response = request(
        server.local_addr(),
        Method::PUT,
        "/key",
        Bytes::from_static(b"persistent value"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    server.shutdown().await.unwrap();

    let server = start_server(None, cache()).await;
    let response = request(server.local_addr(), Method::GET, "/key", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body, Bytes::from_static(b"persistent value"));
    server.shutdown().await.unwrap();

    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn keep_alive_serves_multiple_requests() {
    let server = start_server(None, memory_cache()).await;
    let address = server.local_addr();
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let connection_task = tokio::spawn(async move {
        let _ = connection.await;
    });

    for index in 0..5 {
        let key = format!("/key-{index}");
        let payload = format!("value-{index}").into_bytes();
        let response = send(
            &mut sender,
            Method::PUT,
            &key,
            Bytes::from(payload.clone()),
            &[],
        )
        .await;
        assert_eq!(response.status, StatusCode::CREATED);

        let response = send(&mut sender, Method::GET, &key, Bytes::new(), &[]).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.body.as_ref(), payload.as_slice());
    }
    drop(sender);
    let _ = connection_task.await;
    server.shutdown().await.unwrap();
}

type Sender = hyper::client::conn::http1::SendRequest<Full<Bytes>>;

async fn send(
    sender: &mut Sender,
    method: Method,
    path: &str,
    body: impl Into<Bytes>,
    headers: &[(&str, &str)],
) -> TestResponse {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Full::new(body.into())).unwrap();
    let response = sender.send_request(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    TestResponse {
        status: parts.status,
        headers: parts.headers,
        body,
    }
}
