//! End-to-end tests: client library and CLI binary against a real server.

use std::time::Duration;

use bytes::Bytes;
use rbcs_api::CacheValueMetadata;
use rbcs_client::Client;
use rbcs_common::bytesize::ByteSize;
use rbcs_common::config::{
    AnonymousUserConfig, AuthenticationConfig, BindConfig, CacheConfig, ClientAuthenticationConfig,
    ClientCertificateAuthConfig, ClientConfig, ClientConnectionConfig, ClientProfileConfig,
    ClientTlsAuthConfig, ClientTrustStoreConfig, ConnectionConfig, GroupConfig,
    InMemoryCacheConfig, QuotaConfig, RateLimiterConfig, RetryPolicyConfig, ServerConfig,
    TlsConfig, UserConfig, X500NameExtractorConfig,
};
use rbcs_common::password::hash_password;
use rbcs_server::{Server, ServerHandle};

fn memory_cache() -> CacheConfig {
    CacheConfig::InMemory(InMemoryCacheConfig {
        max_age: Duration::from_secs(3600),
        digest: None,
        enable_compression: true,
        compression_level: -1,
        max_size: ByteSize(1 << 20),
    })
}

fn server_config(cache: CacheConfig) -> ServerConfig {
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

fn profile(address: std::net::SocketAddr) -> ClientProfileConfig {
    ClientProfileConfig {
        base_url: format!("http://{address}/"),
        max_connections: 8,
        connection_timeout: Some(Duration::from_secs(5)),
        enable_compression: true,
        authentication: ClientAuthenticationConfig::None,
        connection: ClientConnectionConfig::default(),
        retry_policy: None,
        tls_trust_store: None,
    }
}

#[tokio::test]
async fn client_put_get_and_health() {
    let server = start(server_config(memory_cache())).await;
    let client = Client::new(&profile(server.local_addr())).unwrap();

    let payload = b"client payload".to_vec();
    let metadata = CacheValueMetadata::new(
        Some("attachment; filename=\"file.bin\"".to_string()),
        Some("application/octet-stream".to_string()),
    );
    client
        .put("some/key", Bytes::from(payload.clone()), &metadata)
        .await
        .unwrap();

    let fetched = client.get("some/key").await.unwrap().unwrap();
    assert_eq!(fetched.as_ref(), payload.as_slice());
    assert!(client.get("missing").await.unwrap().is_none());

    let nonce = b"health-nonce".to_vec();
    let response = client.health_check(&nonce).await.unwrap();
    assert!(
        response.ends_with(&nonce),
        "trace response must echo the body"
    );

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn client_basic_authentication() {
    let mut config = server_config(memory_cache());
    config.authentication = AuthenticationConfig::Basic;
    config.users = vec![UserConfig {
        name: "bob".to_string(),
        password: Some(hash_password("secret").unwrap()),
        quota: None,
    }];
    config.anonymous = Some(AnonymousUserConfig::default());
    config.groups = vec![
        GroupConfig {
            name: "readers".to_string(),
            roles: vec![rbcs_api::Role::Reader],
            users: vec!["anonymous".to_string()],
            user_quota: None,
            group_quota: None,
        },
        GroupConfig {
            name: "writers".to_string(),
            roles: vec![rbcs_api::Role::Reader, rbcs_api::Role::Writer],
            users: vec!["bob".to_string()],
            user_quota: None,
            group_quota: None,
        },
    ];
    let server = start(config).await;

    let mut profile = profile(server.local_addr());
    profile.authentication =
        ClientAuthenticationConfig::Basic(rbcs_common::config::ClientBasicAuthConfig {
            user: "bob".to_string(),
            password: "secret".to_string(),
        });
    let client = Client::new(&profile).unwrap();
    client
        .put(
            "key",
            Bytes::from_static(b"value"),
            &CacheValueMetadata::default(),
        )
        .await
        .unwrap();
    let value = client.get("key").await.unwrap().unwrap();
    assert_eq!(value, Bytes::from_static(b"value"));

    // Wrong password must fail.
    let mut bad_profile = profile.clone();
    bad_profile.authentication =
        ClientAuthenticationConfig::Basic(rbcs_common::config::ClientBasicAuthConfig {
            user: "bob".to_string(),
            password: "wrong".to_string(),
        });
    let bad_client = Client::new(&bad_profile).unwrap();
    assert!(bad_client.get("key").await.is_err());

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn client_tls_with_client_certificate() {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};

    let directory =
        std::env::temp_dir().join(format!("rbcs-tls-client-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = |name: &str| directory.join(name);

    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // Distinct names matter: OpenSSL treats a certificate whose issuer has
    // the same name as its subject, and which carries no key identifier, as
    // self-signed and refuses it.
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "rbcs-ca");
    let ca_key = KeyPair::generate().unwrap();
    let ca = ca_params.clone().self_signed(&ca_key).unwrap();
    // A CA that did not issue the server certificate.
    let other_ca = ca_params
        .self_signed(&KeyPair::generate().unwrap())
        .unwrap();

    let server_key = KeyPair::generate().unwrap();
    let server_params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
    let server_certificate = server_params.signed_by(&server_key, &ca, &ca_key).unwrap();

    let mut client_params = CertificateParams::new(Vec::new()).unwrap();
    client_params
        .distinguished_name
        .push(DnType::CommonName, "rbcs-client");
    let client_key = KeyPair::generate().unwrap();
    let client_certificate = client_params.signed_by(&client_key, &ca, &ca_key).unwrap();

    std::fs::write(path("ca.pem"), ca.pem()).unwrap();
    std::fs::write(path("other-ca.pem"), other_ca.pem()).unwrap();
    std::fs::write(path("server.pem"), server_certificate.pem()).unwrap();
    std::fs::write(path("server.key"), server_key.serialize_pem()).unwrap();
    std::fs::write(path("client.pem"), client_certificate.pem()).unwrap();
    std::fs::write(path("client.key"), client_key.serialize_pem()).unwrap();

    let mut config = server_config(memory_cache());
    config.tls = Some(TlsConfig {
        cert_file: path("server.pem"),
        key_file: path("server.key"),
        client_ca_file: Some(path("ca.pem")),
        require_client_certificate: true,
    });
    config.authentication = AuthenticationConfig::ClientCertificate(ClientCertificateAuthConfig {
        user_extractor: Some(X500NameExtractorConfig {
            attribute_name: "CN".to_string(),
            pattern: "(.*)".to_string(),
        }),
        group_extractor: None,
    });
    config.users = vec![UserConfig {
        name: "rbcs-client".to_string(),
        password: None,
        quota: None,
    }];
    config.groups = vec![GroupConfig {
        name: "writers".to_string(),
        roles: vec![rbcs_api::Role::Reader, rbcs_api::Role::Writer],
        users: vec!["rbcs-client".to_string()],
        user_quota: None,
        group_quota: None,
    }];
    let server = start(config).await;

    let mut profile = profile(server.local_addr());
    profile.base_url = format!("https://{}/", server.local_addr());
    profile.authentication = ClientAuthenticationConfig::TlsClient(ClientTlsAuthConfig {
        cert_file: path("client.pem"),
        key_file: path("client.key"),
    });
    let trust_store = |file: &str, verify: bool| {
        Some(ClientTrustStoreConfig {
            file: path(file),
            verify_server_certificate: verify,
        })
    };

    // The client certificate authenticates, and only the configured CA is
    // trusted.
    let mut trusted = profile.clone();
    trusted.tls_trust_store = trust_store("ca.pem", true);
    let client = Client::new(&trusted).unwrap();
    client
        .put(
            "key",
            Bytes::from_static(b"value"),
            &CacheValueMetadata::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        client.get("key").await.unwrap().unwrap(),
        Bytes::from_static(b"value")
    );

    // A CA that did not issue the server certificate is refused.
    let mut untrusted = profile.clone();
    untrusted.tls_trust_store = trust_store("other-ca.pem", true);
    assert!(Client::new(&untrusted).unwrap().get("key").await.is_err());

    // Unless verification is switched off.
    let mut unverified = profile;
    unverified.tls_trust_store = trust_store("other-ca.pem", false);
    let client = Client::new(&unverified).unwrap();
    assert_eq!(
        client.get("key").await.unwrap().unwrap(),
        Bytes::from_static(b"value")
    );

    server.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn client_retries_throttled_requests() {
    let mut config = server_config(memory_cache());
    config.anonymous = Some(AnonymousUserConfig {
        quota: Some(QuotaConfig {
            calls: 1,
            period: Duration::from_millis(20),
            max_available_calls: Some(1),
            initial_available_calls: Some(0),
        }),
    });
    let server = start(config).await;

    let mut profile = profile(server.local_addr());
    profile.retry_policy = Some(RetryPolicyConfig {
        max_attempts: 5,
        initial_delay: Duration::from_millis(100),
        exp: 2.0,
    });
    let client = Client::new(&profile).unwrap();
    // The first attempt is throttled (no tokens available) and the request
    // succeeds after the quota refills.
    let value = client.get("missing").await.unwrap();
    assert!(value.is_none());

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn cli_binary_end_to_end() {
    let server = start(server_config(memory_cache())).await;
    let address = server.local_addr();
    let directory =
        std::env::temp_dir().join(format!("rbcs-cli-test-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&directory).unwrap();

    let client_config = ClientConfig {
        profiles: [("local".to_string(), profile(address))]
            .into_iter()
            .collect(),
    };
    let config_file = directory.join("rbcs-client.toml");
    std::fs::write(&config_file, client_config.to_toml_string().unwrap()).unwrap();
    let value_file = directory.join("value.bin");
    std::fs::write(&value_file, b"cli payload").unwrap();
    let output_file = directory.join("output.bin");
    let binary = env!("CARGO_BIN_EXE_rbcs");

    // `client` without a subcommand lists profiles.
    let output = tokio::process::Command::new(binary)
        .args(["client", "-c"])
        .arg(&config_file)
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("local"), "{stdout}");

    // PUT then GET.
    let output = tokio::process::Command::new(binary)
        .args(["client", "-c"])
        .arg(&config_file)
        .args(["-p", "local", "put", "-k", "cli/key", "-v"])
        .arg(&value_file)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "put failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = tokio::process::Command::new(binary)
        .args(["client", "-c"])
        .arg(&config_file)
        .args(["-p", "local", "get", "-k", "cli/key", "-v"])
        .arg(&output_file)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "get failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read(&output_file).unwrap(), b"cli payload");

    // Health check.
    let output = tokio::process::Command::new(binary)
        .args(["client", "-c"])
        .arg(&config_file)
        .args(["-p", "local", "health"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "health failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    server.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn cli_reports_build_version() {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_rbcs"))
        .arg("--version")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "version failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let version = env!("RBCS_VERSION");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(version),
        "unexpected version output: {stdout}"
    );
}

#[tokio::test]
async fn cli_server_bootstraps_default_configuration_and_shuts_down() {
    let directory =
        std::env::temp_dir().join(format!("rbcs-cli-server-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&directory).unwrap();
    let config_file = directory.join("rbcs-server.toml");
    // A minimal configuration on an ephemeral port.
    std::fs::write(
        &config_file,
        r#"
[bind]
host = "127.0.0.1"
port = 0

[cache]
type = "in-memory"
"#,
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_rbcs");
    let output = tokio::process::Command::new(binary)
        .args(["server", "-c"])
        .arg(&config_file)
        .args(["-t", "300ms"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "server failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&directory);
}
