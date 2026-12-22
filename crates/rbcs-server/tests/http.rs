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

    server.shutdown().await.unwrap();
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
    let response = request(server.local_addr(), Method::POST, "/key", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn trace_echoes_the_request() {
    let server = start_server(None, memory_cache()).await;
    let response = request(
        server.local_addr(),
        Method::TRACE,
        "/some/key",
        Bytes::from_static(b"nonce-bytes"),
        &[("x-custom", "value")],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.header("content-type"), Some("message/http"));
    let text = String::from_utf8_lossy(&response.body);
    assert!(text.starts_with("TRACE /some/key HTTP/1.1\r\n"), "{text}");
    assert!(text.contains("x-custom: value\r\n"), "{text}");
    assert!(text.ends_with("nonce-bytes"), "{text}");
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
    let mut decoder = flate2::read::GzDecoder::new(response.body.as_ref());
    let mut decompressed = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decompressed).unwrap();
    assert_eq!(decompressed, payload);

    let response = request(address, Method::GET, "/key", Bytes::new(), &[]).await;
    assert_eq!(response.header("content-encoding"), None);
    assert_eq!(response.body.as_ref(), payload.as_slice());

    server.shutdown().await.unwrap();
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
