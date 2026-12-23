//! Integration tests for authentication, TLS, throttling and connection
//! handling.

use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use openssl::pkey::{PKey, PKeyRef, Private};
use openssl::ssl::{Ssl, SslConnector, SslMethod};
use openssl::x509::{X509, X509Ref};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_openssl::SslStream;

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
        authentication: Vec::new(),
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
    group_with_paths(name, roles, users, &[])
}

fn group_with_paths(
    name: &str,
    roles: &[rbcs_api::Role],
    users: &[&str],
    paths: &[&str],
) -> GroupConfig {
    GroupConfig {
        name: name.to_string(),
        roles: roles.to_vec(),
        users: users.iter().map(|user| user.to_string()).collect(),
        paths: paths.iter().map(|path| path.to_string()).collect(),
        user_quota: None,
        group_quota: None,
    }
}

#[tokio::test]
async fn basic_authentication_and_roles() {
    let mut config = base_config(memory_cache());
    config.authentication = vec![AuthenticationConfig::Basic];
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

    // The healthcheck user runs the health check, a GET without a key.
    let authorization = basic("health", "health-password");
    for method in [Method::GET, Method::HEAD] {
        let response = request(
            address,
            method,
            "/",
            Bytes::new(),
            &[(AUTHORIZATION.as_str(), authorization.as_str())],
        )
        .await;
        assert_eq!(response.status, StatusCode::OK);
        assert!(response.body.is_empty());
    }

    // Neither readers nor anonymous users may run the health check.
    let authorization = basic("reader", "reader-password");
    let response = request(
        address,
        Method::GET,
        "/",
        Bytes::new(),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = request(address, Method::GET, "/", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Unsupported methods are rejected before credentials are checked.
    let authorization = basic("health", "health-password");
    let response = request(
        address,
        Method::TRACE,
        "/",
        Bytes::new(),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);
    let response = request(address, Method::TRACE, "/", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);

    // ... but the healthcheck user cannot write or read cache keys.
    let authorization = basic("health", "health-password");
    let response = request(
        address,
        Method::GET,
        "/key",
        Bytes::new(),
        &[(AUTHORIZATION.as_str(), authorization.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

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

    let response = request(
        address,
        Method::HEAD,
        "/key",
        Bytes::new(),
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
    server_cert_file: std::path::PathBuf,
    server_key_file: std::path::PathBuf,
    /// The generated CA followed by the SHA3-512 fixture CA.
    client_ca_file: std::path::PathBuf,
    client_cert: X509,
    client_key: PKey<Private>,
}

/// A P-521 client identity whose certificate is signed with
/// `ecdsa_with_SHA3-512`, which rcgen cannot produce. It was created with
/// OpenSSL from two P-521 keys: a self-signed CA, and a client certificate
/// issued with `openssl x509 -req -sha3-512`.
const SHA3_512_CA_PEM: &str = include_str!("fixtures/p521-sha3-512/ca.pem");
const SHA3_512_CLIENT_CERT_PEM: &str = include_str!("fixtures/p521-sha3-512/client.pem");
const SHA3_512_CLIENT_KEY_PEM: &str = include_str!("fixtures/p521-sha3-512/client.key");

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
        .signed_by(&client_key, &ca_certificate, &ca_key)
        .unwrap();

    let server_cert_file = directory.join("server.pem");
    let server_key_file = directory.join("server.key");
    let client_ca_file = directory.join("ca.pem");
    std::fs::write(&server_cert_file, server_certificate.pem()).unwrap();
    std::fs::write(&server_key_file, server_key.serialize_pem()).unwrap();
    std::fs::write(
        &client_ca_file,
        format!("{}{SHA3_512_CA_PEM}", ca_certificate.pem()),
    )
    .unwrap();

    TestCertificates {
        directory,
        server_cert_file,
        server_key_file,
        client_ca_file,
        client_cert: X509::from_pem(client_certificate.pem().as_bytes()).unwrap(),
        client_key: PKey::private_key_from_pem(client_key.serialize_pem().as_bytes()).unwrap(),
    }
}

fn sha3_512_identity() -> (X509, PKey<Private>) {
    (
        X509::from_pem(SHA3_512_CLIENT_CERT_PEM.as_bytes()).unwrap(),
        PKey::private_key_from_pem(SHA3_512_CLIENT_KEY_PEM.as_bytes()).unwrap(),
    )
}

/// An identity issued by a CA the server does not trust.
fn untrusted_identity() -> (X509, PKey<Private>) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};

    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec!["rbcs-client".to_string()]).unwrap();
    let certificate = params.signed_by(&key, &ca, &ca_key).unwrap();
    (
        X509::from_pem(certificate.pem().as_bytes()).unwrap(),
        PKey::private_key_from_pem(key.serialize_pem().as_bytes()).unwrap(),
    )
}

/// A client context that trusts the test CAs and optionally presents an
/// identity.
fn client_connector(
    certificates: &TestCertificates,
    identity: Option<(&X509Ref, &PKeyRef<Private>)>,
) -> SslConnector {
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_ca_file(&certificates.client_ca_file).unwrap();
    if let Some((certificate, key)) = identity {
        builder.set_certificate(certificate).unwrap();
        builder.set_private_key(key).unwrap();
        builder.check_private_key().unwrap();
    }
    builder.build()
}

/// A client connection setup that trusts the test CAs and optionally presents
/// an identity.
fn client_ssl(
    certificates: &TestCertificates,
    identity: Option<(&X509Ref, &PKeyRef<Private>)>,
) -> Ssl {
    client_connector(certificates, identity)
        .configure()
        .unwrap()
        .into_ssl("localhost")
        .unwrap()
}

async fn tls_request(
    address: SocketAddr,
    ssl: Ssl,
    method: Method,
    path: &str,
    body: impl Into<Bytes>,
) -> TestResponse {
    tls_request_with_headers(address, ssl, method, path, body, &[]).await
}

async fn tls_request_with_headers(
    address: SocketAddr,
    ssl: Ssl,
    method: Method,
    path: &str,
    body: impl Into<Bytes>,
    headers: &[(&str, &str)],
) -> TestResponse {
    let stream = TcpStream::connect(address).await.expect("connect");
    let mut tls = SslStream::new(ssl, stream).expect("TLS setup");
    Pin::new(&mut tls).connect().await.expect("TLS handshake");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    send(&mut sender, method, path, body, headers).await
}

/// Sends one bare request over TLS and returns how many response bytes
/// arrived, or zero when the connection fails at any point.
async fn tls_exchange(
    address: SocketAddr,
    ssl: Ssl,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    tls_send_raw(
        address,
        ssl,
        b"GET /key HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .await
}

async fn tls_send_raw(
    address: SocketAddr,
    ssl: Ssl,
    request: &[u8],
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let stream = TcpStream::connect(address).await?;
    let mut tls = SslStream::new(ssl, stream)?;
    Pin::new(&mut tls).connect().await?;
    tls.write_all(request).await?;
    let mut response = [0u8; 1];
    Ok(tls.read(&mut response).await?)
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
    config.authentication = vec![AuthenticationConfig::ClientCertificate(
        ClientCertificateAuthConfig {
            user_extractor: Some(X500NameExtractorConfig {
                attribute_name: "CN".to_string(),
                pattern: "(.*)".to_string(),
            }),
            group_extractor: Some(X500NameExtractorConfig {
                attribute_name: "O".to_string(),
                pattern: "(.*)".to_string(),
            }),
        },
    )];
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
    let anonymous = client_ssl(&certificates, None);
    let response = tls_request(
        address,
        anonymous,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // With the client certificate the writer role is granted.
    let authenticated = client_ssl(
        &certificates,
        Some((&certificates.client_cert, &certificates.client_key)),
    );
    let response = tls_request(
        address,
        authenticated,
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // The same holds for a P-521 key whose certificate is signed with
    // SHA3-512.
    let (cert, key) = sha3_512_identity();
    let response = tls_request(
        address,
        client_ssl(&certificates, Some((&cert, &key))),
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // The same exchange succeeds with a trusted certificate, which keeps the
    // next assertion honest.
    let trusted = client_ssl(
        &certificates,
        Some((&certificates.client_cert, &certificates.client_key)),
    );
    assert!(tls_exchange(address, trusted).await.unwrap() > 0);

    // A certificate issued by a CA the server does not trust is refused. In
    // TLS 1.3 that verdict reaches the client only after its own side of the
    // handshake finished, so it shows as the absence of any response.
    let (cert, key) = untrusted_identity();
    let received = tls_exchange(address, client_ssl(&certificates, Some((&cert, &key))))
        .await
        .unwrap_or(0);
    assert_eq!(received, 0, "the server answered an untrusted certificate");

    server.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&certificates.directory);
}

fn client_certificate_mechanism() -> AuthenticationConfig {
    AuthenticationConfig::ClientCertificate(ClientCertificateAuthConfig {
        user_extractor: Some(X500NameExtractorConfig {
            attribute_name: "CN".to_string(),
            pattern: "(.*)".to_string(),
        }),
        group_extractor: None,
    })
}

/// A configuration with TLS client certificates and basic authentication:
/// `rbcs-client` is a reader identified by its certificate, `basic-user` is a
/// writer identified by its password.
fn composed_config(
    certificates: &TestCertificates,
    authentication: Vec<AuthenticationConfig>,
) -> ServerConfig {
    let mut config = base_config(memory_cache());
    config.tls = Some(TlsConfig {
        cert_file: certificates.server_cert_file.clone(),
        key_file: certificates.server_key_file.clone(),
        client_ca_file: Some(certificates.client_ca_file.clone()),
        require_client_certificate: false,
    });
    config.authentication = authentication;
    config.users = vec![
        user("basic-user", "basic-password"),
        UserConfig {
            name: "rbcs-client".to_string(),
            password: None,
            quota: None,
        },
    ];
    config.groups = vec![
        group(
            "writers",
            &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
            &["basic-user"],
        ),
        group("readers", &[rbcs_api::Role::Reader], &["rbcs-client"]),
    ];
    config
}

#[tokio::test]
async fn composed_authentication_tries_mechanisms_in_order() {
    let certificates = generate_certificates();
    let authorization = basic("basic-user", "basic-password");
    let auth_header = [(AUTHORIZATION.as_str(), authorization.as_str())];

    // Client certificate first, basic authentication second.
    let config = composed_config(
        &certificates,
        vec![client_certificate_mechanism(), AuthenticationConfig::Basic],
    );
    let server = start(config).await;
    let address = server.local_addr();

    // Without a client certificate the request falls through to basic auth.
    let response = tls_request_with_headers(
        address,
        client_ssl(&certificates, None),
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &auth_header,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // With neither credential the request stays anonymous.
    let response = tls_request(
        address,
        client_ssl(&certificates, None),
        Method::GET,
        "/key",
        Bytes::new(),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // A valid certificate takes precedence over the Authorization header:
    // the certificate user may only read, while basic auth may write.
    let response = tls_request_with_headers(
        address,
        client_ssl(
            &certificates,
            Some((&certificates.client_cert, &certificates.client_key)),
        ),
        Method::PUT,
        "/other",
        Bytes::from_static(b"value"),
        &auth_header,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Without the header the certificate authenticates the request.
    let response = tls_request(
        address,
        client_ssl(
            &certificates,
            Some((&certificates.client_cert, &certificates.client_key)),
        ),
        Method::GET,
        "/key",
        Bytes::new(),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body, Bytes::from_static(b"value"));

    // A certificate the server does not trust is still refused, even when
    // valid basic credentials accompany it.
    let (cert, key) = untrusted_identity();
    let request =
        format!("GET /key HTTP/1.1\r\nHost: localhost\r\nAuthorization: {authorization}\r\n\r\n");
    let received = tls_send_raw(
        address,
        client_ssl(&certificates, Some((&cert, &key))),
        request.as_bytes(),
    )
    .await
    .unwrap_or(0);
    assert_eq!(received, 0, "an untrusted certificate was accepted");

    server.shutdown().await.unwrap();

    // Basic authentication first, client certificate second.
    let config = composed_config(
        &certificates,
        vec![AuthenticationConfig::Basic, client_certificate_mechanism()],
    );
    let server = start(config).await;
    let address = server.local_addr();

    // With both credentials present, basic authentication takes precedence.
    let response = tls_request_with_headers(
        address,
        client_ssl(
            &certificates,
            Some((&certificates.client_cert, &certificates.client_key)),
        ),
        Method::PUT,
        "/key",
        Bytes::from_static(b"value"),
        &auth_header,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // Without the header the certificate authenticates the request.
    let response = tls_request(
        address,
        client_ssl(
            &certificates,
            Some((&certificates.client_cert, &certificates.client_key)),
        ),
        Method::GET,
        "/key",
        Bytes::new(),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);

    // Invalid basic credentials are rejected without falling back to the
    // certificate.
    let wrong = basic("basic-user", "wrong-password");
    let response = tls_request_with_headers(
        address,
        client_ssl(
            &certificates,
            Some((&certificates.client_cert, &certificates.client_key)),
        ),
        Method::GET,
        "/key",
        Bytes::new(),
        &[(AUTHORIZATION.as_str(), wrong.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    server.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&certificates.directory);
}

#[tokio::test]
async fn tls_session_resumption_with_client_certificate() {
    let certificates = generate_certificates();
    let mut config = base_config(memory_cache());
    config.tls = Some(TlsConfig {
        cert_file: certificates.server_cert_file.clone(),
        key_file: certificates.server_key_file.clone(),
        client_ca_file: Some(certificates.client_ca_file.clone()),
        require_client_certificate: true,
    });
    let server = start(config).await;
    let address = server.local_addr();

    let connector = client_connector(
        &certificates,
        Some((&certificates.client_cert, &certificates.client_key)),
    );

    let first_ssl = connector
        .configure()
        .unwrap()
        .into_ssl("localhost")
        .unwrap();
    let mut first = SslStream::new(first_ssl, TcpStream::connect(address).await.unwrap()).unwrap();
    Pin::new(&mut first)
        .connect()
        .await
        .expect("initial TLS handshake");
    first
        .write_all(b"GET /key HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    let _ = first.read_to_end(&mut response).await;
    let session = first.ssl().session().expect("client session").to_owned();
    let _ = first.shutdown().await;
    drop(first);

    let mut second_ssl = connector
        .configure()
        .unwrap()
        .into_ssl("localhost")
        .unwrap();
    // SAFETY: the session was created by this `SslContext`.
    unsafe { second_ssl.set_session(&session).unwrap() };
    let mut second =
        SslStream::new(second_ssl, TcpStream::connect(address).await.unwrap()).unwrap();
    Pin::new(&mut second)
        .connect()
        .await
        .expect("TLS handshake with resumed session");
    assert!(
        second.ssl().session_reused(),
        "the server did not resume the client session"
    );

    server.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&certificates.directory);
}

#[tokio::test]
async fn forwarded_client_certificate_authentication() {
    let mut config = base_config(memory_cache());
    config.bind.trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()];
    config.authentication = vec![AuthenticationConfig::ForwardedClientCertificate(
        ForwardedClientCertificateAuthConfig {
            header_name: "X-Client-Cert-Subject-DN".to_string(),
            user_extractor: Some(X500NameExtractorConfig {
                attribute_name: "CN".to_string(),
                pattern: "(.*)".to_string(),
            }),
            group_extractor: Some(X500NameExtractorConfig {
                attribute_name: "O".to_string(),
                pattern: "(.*)".to_string(),
            }),
        },
    )];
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
    config.authentication = vec![AuthenticationConfig::ForwardedClientCertificate(
        ForwardedClientCertificateAuthConfig {
            header_name: "X-Client-Cert-Subject-DN".to_string(),
            user_extractor: Some(X500NameExtractorConfig {
                attribute_name: "CN".to_string(),
                pattern: "(.*)".to_string(),
            }),
            group_extractor: None,
        },
    )];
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
async fn group_paths_restrict_keys() {
    let mut config = base_config(memory_cache());
    config.authentication = vec![AuthenticationConfig::Basic];
    config.users = vec![
        user("alice", "alice-password"),
        user("bob", "bob-password"),
        user("carol", "carol-password"),
        user("multi", "multi-password"),
        user("mixed", "mixed-password"),
        user("probe", "probe-password"),
    ];
    config.groups = vec![
        group_with_paths(
            "team-a",
            &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
            &["alice", "multi", "mixed"],
            &["/team-a/"],
        ),
        group_with_paths(
            "team-b",
            &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
            &["multi"],
            &["/team-b/"],
        ),
        group_with_paths(
            "unrestricted",
            &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
            &["bob", "mixed"],
            &[],
        ),
        group_with_paths(
            "root",
            &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
            &["carol"],
            &["/"],
        ),
        group_with_paths(
            "health",
            &[rbcs_api::Role::Healthcheck],
            &["probe"],
            &["/team-a/"],
        ),
    ];
    let server = start(config).await;
    let address = server.local_addr();

    let alice = basic("alice", "alice-password");
    let alice_headers = [(AUTHORIZATION.as_str(), alice.as_str())];

    let response = request(
        address,
        Method::PUT,
        "/team-a/key",
        Bytes::from_static(b"value"),
        &alice_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    let response = request(
        address,
        Method::GET,
        "/team-a/key",
        Bytes::new(),
        &alice_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body, Bytes::from_static(b"value"));

    // Keys outside the group's paths are forbidden.
    for method in [Method::GET, Method::HEAD, Method::PUT] {
        let response = request(address, method, "/team-b/key", Bytes::new(), &alice_headers).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
    }
    let response = request(
        address,
        Method::GET,
        "/team-ab/key",
        Bytes::new(),
        &alice_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // Paths are checked after the same normalization used for the key.
    let response = request(
        address,
        Method::GET,
        "/team-b/../team-a/key",
        Bytes::new(),
        &alice_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = request(
        address,
        Method::GET,
        "/team-a/../team-b/key",
        Bytes::new(),
        &alice_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // The base path remains a health check or an empty-key miss, never a
    // stored value, and POST there is always rejected.
    let response = request(address, Method::PUT, "/", Bytes::new(), &alice_headers).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = request(address, Method::GET, "/", Bytes::new(), &alice_headers).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = request(address, Method::POST, "/", Bytes::new(), &[]).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);

    // A user with no paths may access any key.
    let bob = basic("bob", "bob-password");
    let bob_headers = [(AUTHORIZATION.as_str(), bob.as_str())];
    let response = request(
        address,
        Method::PUT,
        "/team-b/key",
        Bytes::from_static(b"bob value"),
        &bob_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    let response = request(
        address,
        Method::GET,
        "/team-b/key",
        Bytes::new(),
        &bob_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);

    // The root path grants access to every key.
    let carol = basic("carol", "carol-password");
    let carol_headers = [(AUTHORIZATION.as_str(), carol.as_str())];
    let response = request(
        address,
        Method::PUT,
        "/anything/key",
        Bytes::from_static(b"carol value"),
        &carol_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    let response = request(address, Method::POST, "/", Bytes::new(), &carol_headers).await;
    assert_eq!(response.status, StatusCode::METHOD_NOT_ALLOWED);

    // The paths of all groups of a user are combined.
    let multi = basic("multi", "multi-password");
    let multi_headers = [(AUTHORIZATION.as_str(), multi.as_str())];
    let response = request(
        address,
        Method::GET,
        "/team-a/key",
        Bytes::new(),
        &multi_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = request(
        address,
        Method::PUT,
        "/team-b/multi-key",
        Bytes::from_static(b"multi value"),
        &multi_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);

    // A group without paths does not lift another group's restriction.
    let mixed = basic("mixed", "mixed-password");
    let mixed_headers = [(AUTHORIZATION.as_str(), mixed.as_str())];
    let response = request(
        address,
        Method::GET,
        "/team-a/key",
        Bytes::new(),
        &mixed_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = request(
        address,
        Method::GET,
        "/team-b/key",
        Bytes::new(),
        &mixed_headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // The health check is exempt from path restrictions.
    let probe = basic("probe", "probe-password");
    let response = request(
        address,
        Method::GET,
        "/",
        Bytes::new(),
        &[(AUTHORIZATION.as_str(), probe.as_str())],
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(response.body.is_empty());

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn forbidden_path_still_consumes_quota() {
    let mut config = base_config(memory_cache());
    config.authentication = vec![AuthenticationConfig::Basic];
    config.users = vec![UserConfig {
        name: "limited".to_string(),
        password: Some(hash_password("limited-password").unwrap()),
        quota: Some(QuotaConfig {
            calls: 1,
            period: Duration::from_secs(3600),
            max_available_calls: Some(1),
            initial_available_calls: Some(1),
        }),
    }];
    config.groups = vec![group_with_paths(
        "team-a",
        &[rbcs_api::Role::Reader, rbcs_api::Role::Writer],
        &["limited"],
        &["/team-a/"],
    )];
    let server = start(config).await;
    let address = server.local_addr();
    let authorization = basic("limited", "limited-password");
    let headers = [(AUTHORIZATION.as_str(), authorization.as_str())];

    // The forbidden request consumes the only token before being rejected.
    let response = request(
        address,
        Method::PUT,
        "/team-b/key",
        Bytes::from_static(b"value"),
        &headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    let response = request(
        address,
        Method::PUT,
        "/team-a/key",
        Bytes::from_static(b"value"),
        &headers,
    )
    .await;
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers.contains_key("retry-after"));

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
