//! Integration tests for authentication, TLS, throttling and connection
//! handling.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use rbcs_common::bytesize::ByteSize;
use rbcs_common::config::{
    AnonymousUserConfig, AuthenticationConfig, BindConfig, CacheConfig,
    ClientCertificateAuthConfig, ConnectionConfig, ForwardedClientCertificateAuthConfig,
    GroupConfig, InMemoryCacheConfig, QuotaConfig, RateLimiterConfig, ServerConfig, TlsConfig,
    UserConfig, X500NameExtractorConfig,
};
use rbcs_common::password::hash_password;
use rbcs_server::{Server, ServerHandle};

struct TestResponse {
    status: StatusCode,
    headers: hyper::HeaderMap,
    body: Bytes,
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

fn base_config(cache: CacheConfig) -> ServerConfig {
    ServerConfig {
        path: None,
        bind: BindConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            backlog: 128,
            proxy_protocol: false,
            trusted_proxies: Vec::new(),
        },
        connection: ConnectionConfig::default(),
        rate_limiter: RateLimiterConfig::default(),
        cache,
        tls: None,
        authentication: AuthenticationConfig::None,
        users: Vec::new(),
        anonymous: None,
        groups: Vec::new(),
    }
}

async fn start(config: ServerConfig) -> ServerHandle {
    Server::new(config).run().await.expect("server starts")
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
    send(&mut sender, method, path, body, headers).await
}

async fn send(
    sender: &mut hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    method: Method,
    path: &str,
    body: impl Into<Bytes>,
    headers: &[(&str, &str)],
) -> TestResponse {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Full::new(body.into())).expect("request");
    let response = sender.send_request(request).await.expect("response");
    let (parts, body) = response.into_parts();
    let body = body.collect().await.expect("body").to_bytes();
    TestResponse {
        status: parts.status,
        headers: parts.headers,
        body,
    }
}

fn basic(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

fn user(name: &str, password: &str) -> UserConfig {
    UserConfig {
        name: name.to_string(),
        password: Some(hash_password(password).unwrap()),
        quota: None,
    }
}

fn group(name: &str, roles: &[rbcs_api::Role], users: &[&str]) -> GroupConfig {
    GroupConfig {
        name: name.to_string(),
        roles: roles.to_vec(),
        users: users.iter().map(|user| user.to_string()).collect(),
        user_quota: None,
        group_quota: None,
    }
}

#[tokio::test]
async fn basic_authentication_and_roles() {
    let mut config = base_config(memory_cache());
    config.authentication = AuthenticationConfig::Basic;
    config.users = vec![
        user("writer", "writer-password"),
        user("reader", "reader-password"),
        user("health", "health-password"),
    ];
    config.anonymous = Some(AnonymousUserConfig::default());
    config.groups = vec![
        group(
            "readers",
            &[rbcs_api::Role::Reader],
            &["reader", "anonymous"],
        ),
        group(
            "writers",
            &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
            &["writer"],
        ),
        group(
            "healthcheckers",
            &[rbcs_api::Role::Healthcheck],
            &["health"],
        ),
    ];
    let server = start(config).await;
    let address = server.local_addr();

    // The anonymous user may read.
    let response = request(address, Method::GET, "/missing", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    // ... but not write.
    let response = request(
        address,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Authenticated writer can store values.
    let authorization = basic("writer", "writer-password");
    let response = request(
        address,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &[
            (AUTHORIZATION.as_str(), authorization.as_str()),
            (CONTENT_TYPE.as_str(), "text/plain"),
        ],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // Reader can fetch it.
    let authorization = basic("reader", "reader-password");
    let response = request(
        address,
        Method::GET,
        "/key",
        Bytes::new(),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body, Bytes::from_static(b"value"));

    // Healthcheck user can TRACE.
    let authorization = basic("health", "health-password");
    let response = request(
        address,
        Method::TRACE,
        "/key",
        Bytes::from_static(b"nonce"),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);

    // ... but not write.
    let authorization = basic("health", "health-password");
    let response = request(
        address,
        Method::PUT,
        "/other",
        Bytes::from_static(b"value"),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Wrong credentials are rejected with 401.
    let authorization = basic("writer", "wrong-password");
    let response = request(
        address,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    let authorization = basic("nobody", "whatever");
    let response = request(
        address,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    server.shutdown().await.unwrap();
}

struct TestCertificates {
    directory: std::path::PathBuf,
    ca_pem: Vec<u8>,
    server_cert_file: std::path::PathBuf,
    server_key_file: std::path::PathBuf,
    client_ca_file: std::path::PathBuf,
    client_cert: CertificateDer<'static>,
    client_key: PrivateKeyDer<'static>,
    /// The same client identity with a P-521 key.
    client_cert_p521: CertificateDer<'static>,
    client_key_p521: PrivateKeyDer<'static>,
}

fn generate_certificates() -> TestCertificates {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};

    let directory =
        std::env::temp_dir().join(format!("rbcs-tls-test-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&directory).unwrap();

    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "rbcs-ca");
    let ca_key = KeyPair::generate().unwrap();
    let ca_certificate = ca_params.self_signed(&ca_key).unwrap();

    let mut server_params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    server_params
        .distinguished_name
        .push(DnType::CommonName, "rbcs-server");
    let server_key = KeyPair::generate().unwrap();
    let server_certificate = server_params
        .signed_by(&server_key, &ca_certificate, &ca_key)
        .unwrap();

    let mut client_params = CertificateParams::new(vec!["rbcs-client".to_string()]).unwrap();
    client_params
        .distinguished_name
        .push(DnType::CommonName, "rbcs-client");
    client_params
        .distinguished_name
        .push(DnType::OrganizationName, "writers");
    let client_key = KeyPair::generate().unwrap();
    let client_certificate = client_params
        .clone()
        .signed_by(&client_key, &ca_certificate, &ca_key)
        .unwrap();

    // The retired Java server accepted P-521 client keys, which `ring` can
    // neither sign with nor verify.
    let client_key_p521 = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P521_SHA512).unwrap();
    let client_certificate_p521 = client_params
        .signed_by(&client_key_p521, &ca_certificate, &ca_key)
        .unwrap();

    let server_cert_file = directory.join("server.pem");
    let server_key_file = directory.join("server.key");
    let client_ca_file = directory.join("ca.pem");
    std::fs::write(&server_cert_file, server_certificate.pem()).unwrap();
    std::fs::write(&server_key_file, server_key.serialize_pem()).unwrap();
    std::fs::write(&client_ca_file, ca_certificate.pem()).unwrap();

    TestCertificates {
        directory,
        ca_pem: ca_certificate.pem().into_bytes(),
        server_cert_file,
        server_key_file,
        client_ca_file,
        client_cert: CertificateDer::from(client_certificate.der().to_vec()),
        client_key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(client_key.serialize_der())),
        client_cert_p521: CertificateDer::from(client_certificate_p521.der().to_vec()),
        client_key_p521: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            client_key_p521.serialize_der(),
        )),
    }
}

async fn tls_request(
    address: SocketAddr,
    client_config: Arc<rustls::ClientConfig>,
    method: Method,
    path: &str,
    body: impl Into<Bytes>,
) -> TestResponse {
    let stream = TcpStream::connect(address).await.expect("connect");
    let connector = TlsConnector::from(client_config);
    let server_name = ServerName::try_from("localhost").unwrap();
    let tls = connector
        .connect(server_name, stream)
        .await
        .expect("TLS handshake");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    send(&mut sender, method, path, body, &[]).await
}

fn client_tls_config(
    ca_pem: &[u8],
    identity: Option<(CertificateDer<'static>, PrivateKeyDer<'static>)>,
) -> Arc<rustls::ClientConfig> {
    let mut roots = RootCertStore::empty();
    for certificate in rustls_pemfile::certs(&mut &ca_pem[..]) {
        roots.add(certificate.unwrap()).unwrap();
    }
    let builder = rustls::ClientConfig::builder().with_root_certificates(roots);
    let config = match identity {
        Some((certificate, key)) => builder
            .with_client_auth_cert(vec![certificate], key)
            .unwrap(),
        None => builder.with_no_client_auth(),
    };
    Arc::new(config)
}

#[tokio::test]
async fn tls_client_certificate_authentication() {
    let certificates = generate_certificates();
    let mut config = base_config(memory_cache());
    config.tls = Some(TlsConfig {
        cert_file: certificates.server_cert_file.clone(),
        key_file: certificates.server_key_file.clone(),
        client_ca_file: Some(certificates.client_ca_file.clone()),
        require_client_certificate: false,
    });
    config.authentication = AuthenticationConfig::ClientCertificate(ClientCertificateAuthConfig {
        user_extractor: Some(X500NameExtractorConfig {
            attribute_name: "CN".to_string(),
            pattern: "(.*)".to_string(),
        }),
        group_extractor: Some(X500NameExtractorConfig {
            attribute_name: "O".to_string(),
            pattern: "(.*)".to_string(),
        }),
    });
    config.anonymous = Some(AnonymousUserConfig::default());
    config.users = vec![UserConfig {
        name: "rbcs-client".to_string(),
        password: None,
        quota: None,
    }];
    config.groups = vec![group(
        "writers",
        &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
        &["rbcs-client"],
    )];
    let server = start(config).await;
    let address = server.local_addr();

    // Without a client certificate the request is anonymous (and not allowed
    // to write).
    let anonymous_client = client_tls_config(&certificates.ca_pem, None);
    let response = tls_request(
        address,
        anonymous_client,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // With the client certificate the writer role is granted.
    let authenticated_client = client_tls_config(
        &certificates.ca_pem,
        Some((
            certificates.client_cert.clone(),
            certificates.client_key.clone_key(),
        )),
    );
    let response = tls_request(
        address,
        authenticated_client,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // A client key on P-521 is offered a matching signature scheme as well.
    let p521_client = client_tls_config(
        &certificates.ca_pem,
        Some((
            certificates.client_cert_p521.clone(),
            certificates.client_key_p521.clone_key(),
        )),
    );
    let response = tls_request(
        address,
        p521_client,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    server.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&certificates.directory);
}

#[tokio::test]
async fn forwarded_client_certificate_authentication() {
    let mut config = base_config(memory_cache());
    config.bind.trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()];
    config.authentication =
        AuthenticationConfig::ForwardedClientCertificate(ForwardedClientCertificateAuthConfig {
            header_name: "X-Client-Cert-Subject-DN".to_string(),
            user_extractor: Some(X500NameExtractorConfig {
                attribute_name: "CN".to_string(),
                pattern: "(.*)".to_string(),
            }),
            group_extractor: Some(X500NameExtractorConfig {
                attribute_name: "O".to_string(),
                pattern: "(.*)".to_string(),
            }),
        });
    config.anonymous = Some(AnonymousUserConfig::default());
    config.users = vec![UserConfig {
        name: "alice".to_string(),
        password: None,
        quota: None,
    }];
    config.groups = vec![group(
        "writers",
        &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
        &["alice"],
    )];
    let server = start(config).await;
    let address = server.local_addr();

    // Missing header: anonymous, cannot write.
    let response = request(
        address,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Forwarded DN is accepted and grants the writer role.
    let response = request(
        address,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &[("X-Client-Cert-Subject-DN", "CN=alice, O=writers")],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    server.shutdown().await.unwrap();

    // With a trust list that does not include the client address, forwarded
    // authentication is refused.
    let mut config = base_config(memory_cache());
    config.bind.trusted_proxies = vec!["10.0.0.0/8".parse().unwrap()];
    config.authentication =
        AuthenticationConfig::ForwardedClientCertificate(ForwardedClientCertificateAuthConfig {
            header_name: "X-Client-Cert-Subject-DN".to_string(),
            user_extractor: Some(X500NameExtractorConfig {
                attribute_name: "CN".to_string(),
                pattern: "(.*)".to_string(),
            }),
            group_extractor: None,
        });
    config.anonymous = Some(AnonymousUserConfig::default());
    let server = start(config).await;
    let response = request(
        server.local_addr(),
        Method::GET,
        "/key",
        Bytes::new(),
        &[("X-Client-Cert-Subject-DN", "CN=alice")],
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn quota_returns_429() {
    let mut config = base_config(memory_cache());
    config.anonymous = Some(AnonymousUserConfig {
        quota: Some(QuotaConfig {
            calls: 1,
            period: Duration::from_secs(3600),
            max_available_calls: Some(1),
            initial_available_calls: Some(1),
        }),
    });
    let server = start(config).await;
    let address = server.local_addr();

    let response = request(address, Method::GET, "/missing", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    let response = request(address, Method::GET, "/missing", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers.contains_key("retry-after"));

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn proxy_protocol_header_is_accepted() {
    let mut config = base_config(memory_cache());
    config.bind.proxy_protocol = true;
    let server = start(config).await;
    let address = server.local_addr();

    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"PROXY TCP4 203.0.113.5 127.0.0.1 12345 8080\r\n")
        .await
        .unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let response = send(
        &mut sender,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &[],
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn idle_connections_are_closed() {
    let mut config = base_config(memory_cache());
    config.connection.read_idle_timeout = Duration::from_millis(200);
    config.connection.idle_timeout = Duration::from_millis(200);
    config.connection.write_idle_timeout = Duration::ZERO;
    let server = start(config).await;

    let mut stream = TcpStream::connect(server.local_addr()).await.unwrap();
    let mut buffer = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
        .await
        .expect("connection should be closed")
        .expect("read");
    assert_eq!(read, 0, "server should close idle connections");

    server.shutdown().await.unwrap();
}
