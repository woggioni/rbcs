//! TOML configuration schema for the RBCS server and client.
//!
//! Server configuration lives in `rbcs-server.toml`, client configuration in
//! `rbcs-client.toml`. Both files support `${env:NAME}` interpolation, see
//! [`crate::interpolate`].
//!
//! The schema is strict: unknown fields, unknown roles and references to
//! undefined users are reported as errors instead of being silently ignored.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ipnet::IpNet;
use serde::{Deserialize, Serialize};

use rbcs_api::Role;

use crate::bytesize::ByteSize;
use crate::error::ConfigError;
use crate::{digest, interpolate};

/// Name used to reference the anonymous user in group membership lists.
pub const ANONYMOUS_USER: &str = "anonymous";

// ---------------------------------------------------------------------------
// Server configuration
// ---------------------------------------------------------------------------

/// Configuration of the RBCS server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ServerConfig {
    /// URI path prefix under which the cache is served.
    ///
    /// When set to `cache`, requests are sent to `http://host/cache/KEY`.
    /// An empty value or `/` means that the cache is served at the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub bind: BindConfig,
    #[serde(default)]
    pub connection: ConnectionConfig,
    #[serde(default)]
    pub rate_limiter: RateLimiterConfig,
    /// Cache storage backend.
    pub cache: CacheConfig,
    /// TLS settings; when absent the server speaks plain HTTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsConfig>,
    /// Authentication mechanisms used to assign users and groups to clients,
    /// tried in the order they are listed.
    #[serde(default)]
    pub authentication: Vec<AuthenticationConfig>,
    /// Registered users.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<UserConfig>,
    /// Anonymous user definition; allows unauthenticated access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anonymous: Option<AnonymousUserConfig>,
    /// User groups and their roles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupConfig>,
}

impl ServerConfig {
    /// Parses and validates a server configuration from a TOML string.
    ///
    /// Environment interpolation (`${env:...}`) is applied to the raw text
    /// before TOML parsing, so it can be used for any value:
    ///
    /// ```toml
    /// port = ${env:RBCS_PORT}
    /// path = "${env:RBCS_CACHE_DIR}/rbcs"
    /// ```
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let rendered = interpolate::render_toml(input)?;
        let value: toml::Value = toml::from_str(&rendered)?;
        let config: ServerConfig = value.try_into().map_err(ConfigError::Parse)?;
        config.validate()?;
        Ok(config)
    }

    /// Loads and validates a server configuration file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&contents)
    }

    /// Serializes the configuration back to TOML.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError::Other(e.to_string()))
    }

    /// Cache path prefix, normalized: absent, empty or `/` means "no prefix".
    pub fn normalized_path(&self) -> Option<&str> {
        self.path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty() && *path != "/")
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if let Some(path) = &self.path {
            let trimmed = path.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('/') {
                return Err(ConfigError::Validation(format!(
                    "server path '{trimmed}' must start with '/'"
                )));
            }
        }

        self.cache.validate()?;

        let mut user_names: HashSet<&str> = HashSet::new();
        for user in &self.users {
            if user.name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "user names must not be empty".to_string(),
                ));
            }
            if user.name == ANONYMOUS_USER {
                return Err(ConfigError::Validation(
                    "the user name 'anonymous' is reserved, use the [anonymous] section instead"
                        .to_string(),
                ));
            }
            if !user_names.insert(&user.name) {
                return Err(ConfigError::Validation(format!(
                    "duplicate user '{}'",
                    user.name
                )));
            }
            if let Some(quota) = &user.quota {
                quota.validate(&format!("user '{}'", user.name))?;
            }
        }

        let mut group_names: HashSet<&str> = HashSet::new();
        for group in &self.groups {
            if group.name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "group names must not be empty".to_string(),
                ));
            }
            if !group_names.insert(&group.name) {
                return Err(ConfigError::Validation(format!(
                    "duplicate group '{}'",
                    group.name
                )));
            }
            for reference in &group.users {
                if reference == ANONYMOUS_USER {
                    if self.anonymous.is_none() {
                        return Err(ConfigError::Validation(format!(
                            "group '{}' references the anonymous user but there is no [anonymous] section",
                            group.name
                        )));
                    }
                } else if !user_names.contains(reference.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "group '{}' references undefined user '{}'",
                        group.name, reference
                    )));
                }
            }
            for path in &group.paths {
                if !path.ends_with('/') {
                    return Err(ConfigError::Validation(format!(
                        "path '{path}' of group '{}' must end with '/'",
                        group.name
                    )));
                }
            }
            if let Some(quota) = &group.user_quota {
                quota.validate(&format!("per-user quota of group '{}'", group.name))?;
            }
            if let Some(quota) = &group.group_quota {
                quota.validate(&format!("group quota of group '{}'", group.name))?;
            }
        }

        if let Some(anonymous) = &self.anonymous
            && let Some(quota) = &anonymous.quota
        {
            quota.validate("anonymous user")?;
        }

        let mut basic = false;
        for authentication in &self.authentication {
            match authentication {
                AuthenticationConfig::Basic => basic = true,
                AuthenticationConfig::ClientCertificate(extractors) => {
                    let tls = self.tls.as_ref().ok_or_else(|| {
                        ConfigError::Validation(
                            "client-certificate authentication requires a [tls] section"
                                .to_string(),
                        )
                    })?;
                    if tls.client_ca_file.is_none() {
                        return Err(ConfigError::Validation(
                            "client-certificate authentication requires 'client-ca-file' in the [tls] section"
                                .to_string(),
                        ));
                    }
                    extractors
                        .user_extractor
                        .as_ref()
                        .map(|e| e.validate("user-extractor"))
                        .transpose()?;
                    extractors
                        .group_extractor
                        .as_ref()
                        .map(|e| e.validate("group-extractor"))
                        .transpose()?;
                }
                AuthenticationConfig::ForwardedClientCertificate(forwarded) => {
                    if self.bind.trusted_proxies.is_empty() {
                        return Err(ConfigError::Validation(
                            "forwarded-client-certificate authentication requires 'trusted-proxies' in the [bind] section"
                                .to_string(),
                        ));
                    }
                    forwarded
                        .user_extractor
                        .as_ref()
                        .map(|e| e.validate("user-extractor"))
                        .transpose()?;
                    forwarded
                        .group_extractor
                        .as_ref()
                        .map(|e| e.validate("group-extractor"))
                        .transpose()?;
                }
            }
        }
        // Only basic authentication is left, so every user is expected to be
        // able to log in with a password. With other mechanisms a user may
        // be identified by a certificate alone.
        if basic
            && self.authentication.len() == 1
            && let Some(user) = self.users.iter().find(|user| user.password.is_none())
        {
            return Err(ConfigError::Validation(format!(
                "user '{}' has no password but basic authentication is enabled",
                user.name
            )));
        }

        if let Some(tls) = &self.tls
            && (tls.cert_file.as_os_str().is_empty() || tls.key_file.as_os_str().is_empty())
        {
            return Err(ConfigError::Validation(
                "the [tls] section requires both 'cert-file' and 'key-file'".to_string(),
            ));
        }

        Ok(())
    }
}

/// Server socket configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct BindConfig {
    #[serde(default = "defaults::host")]
    pub host: String,
    #[serde(default = "defaults::port")]
    pub port: u16,
    #[serde(default = "defaults::backlog")]
    pub backlog: u32,
    /// Enables HAProxy proxy-protocol support.
    #[serde(default)]
    pub proxy_protocol: bool,
    /// CIDR ranges of trusted proxies; an empty list trusts every proxy when
    /// proxy-protocol is enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_proxies: Vec<IpNet>,
}

impl Default for BindConfig {
    fn default() -> Self {
        Self {
            host: defaults::host(),
            port: defaults::port(),
            backlog: defaults::backlog(),
            proxy_protocol: false,
            trusted_proxies: Vec::new(),
        }
    }
}

/// Connection handling settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ConnectionConfig {
    /// Closes the connection when neither a read nor a write happened for
    /// this amount of time.
    #[serde(default = "defaults::idle_timeout", with = "humantime_serde")]
    pub idle_timeout: Duration,
    /// Closes the connection when no read happened for this amount of time.
    #[serde(default = "defaults::read_idle_timeout", with = "humantime_serde")]
    pub read_idle_timeout: Duration,
    /// Closes the connection when no write happened for this amount of time.
    #[serde(default = "defaults::write_idle_timeout", with = "humantime_serde")]
    pub write_idle_timeout: Duration,
    /// Maximum accepted request body size; larger requests get a 413 response.
    #[serde(default = "defaults::max_request_size")]
    pub max_request_size: ByteSize,
    /// Maximum size of a single socket write.
    #[serde(default = "defaults::chunk_size")]
    pub chunk_size: ByteSize,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            idle_timeout: defaults::idle_timeout(),
            read_idle_timeout: defaults::read_idle_timeout(),
            write_idle_timeout: defaults::write_idle_timeout(),
            max_request_size: defaults::max_request_size(),
            chunk_size: defaults::chunk_size(),
        }
    }
}

/// Request throttling settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RateLimiterConfig {
    /// When `true` the server waits for the quota to allow a request instead
    /// of replying with `429 Too Many Requests`.
    #[serde(default)]
    pub delay_response: bool,
    /// Maximum number of queued requests when delaying responses.
    #[serde(default = "defaults::max_queued_messages")]
    pub max_queued_messages: usize,
    /// Maximum buffered bytes when delaying responses.
    #[serde(default = "defaults::message_buffer_size")]
    pub message_buffer_size: ByteSize,
}

impl Default for RateLimiterConfig {
    fn default() -> Self {
        Self {
            delay_response: false,
            max_queued_messages: defaults::max_queued_messages(),
            message_buffer_size: defaults::message_buffer_size(),
        }
    }
}

/// Cache storage backend configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum CacheConfig {
    #[serde(rename = "in-memory")]
    InMemory(InMemoryCacheConfig),
    #[serde(rename = "filesystem")]
    FileSystem(FileSystemCacheConfig),
    Redis(RedisCacheConfig),
    Memcache(MemcacheCacheConfig),
    S3(S3CacheConfig),
}

impl CacheConfig {
    /// Name of the backend as written in configuration files.
    pub fn type_name(&self) -> &'static str {
        match self {
            CacheConfig::InMemory(_) => "in-memory",
            CacheConfig::FileSystem(_) => "filesystem",
            CacheConfig::Redis(_) => "redis",
            CacheConfig::Memcache(_) => "memcache",
            CacheConfig::S3(_) => "s3",
        }
    }

    fn common(&self) -> (&Option<String>, bool, i32) {
        match self {
            CacheConfig::InMemory(c) => (&c.digest, c.enable_compression, c.compression_level),
            CacheConfig::FileSystem(c) => (&c.digest, c.enable_compression, c.compression_level),
            CacheConfig::Redis(c) => (&c.digest, c.enable_compression, c.compression_level),
            CacheConfig::Memcache(c) => (&c.digest, c.enable_compression, c.compression_level),
            CacheConfig::S3(c) => (&c.digest, c.enable_compression, c.compression_level),
        }
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let (digest_algorithm, _, compression_level) = self.common();
        if let Some(algorithm) = digest_algorithm
            && digest::canonical_algorithm(algorithm).is_none()
        {
            return Err(ConfigError::Validation(format!(
                "unsupported digest algorithm '{algorithm}' for cache backend '{}'",
                self.type_name()
            )));
        }
        if !(-1..=9).contains(&compression_level) {
            return Err(ConfigError::Validation(format!(
                "compression-level must be between -1 and 9, got {compression_level}"
            )));
        }
        match self {
            CacheConfig::InMemory(c) => {
                if c.max_size.bytes() == 0 {
                    return Err(ConfigError::Validation(
                        "in-memory cache 'max-size' must be greater than zero".to_string(),
                    ));
                }
            }
            CacheConfig::FileSystem(_) => {}
            CacheConfig::Redis(c) => {
                if c.servers.is_empty() {
                    return Err(ConfigError::Validation(
                        "redis cache requires at least one server".to_string(),
                    ));
                }
            }
            CacheConfig::Memcache(c) => {
                if c.servers.is_empty() {
                    return Err(ConfigError::Validation(
                        "memcache cache requires at least one server".to_string(),
                    ));
                }
            }
            CacheConfig::S3(c) => {
                if c.bucket.trim().is_empty() {
                    return Err(ConfigError::Validation(
                        "s3 cache 'bucket' must not be empty".to_string(),
                    ));
                }
                if c.region.trim().is_empty() {
                    return Err(ConfigError::Validation(
                        "s3 cache 'region' must not be empty".to_string(),
                    ));
                }
                if c.access_key.trim().is_empty() {
                    return Err(ConfigError::Validation(
                        "s3 cache 'access-key' must not be empty".to_string(),
                    ));
                }
                if c.secret_key.trim().is_empty() {
                    return Err(ConfigError::Validation(
                        "s3 cache 'secret-key' must not be empty".to_string(),
                    ));
                }
                if c.max_connections == 0 {
                    return Err(ConfigError::Validation(
                        "s3 cache 'max-connections' must be greater than zero".to_string(),
                    ));
                }
                if let Some(endpoint) = &c.endpoint {
                    let parsed = url::Url::parse(endpoint).map_err(|e| {
                        ConfigError::Validation(format!("invalid s3 endpoint '{endpoint}': {e}"))
                    })?;
                    if parsed.scheme() != "http" && parsed.scheme() != "https" {
                        return Err(ConfigError::Validation(format!(
                            "s3 endpoint scheme '{}' is not supported, use http or https",
                            parsed.scheme()
                        )));
                    }
                    if parsed.host_str().is_none() {
                        return Err(ConfigError::Validation(format!(
                            "s3 endpoint '{endpoint}' must include a host"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// In-memory cache backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct InMemoryCacheConfig {
    /// Entries are evicted after this amount of time.
    #[serde(default = "defaults::max_age", with = "humantime_serde")]
    pub max_age: Duration,
    /// Optional key hashing algorithm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Enables deflate compression of stored values.
    #[serde(default = "defaults::enable_compression")]
    pub enable_compression: bool,
    /// Deflate compression level between -1 and 9.
    #[serde(default = "defaults::compression_level")]
    pub compression_level: i32,
    /// Maximum total size of the cache; the oldest entries are evicted first.
    #[serde(default = "defaults::memory_cache_size")]
    pub max_size: ByteSize,
}

/// Filesystem cache backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct FileSystemCacheConfig {
    /// Root directory of the cache; defaults to the OS cache directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default = "defaults::max_age", with = "humantime_serde")]
    pub max_age: Duration,
    #[serde(
        default = "defaults::filesystem_digest",
        skip_serializing_if = "Option::is_none"
    )]
    pub digest: Option<String>,
    #[serde(default = "defaults::enable_compression")]
    pub enable_compression: bool,
    #[serde(default = "defaults::compression_level")]
    pub compression_level: i32,
}

/// Redis cache backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RedisCacheConfig {
    pub servers: Vec<RedisServerConfig>,
    #[serde(default = "defaults::max_age", with = "humantime_serde")]
    pub max_age: Duration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default = "defaults::enable_compression")]
    pub enable_compression: bool,
    #[serde(default = "defaults::compression_level")]
    pub compression_level: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
}

/// A Redis server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RedisServerConfig {
    pub host: String,
    pub port: u16,
    #[serde(default = "defaults::one")]
    pub max_connections: usize,
    #[serde(default = "defaults::connection_timeout", with = "humantime_serde")]
    pub connection_timeout: Duration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

/// Memcache cache backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct MemcacheCacheConfig {
    pub servers: Vec<MemcacheServerConfig>,
    #[serde(default = "defaults::max_age", with = "humantime_serde")]
    pub max_age: Duration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default = "defaults::enable_compression")]
    pub enable_compression: bool,
    #[serde(default = "defaults::compression_level")]
    pub compression_level: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
}

/// A memcache server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct MemcacheServerConfig {
    pub host: String,
    pub port: u16,
    #[serde(default = "defaults::one")]
    pub max_connections: usize,
    #[serde(default = "defaults::connection_timeout", with = "humantime_serde")]
    pub connection_timeout: Duration,
}

/// S3 cache backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct S3CacheConfig {
    /// Name of the bucket holding the cache entries.
    pub bucket: String,
    /// Region of the bucket.
    #[serde(default = "defaults::s3_region")]
    pub region: String,
    /// Base URL of a custom S3-compatible endpoint; leave unset for AWS S3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Access key ID.
    pub access_key: String,
    /// Secret access key.
    pub secret_key: String,
    /// Optional prefix prepended to object keys (`<key-prefix>/<key>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
    /// Optional key hashing algorithm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Entries older than this are reported missing and deleted when read.
    #[serde(default = "defaults::max_age", with = "humantime_serde")]
    pub max_age: Duration,
    /// Enables deflate compression of stored values.
    #[serde(default = "defaults::enable_compression")]
    pub enable_compression: bool,
    /// Deflate compression level between -1 and 9.
    #[serde(default = "defaults::compression_level")]
    pub compression_level: i32,
    /// Maximum number of concurrent connections to the S3 endpoint.
    #[serde(default = "defaults::s3_max_connections")]
    pub max_connections: usize,
    /// Timeout for establishing a connection to the S3 endpoint.
    #[serde(default = "defaults::connection_timeout", with = "humantime_serde")]
    pub connection_timeout: Duration,
}

/// TLS configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct TlsConfig {
    /// PEM file with the server certificate (chain).
    pub cert_file: PathBuf,
    /// PEM file with the server private key (PKCS#8 or PKCS#1).
    pub key_file: PathBuf,
    /// PEM file with the CA certificates used to verify client certificates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ca_file: Option<PathBuf>,
    /// Rejects clients that do not present a certificate.
    #[serde(default)]
    pub require_client_certificate: bool,
}

/// One authentication mechanism. The configured mechanisms are tried in the
/// order they are listed; the first one whose credentials are present and
/// valid assigns the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AuthenticationConfig {
    /// HTTP basic authentication.
    Basic,
    /// TLS client certificate authentication.
    ClientCertificate(ClientCertificateAuthConfig),
    /// Client certificate authentication based on a subject DN forwarded by a
    /// trusted reverse proxy.
    ForwardedClientCertificate(ForwardedClientCertificateAuthConfig),
}

/// TLS client certificate authentication settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClientCertificateAuthConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_extractor: Option<X500NameExtractorConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_extractor: Option<X500NameExtractorConfig>,
}

/// Forwarded client certificate authentication settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ForwardedClientCertificateAuthConfig {
    /// Name of the header carrying the subject DN. Defaults to
    /// `X-Client-Cert-Subject-DN`.
    #[serde(default = "defaults::forwarded_cert_header")]
    pub header_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_extractor: Option<X500NameExtractorConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_extractor: Option<X500NameExtractorConfig>,
}

/// Extracts a username or group name from an X.500 name attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct X500NameExtractorConfig {
    /// X.500 attribute to match, e.g. `CN` or `O`.
    pub attribute_name: String,
    /// Regular expression applied to the attribute value; the first capture
    /// group is used.
    pub pattern: String,
}

impl X500NameExtractorConfig {
    fn validate(&self, owner: &str) -> Result<(), ConfigError> {
        let regex = regex::Regex::new(&self.pattern).map_err(|e| {
            ConfigError::Validation(format!("invalid {owner} pattern '{}': {e}", self.pattern))
        })?;
        if regex.captures_len() < 2 {
            return Err(ConfigError::Validation(format!(
                "{owner} pattern '{}' must contain at least one capture group",
                self.pattern
            )));
        }
        Ok(())
    }
}

/// A registered user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct UserConfig {
    pub name: String,
    /// Salted SHA-256 password hash, required for basic authentication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<QuotaConfig>,
}

/// The anonymous user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct AnonymousUserConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<QuotaConfig>,
}

/// A group of users sharing roles and quotas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct GroupConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<Role>,
    /// Names of the member users; `anonymous` refers to the anonymous user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<String>,
    /// Cache key path prefixes members of the group may access. Each must end
    /// with `/`; an empty list does not restrict members, and `/` allows any
    /// path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Per-user quota applied to every member of the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_quota: Option<QuotaConfig>,
    /// Cumulative quota applied to the group as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_quota: Option<QuotaConfig>,
}

/// Call quota definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct QuotaConfig {
    /// Number of calls allowed per period.
    pub calls: u64,
    #[serde(with = "humantime_serde")]
    pub period: Duration,
    /// Maximum number of tokens that can be accumulated; defaults to `calls`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_available_calls: Option<u64>,
    /// Tokens available when a client is first seen; defaults to
    /// `max-available-calls`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_available_calls: Option<u64>,
}

impl QuotaConfig {
    pub fn max_available_calls(&self) -> u64 {
        self.max_available_calls.unwrap_or(self.calls)
    }

    pub fn initial_available_calls(&self) -> u64 {
        self.initial_available_calls
            .unwrap_or_else(|| self.max_available_calls())
    }

    fn validate(&self, owner: &str) -> Result<(), ConfigError> {
        if self.calls == 0 {
            return Err(ConfigError::Validation(format!(
                "quota for {owner} must allow at least one call per period"
            )));
        }
        if self.period.is_zero() {
            return Err(ConfigError::Validation(format!(
                "quota period for {owner} must be greater than zero"
            )));
        }
        if self.initial_available_calls() > self.max_available_calls() {
            return Err(ConfigError::Validation(format!(
                "quota for {owner} has initial-available-calls greater than max-available-calls"
            )));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Client configuration
// ---------------------------------------------------------------------------

/// Configuration of the RBCS command line client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClientConfig {
    /// Connection profiles, keyed by profile name.
    #[serde(default)]
    pub profiles: BTreeMap<String, ClientProfileConfig>,
}

impl ClientConfig {
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let rendered = interpolate::render_toml(input)?;
        let value: toml::Value = toml::from_str(&rendered)?;
        let config: ClientConfig = value.try_into().map_err(ConfigError::Parse)?;
        config.validate()?;
        Ok(config)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let contents = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&contents)
    }

    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError::Other(e.to_string()))
    }

    pub fn profile(&self, name: &str) -> Result<&ClientProfileConfig, ConfigError> {
        self.profiles.get(name).ok_or_else(|| {
            ConfigError::Validation(format!(
                "profile '{name}' does not exist in the client configuration (available profiles: {})",
                self.profiles.keys().cloned().collect::<Vec<_>>().join(", ")
            ))
        })
    }

    fn validate(&self) -> Result<(), ConfigError> {
        for (name, profile) in &self.profiles {
            profile
                .validate()
                .map_err(|e| ConfigError::Validation(format!("profile '{name}': {e}")))?;
        }
        Ok(())
    }
}

/// A connection profile of the RBCS client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClientProfileConfig {
    /// Base URL of the RBCS server, e.g. `https://rbcs.example.com/`.
    pub base_url: String,
    #[serde(default = "defaults::client_max_connections")]
    pub max_connections: usize,
    #[serde(
        default,
        with = "humantime_serde::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub connection_timeout: Option<Duration>,
    #[serde(default = "defaults::enable_compression")]
    pub enable_compression: bool,
    #[serde(default)]
    pub authentication: ClientAuthenticationConfig,
    #[serde(default)]
    pub connection: ClientConnectionConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_policy: Option<RetryPolicyConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_trust_store: Option<ClientTrustStoreConfig>,
}

impl ClientProfileConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        let parsed = url::Url::parse(&self.base_url)
            .map_err(|e| ConfigError::Validation(format!("invalid base-url: {e}")))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(ConfigError::Validation(format!(
                "base-url scheme '{}' is not supported, use http or https",
                parsed.scheme()
            )));
        }
        if self.max_connections == 0 {
            return Err(ConfigError::Validation(
                "max-connections must be greater than zero".to_string(),
            ));
        }
        if let Some(retry) = &self.retry_policy {
            if retry.max_attempts == 0 {
                return Err(ConfigError::Validation(
                    "retry-policy max-attempts must be greater than zero".to_string(),
                ));
            }
            if retry.exp.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
                return Err(ConfigError::Validation(
                    "retry-policy exp must be greater than zero".to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// Client connection timeouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClientConnectionConfig {
    #[serde(default = "defaults::idle_timeout", with = "humantime_serde")]
    pub idle_timeout: Duration,
    #[serde(default = "defaults::read_idle_timeout", with = "humantime_serde")]
    pub read_idle_timeout: Duration,
    #[serde(default = "defaults::write_idle_timeout", with = "humantime_serde")]
    pub write_idle_timeout: Duration,
    /// Allows sending a new request before the previous response arrived.
    #[serde(default)]
    pub request_pipelining: bool,
}

impl Default for ClientConnectionConfig {
    fn default() -> Self {
        Self {
            idle_timeout: defaults::idle_timeout(),
            read_idle_timeout: defaults::read_idle_timeout(),
            write_idle_timeout: defaults::write_idle_timeout(),
            request_pipelining: false,
        }
    }
}

/// Client authentication mechanism.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ClientAuthenticationConfig {
    #[default]
    None,
    Basic(ClientBasicAuthConfig),
    TlsClient(ClientTlsAuthConfig),
}

/// HTTP basic authentication credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClientBasicAuthConfig {
    pub user: String,
    pub password: String,
}

/// TLS client certificate credentials (PEM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClientTlsAuthConfig {
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
}

/// Retry policy with exponential backoff.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RetryPolicyConfig {
    pub max_attempts: usize,
    #[serde(default = "defaults::initial_delay", with = "humantime_serde")]
    pub initial_delay: Duration,
    #[serde(default = "defaults::exp")]
    pub exp: f64,
}

/// Trust store used when verifying the server certificate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClientTrustStoreConfig {
    /// PEM file with the trusted CA certificates.
    pub file: PathBuf,
    #[serde(default = "defaults::verify_server_certificate")]
    pub verify_server_certificate: bool,
}

// ---------------------------------------------------------------------------
// Paths and defaults
// ---------------------------------------------------------------------------

/// Returns the directory where RBCS looks for configuration files.
///
/// Uses `RBCS_CONFIGURATION_DIR` when set, otherwise the OS configuration
/// directory (`~/.config/rbcs` on Linux).
pub fn default_configuration_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("RBCS_CONFIGURATION_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    project_dirs()
        .map(|dirs| dirs.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Returns the default cache directory of the filesystem backend.
pub fn default_cache_dir() -> PathBuf {
    project_dirs()
        .map(|dirs| dirs.cache_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("rbcs"))
}

/// Resolves the server configuration path, honoring an explicit `-c` value.
pub fn server_config_path(explicit: Option<PathBuf>) -> PathBuf {
    explicit.unwrap_or_else(|| default_configuration_dir().join("rbcs-server.toml"))
}

/// Resolves the client configuration path, honoring an explicit `-c` value.
pub fn client_config_path(explicit: Option<PathBuf>) -> PathBuf {
    explicit.unwrap_or_else(|| default_configuration_dir().join("rbcs-client.toml"))
}

fn project_dirs() -> Option<directories::ProjectDirs> {
    directories::ProjectDirs::from("net", "woggioni", "rbcs")
}

/// The configuration generated by `rbcs server` when no file exists.
pub fn default_server_config() -> ServerConfig {
    ServerConfig {
        path: None,
        bind: BindConfig::default(),
        connection: ConnectionConfig::default(),
        rate_limiter: RateLimiterConfig::default(),
        cache: CacheConfig::FileSystem(FileSystemCacheConfig {
            path: Some(default_cache_dir()),
            max_age: Duration::from_secs(7 * 24 * 60 * 60),
            digest: defaults::filesystem_digest(),
            enable_compression: true,
            compression_level: -1,
        }),
        tls: None,
        authentication: Vec::new(),
        users: Vec::new(),
        anonymous: None,
        groups: Vec::new(),
    }
}

mod defaults {
    use std::time::Duration;

    use super::ByteSize;

    pub fn host() -> String {
        "127.0.0.1".to_string()
    }

    pub fn port() -> u16 {
        8080
    }

    pub fn backlog() -> u32 {
        1024
    }

    pub fn idle_timeout() -> Duration {
        Duration::from_secs(30)
    }

    pub fn read_idle_timeout() -> Duration {
        Duration::from_secs(60)
    }

    pub fn write_idle_timeout() -> Duration {
        Duration::from_secs(60)
    }

    pub fn max_request_size() -> ByteSize {
        ByteSize(0x400_0000)
    }

    pub fn chunk_size() -> ByteSize {
        ByteSize(0x1_0000)
    }

    pub fn max_queued_messages() -> usize {
        100
    }

    pub fn message_buffer_size() -> ByteSize {
        ByteSize(0x10_0000)
    }

    pub fn max_age() -> Duration {
        Duration::from_secs(24 * 60 * 60)
    }

    pub fn enable_compression() -> bool {
        true
    }

    pub fn compression_level() -> i32 {
        -1
    }

    pub fn memory_cache_size() -> ByteSize {
        ByteSize(0x100_0000)
    }

    pub fn filesystem_digest() -> Option<String> {
        Some("SHA3-224".to_string())
    }

    pub fn one() -> usize {
        1
    }

    pub fn connection_timeout() -> Duration {
        Duration::from_secs(10)
    }

    pub fn s3_region() -> String {
        "us-east-1".to_string()
    }

    pub fn s3_max_connections() -> usize {
        16
    }

    pub fn client_max_connections() -> usize {
        50
    }

    pub fn forwarded_cert_header() -> String {
        "X-Client-Cert-Subject-DN".to_string()
    }

    pub fn initial_delay() -> Duration {
        Duration::from_secs(1)
    }

    pub fn exp() -> f64 {
        2.0
    }

    pub fn verify_server_certificate() -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_SERVER_CONFIG: &str = r#"
path = "/cache"

[bind]
host = "0.0.0.0"
port = 9000
backlog = 128
proxy-protocol = true
trusted-proxies = ["10.0.0.0/8", "::1/128"]

[connection]
idle-timeout = "10s"
read-idle-timeout = "20s"
write-idle-timeout = "20s"
max-request-size = "32MiB"
chunk-size = "0x1000"

[rate-limiter]
delay-response = true
max-queued-messages = 42
message-buffer-size = "2MiB"

[cache]
type = "redis"
max-age = "7d"
digest = "SHA-256"
enable-compression = true
compression-level = 6
key-prefix = "rbcs:"
servers = [
    { host = "127.0.0.1", port = 6379, max-connections = 4, connection-timeout = "5s", password = "secret" },
]

[tls]
cert-file = "/etc/rbcs/server.pem"
key-file = "/etc/rbcs/server.key"
client-ca-file = "/etc/rbcs/ca.pem"
require-client-certificate = true

[[authentication]]
type = "forwarded-client-certificate"
header-name = "X-Client-Cert-Subject-DN"

[authentication.user-extractor]
attribute-name = "CN"
pattern = "(.*)"

[[users]]
name = "user1"
password = "$sha256$c29tZXNhbHQ$Z7KX"
quota = { calls = 100, period = "1s" }

[[users]]
name = "user2"
password = "$sha256$c29tZXNhbHQ$Z7KX"

[anonymous]
quota = { calls = 10, period = "60s", initial-available-calls = 5, max-available-calls = 10 }

[[groups]]
name = "readers"
roles = ["reader"]
users = ["anonymous"]

[[groups]]
name = "writers"
roles = ["reader", "writer", "healthcheck"]
users = ["user1", "user2"]
paths = ["/shared/", "/"]
user-quota = { calls = 50, period = "1s" }
group-quota = { calls = 1000, period = "1m" }
"#;

    #[test]
    fn parses_full_server_config() {
        let config = ServerConfig::from_toml_str(FULL_SERVER_CONFIG).unwrap();
        assert_eq!(config.normalized_path(), Some("/cache"));
        assert_eq!(config.bind.port, 9000);
        assert!(config.bind.trusted_proxies.len() == 2);
        assert_eq!(config.connection.max_request_size.bytes(), 32 << 20);
        assert_eq!(config.cache.type_name(), "redis");
        assert_eq!(
            config.authentication,
            vec![AuthenticationConfig::ForwardedClientCertificate(
                ForwardedClientCertificateAuthConfig {
                    header_name: "X-Client-Cert-Subject-DN".to_string(),
                    user_extractor: Some(X500NameExtractorConfig {
                        attribute_name: "CN".to_string(),
                        pattern: "(.*)".to_string(),
                    }),
                    group_extractor: None,
                }
            )]
        );
        assert_eq!(config.users.len(), 2);
        let writers = config.groups.iter().find(|g| g.name == "writers").unwrap();
        assert_eq!(
            writers.roles,
            vec![Role::Reader, Role::Writer, Role::Healthcheck]
        );
        assert_eq!(writers.paths, vec!["/shared/", "/"]);
    }

    #[test]
    fn rejects_group_path_without_trailing_slash() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[[groups]]
name = "team"
paths = ["/team"]
"#,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("path '/team' of group 'team' must end with '/'"),
            "{error}"
        );
    }

    #[test]
    fn round_trips_server_config() {
        let config = ServerConfig::from_toml_str(FULL_SERVER_CONFIG).unwrap();
        let serialized = config.to_toml_string().unwrap();
        let reparsed = ServerConfig::from_toml_str(&serialized).unwrap();
        assert_eq!(config, reparsed);
    }

    #[test]
    fn parses_memcache_and_memory_backends() {
        let memcache = ServerConfig::from_toml_str(
            r#"
[cache]
type = "memcache"
servers = [{ host = "127.0.0.1", port = 11211 }]
"#,
        )
        .unwrap();
        assert_eq!(memcache.cache.type_name(), "memcache");

        let memory = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"
max-size = "128MiB"
"#,
        )
        .unwrap();
        match &memory.cache {
            CacheConfig::InMemory(c) => {
                assert_eq!(c.max_size.bytes(), 128 << 20);
                assert_eq!(c.digest, None);
            }
            _ => panic!("wrong cache type"),
        }
    }

    #[test]
    fn parses_s3_backend_defaults_and_full_config() {
        let defaults_only = ServerConfig::from_toml_str(
            r#"
[cache]
type = "s3"
bucket = "my-bucket"
access-key = "my-access-key"
secret-key = "my-secret-key"
"#,
        )
        .unwrap();
        assert_eq!(defaults_only.cache.type_name(), "s3");
        match &defaults_only.cache {
            CacheConfig::S3(c) => {
                assert_eq!(c.bucket, "my-bucket");
                assert_eq!(c.region, "us-east-1");
                assert_eq!(c.endpoint, None);
                assert_eq!(c.access_key, "my-access-key");
                assert_eq!(c.secret_key, "my-secret-key");
                assert_eq!(c.key_prefix, None);
                assert_eq!(c.digest, None);
                assert_eq!(c.max_age, Duration::from_secs(24 * 60 * 60));
                assert!(c.enable_compression);
                assert_eq!(c.compression_level, -1);
                assert_eq!(c.max_connections, 16);
                assert_eq!(c.connection_timeout, Duration::from_secs(10));
            }
            _ => panic!("wrong cache type"),
        }

        let full = ServerConfig::from_toml_str(
            r#"
[cache]
type = "s3"
bucket = "my-bucket"
region = "eu-central-1"
endpoint = "http://127.0.0.1:9000"
access-key = "my-access-key"
secret-key = "my-secret-key"
key-prefix = "rbcs"
digest = "SHA-256"
max-age = "7d"
enable-compression = false
compression-level = 7
max-connections = 32
connection-timeout = "5s"
"#,
        )
        .unwrap();
        let serialized = full.to_toml_string().unwrap();
        let reparsed = ServerConfig::from_toml_str(&serialized).unwrap();
        assert_eq!(full, reparsed);
    }

    #[test]
    fn rejects_invalid_s3_config() {
        for (toml, expected) in [
            (
                r#"
[cache]
type = "s3"
bucket = " "
access-key = "k"
secret-key = "s"
"#,
                "bucket",
            ),
            (
                r#"
[cache]
type = "s3"
bucket = "b"
region = ""
access-key = "k"
secret-key = "s"
"#,
                "region",
            ),
            (
                r#"
[cache]
type = "s3"
bucket = "b"
access-key = ""
secret-key = "s"
"#,
                "access-key",
            ),
            (
                r#"
[cache]
type = "s3"
bucket = "b"
access-key = "k"
secret-key = ""
"#,
                "secret-key",
            ),
            (
                r#"
[cache]
type = "s3"
bucket = "b"
access-key = "k"
secret-key = "s"
max-connections = 0
"#,
                "max-connections",
            ),
            (
                r#"
[cache]
type = "s3"
bucket = "b"
access-key = "k"
secret-key = "s"
endpoint = "ftp://example.com"
"#,
                "not supported",
            ),
            (
                r#"
[cache]
type = "s3"
bucket = "b"
access-key = "k"
secret-key = "s"
endpoint = "not-a-url"
"#,
                "invalid s3 endpoint",
            ),
        ] {
            let error = ServerConfig::from_toml_str(toml).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "expected '{expected}', got: {error}"
            );
        }
    }

    #[test]
    fn rejects_unknown_fields() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"
max-siz = "1MiB"
"#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::Parse(_)), "got {error}");
    }

    #[test]
    fn rejects_duplicate_users() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[[users]]
name = "a"

[[users]]
name = "a"
"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("duplicate user 'a'"), "{error}");
    }

    #[test]
    fn rejects_unknown_group_reference() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[[groups]]
name = "g"
users = ["nobody"]
"#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("undefined user 'nobody'"),
            "{error}"
        );
    }

    #[test]
    fn rejects_anonymous_reference_without_section() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[[groups]]
name = "g"
users = ["anonymous"]
"#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("no [anonymous] section"),
            "{error}"
        );
    }

    #[test]
    fn rejects_basic_auth_without_password() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[[authentication]]
type = "basic"

[[users]]
name = "a"
"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("has no password"), "{error}");
    }

    #[test]
    fn composed_authentication_parses_and_round_trips() {
        let config = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[tls]
cert-file = "/etc/rbcs/server.pem"
key-file = "/etc/rbcs/server.key"
client-ca-file = "/etc/rbcs/ca.pem"

[[authentication]]
type = "basic"

[[authentication]]
type = "client-certificate"

[authentication.user-extractor]
attribute-name = "CN"
pattern = "(.*)"

[[users]]
name = "basic-user"
password = "$sha256$c29tZXNhbHQ$Z7KX"

[[users]]
name = "cert-user"
"#,
        )
        .unwrap();
        assert_eq!(
            config.authentication,
            vec![
                AuthenticationConfig::Basic,
                AuthenticationConfig::ClientCertificate(ClientCertificateAuthConfig {
                    user_extractor: Some(X500NameExtractorConfig {
                        attribute_name: "CN".to_string(),
                        pattern: "(.*)".to_string(),
                    }),
                    group_extractor: None,
                }),
            ]
        );
        let serialized = config.to_toml_string().unwrap();
        let reparsed = ServerConfig::from_toml_str(&serialized).unwrap();
        assert_eq!(config, reparsed);
    }

    #[test]
    fn empty_authentication_disables_it() {
        let config = ServerConfig::from_toml_str(
            r#"
authentication = []

[cache]
type = "in-memory"
"#,
        )
        .unwrap();
        assert!(config.authentication.is_empty());
    }

    #[test]
    fn rejects_client_certificate_auth_without_tls() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[[authentication]]
type = "client-certificate"
"#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("requires a [tls] section"),
            "{error}"
        );
    }

    #[test]
    fn rejects_forwarded_auth_without_trusted_proxies() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[[authentication]]
type = "forwarded-client-certificate"
"#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("requires 'trusted-proxies'"),
            "{error}"
        );
    }

    #[test]
    fn rejects_bad_quota() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"

[anonymous]
quota = { calls = 10, period = "1s", initial-available-calls = 20 }
"#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("initial-available-calls"),
            "{error}"
        );
    }

    #[test]
    fn rejects_bad_digest_and_compression_level() {
        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"
digest = "crc32"
"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unsupported digest"), "{error}");

        let error = ServerConfig::from_toml_str(
            r#"
[cache]
type = "in-memory"
compression-level = 99
"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("compression-level"), "{error}");
    }

    #[test]
    fn interpolation_is_applied() {
        let _guard = crate::interpolate::tests::env_lock();
        // SAFETY: environment mutation is serialized by the test lock.
        unsafe { std::env::set_var("RBCS_TEST_PORT", "12345") };
        let config = ServerConfig::from_toml_str(
            r#"
[bind]
port = ${env:RBCS_TEST_PORT}

[cache]
type = "in-memory"
"#,
        )
        .unwrap();
        assert_eq!(config.bind.port, 12345);
        // SAFETY: see above.
        unsafe { std::env::remove_var("RBCS_TEST_PORT") };
    }

    #[test]
    fn default_config_round_trips() {
        let config = default_server_config();
        let serialized = config.to_toml_string().unwrap();
        let reparsed = ServerConfig::from_toml_str(&serialized).unwrap();
        assert_eq!(config, reparsed);
    }

    #[test]
    fn parses_client_config() {
        let config = ClientConfig::from_toml_str(
            r#"
[profiles.local]
base-url = "http://localhost:8080/"
max-connections = 10
connection-timeout = "5s"

[profiles.local.authentication]
type = "basic"
user = "bob"
password = "secret"

[profiles.local.retry-policy]
max-attempts = 5
initial-delay = "100ms"
exp = 1.5

[profiles.secure]
base-url = "https://rbcs.example.com/"

[profiles.secure.authentication]
type = "tls-client"
cert-file = "client.pem"
key-file = "client.key"

[profiles.secure.tls-trust-store]
file = "ca.pem"
"#,
        )
        .unwrap();
        assert_eq!(config.profiles.len(), 2);
        let local = config.profile("local").unwrap();
        assert_eq!(local.max_connections, 10);
        assert!(matches!(
            local.authentication,
            ClientAuthenticationConfig::Basic(_)
        ));
        let secure = config.profile("secure").unwrap();
        assert!(matches!(
            secure.authentication,
            ClientAuthenticationConfig::TlsClient(_)
        ));
    }

    #[test]
    fn rejects_unknown_client_profile() {
        let config = ClientConfig::from_toml_str("").unwrap();
        assert!(config.profile("nope").is_err());
    }

    #[test]
    fn rejects_invalid_client_base_url() {
        let error = ClientConfig::from_toml_str(
            r#"
[profiles.bad]
base-url = "ftp://example.com"
"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("not supported"), "{error}");
    }

    #[test]
    fn shipped_examples_are_valid() {
        let server = include_str!("../../../conf/rbcs-server.toml");
        ServerConfig::from_toml_str(server).expect("conf/rbcs-server.toml must be valid");
        let client = include_str!("../../../conf/rbcs-client.toml");
        ClientConfig::from_toml_str(client).expect("conf/rbcs-client.toml must be valid");
    }

    #[test]
    fn shipped_benchmark_configs_are_valid() {
        for (name, contents) in [
            (
                "rbcs-in-memory.yml",
                include_str!("../../../benchmark/rbcs-in-memory.yml"),
            ),
            (
                "rbcs-filesystem.yml",
                include_str!("../../../benchmark/rbcs-filesystem.yml"),
            ),
            (
                "rbcs-memcache.yml",
                include_str!("../../../benchmark/rbcs-memcache.yml"),
            ),
        ] {
            let block = extract_configmap_toml(contents)
                .unwrap_or_else(|| panic!("no rbcs-server.toml block in {name}"));
            ServerConfig::from_toml_str(&block).unwrap_or_else(|error| panic!("{name}: {error}"));
        }
    }

    /// Extracts the indented `rbcs-server.toml` block from a Kubernetes
    /// ConfigMap manifest.
    fn extract_configmap_toml(yaml: &str) -> Option<String> {
        const MARKER: &str = "rbcs-server.toml: |";
        let start = yaml.find(MARKER)? + MARKER.len();
        let mut lines = Vec::new();
        for line in yaml[start..].lines() {
            if line.trim_start().starts_with("---") {
                break;
            }
            if line.trim().is_empty() {
                lines.push(String::new());
            } else {
                lines.push(line.strip_prefix("    ").unwrap_or(line).to_string());
            }
        }
        Some(lines.join("\n"))
    }
}
