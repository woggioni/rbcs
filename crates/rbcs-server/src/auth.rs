//! Authentication and role-based authorization.
//!
//! Several authentication mechanisms can be configured; they are tried in the
//! order they are listed and the first one whose credentials are present and
//! valid assigns the user:
//!
//! * HTTP basic authentication against salted SHA-256 password hashes
//! * TLS client certificate authentication, with users and groups extracted
//!   from the subject's X.500 name by regular expressions
//! * client certificate authentication based on a subject DN forwarded by a
//!   trusted reverse proxy
//!
//! A mechanism whose credentials are absent is skipped; credentials that are
//! present but invalid are rejected. When no mechanism finds credentials the
//! request continues as the anonymous user.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use base64::Engine as _;
use hyper::HeaderMap;
use hyper::Method;
use hyper::header::AUTHORIZATION;
use ipnet::IpNet;
use regex::Regex;
use tracing::debug;
use x509_cert::Certificate;
use x509_cert::der::Decode as _;
use x509_cert::der::Tag;
use x509_cert::der::Tagged as _;
use x509_cert::der::asn1::{
    Any, Ia5StringRef, PrintableStringRef, TeletexStringRef, Utf8StringRef,
};
use x509_cert::name::RdnSequence;

use rbcs_api::Role;
use rbcs_common::cidr::forwarded_proxy_is_trusted;
use rbcs_common::config::{
    ANONYMOUS_USER, AuthenticationConfig, ServerConfig, X500NameExtractorConfig,
};
use rbcs_common::password::verify_password;

use crate::state::{ConnectionInfo, HttpError};

/// A user loaded from the configuration.
#[derive(Debug)]
pub(crate) struct UserEntry {
    pub name: String,
    pub password_hash: Option<String>,
    /// Indices of the groups the user belongs to.
    pub groups: Vec<usize>,
}

/// A group loaded from the configuration.
#[derive(Debug)]
pub(crate) struct GroupEntry {
    pub roles: Vec<Role>,
    /// Cache key path prefixes granted to the group.
    pub paths: Vec<String>,
}

/// Users, groups and their membership, resolved from the configuration.
#[derive(Debug)]
pub struct Rbac {
    pub(crate) users: Vec<UserEntry>,
    pub(crate) groups: Vec<GroupEntry>,
    by_name: HashMap<String, usize>,
    group_by_name: HashMap<String, usize>,
    anonymous: usize,
}

impl Rbac {
    fn from_config(config: &ServerConfig) -> Self {
        let mut users = Vec::with_capacity(config.users.len() + 1);
        // The anonymous user always exists, like in the original server.
        users.push(UserEntry {
            name: String::new(),
            password_hash: None,
            groups: Vec::new(),
        });
        let mut by_name = HashMap::new();
        for user in &config.users {
            by_name.insert(user.name.clone(), users.len());
            users.push(UserEntry {
                name: user.name.clone(),
                password_hash: user.password.clone(),
                groups: Vec::new(),
            });
        }
        let mut groups = Vec::with_capacity(config.groups.len());
        let mut group_by_name = HashMap::new();
        for group in &config.groups {
            group_by_name.insert(group.name.clone(), groups.len());
            groups.push(GroupEntry {
                roles: group.roles.clone(),
                paths: group.paths.clone(),
            });
        }
        for (index, group) in config.groups.iter().enumerate() {
            for reference in &group.users {
                let user_index = if reference == ANONYMOUS_USER {
                    0
                } else {
                    match by_name.get(reference) {
                        Some(index) => *index,
                        None => continue, // validated at configuration time
                    }
                };
                users[user_index].groups.push(index);
            }
        }
        Self {
            users,
            groups,
            by_name,
            group_by_name,
            anonymous: 0,
        }
    }

    pub(crate) fn user_by_name(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    fn group_by_name(&self, name: &str) -> Option<usize> {
        self.group_by_name.get(name).copied()
    }

    /// Index of the anonymous user.
    pub(crate) fn anonymous(&self) -> usize {
        self.anonymous
    }
}

/// The identity assigned to a request.
#[derive(Debug, Clone)]
pub struct AuthContext {
    /// Index of the authenticated user, if any.
    pub user: Option<usize>,
    /// Groups assigned by the authentication mechanism.
    pub groups: Vec<usize>,
    /// Union of the roles granted by the user's and context's groups.
    pub roles: Vec<Role>,
    /// Human readable description used in logs.
    pub label: String,
}

fn context_for(
    rbac: &Rbac,
    user: Option<usize>,
    extra_groups: impl IntoIterator<Item = usize>,
) -> AuthContext {
    let mut groups: Vec<usize> = extra_groups.into_iter().collect();
    if let Some(index) = user {
        groups.extend(rbac.users[index].groups.iter().copied());
    }
    groups.sort_unstable();
    groups.dedup();
    let mut roles = Vec::new();
    for group in &groups {
        for role in &rbac.groups[*group].roles {
            if !roles.contains(role) {
                roles.push(*role);
            }
        }
    }
    let label = match user {
        Some(index) if !rbac.users[index].name.is_empty() => {
            format!("user '{}'", rbac.users[index].name)
        }
        _ => "anonymous user".to_string(),
    };
    AuthContext {
        user,
        groups,
        roles,
        label,
    }
}

/// Returns `true` when `roles` allow `method` on a cache entry, mirroring the
/// original role mapping: `GET`/`HEAD` need `Reader` and `PUT`/`POST` need
/// `Writer`.
pub fn authorize(roles: &[Role], method: &Method) -> bool {
    match *method {
        Method::GET | Method::HEAD => roles.contains(&Role::Reader),
        Method::PUT | Method::POST => roles.contains(&Role::Writer),
        _ => false,
    }
}

/// Returns `true` when `roles` allow the health check, a `GET` or `HEAD`
/// without a key: it needs `Healthcheck`.
pub fn authorize_health_check(roles: &[Role]) -> bool {
    roles.contains(&Role::Healthcheck)
}

/// Returns `true` when the groups of `context` allow accessing `key`, a
/// normalized cache key. The `paths` of all its groups are combined: no path
/// at all, or the root path `/`, allows any key; otherwise `key` must start
/// with one of the configured prefixes.
pub fn authorize_path(rbac: &Rbac, context: &AuthContext, key: &str) -> bool {
    let mut restricted = false;
    for group in &context.groups {
        for path in &rbac.groups[*group].paths {
            // Paths are matched against the cache key, which has no leading `/`.
            let prefix = path.strip_prefix('/').unwrap_or(path);
            if prefix.is_empty() {
                return true;
            }
            restricted = true;
            if key.starts_with(prefix) {
                return true;
            }
        }
    }
    !restricted
}

/// Extracts usernames or groups from X.500 names.
struct Extractor {
    oid: String,
    pattern: Regex,
}

impl Extractor {
    fn from_config(config: &X500NameExtractorConfig) -> Self {
        Self {
            oid: oid_for_attribute(&config.attribute_name),
            pattern: Regex::new(&config.pattern)
                .expect("extractor pattern is validated at configuration time"),
        }
    }

    fn apply(&self, value: &str) -> Option<String> {
        self.pattern
            .captures(value)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str().to_string())
    }

    fn extract_from_rdn_sequence(&self, name: &RdnSequence) -> Option<String> {
        for rdn in &name.0 {
            for attribute in rdn.0.iter() {
                if attribute.oid.to_string() != self.oid {
                    continue;
                }
                let value = any_to_string(&attribute.value)?;
                return self.apply(&value);
            }
        }
        None
    }

    fn extract_from_certificate(&self, certificate_der: &[u8]) -> Option<String> {
        let certificate = Certificate::from_der(certificate_der).ok()?;
        self.extract_from_rdn_sequence(&certificate.tbs_certificate.subject)
    }

    fn extract_from_dn(&self, dn: &str) -> Option<String> {
        for (attribute, value) in parse_distinguished_name(dn) {
            if oid_for_attribute(&attribute) == self.oid {
                return self.apply(&value);
            }
        }
        None
    }
}

/// Parses an RFC 4514 distinguished name into `(attribute, value)` pairs.
///
/// This is a simplified parser: it handles escaped separators and unknown
/// attribute names, which is what authentication extractors need.
fn parse_distinguished_name(dn: &str) -> Vec<(String, String)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = dn.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => {
                current.push(character);
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            ',' | ';' => parts.push(std::mem::take(&mut current)),
            _ => current.push(character),
        }
    }
    parts.push(current);
    parts
        .into_iter()
        .filter_map(|part| {
            let part = part.trim();
            let (attribute, value) = part.split_once('=')?;
            Some((attribute.trim().to_string(), unescape_dn_value(value)))
        })
        .collect()
}

fn unescape_dn_value(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        if character == '\\' {
            if let Some(escaped) = chars.next() {
                result.push(escaped);
            }
        } else {
            result.push(character);
        }
    }
    result.trim().to_string()
}

/// Converts an X.500 attribute value to a string.
fn any_to_string(value: &Any) -> Option<String> {
    match value.tag() {
        Tag::PrintableString => PrintableStringRef::try_from(value)
            .ok()
            .map(|string| string.as_str().to_string()),
        Tag::Utf8String => Utf8StringRef::try_from(value)
            .ok()
            .map(|string| string.as_str().to_string()),
        Tag::Ia5String => Ia5StringRef::try_from(value)
            .ok()
            .map(|string| string.as_str().to_string()),
        Tag::TeletexString => TeletexStringRef::try_from(value)
            .ok()
            .map(|string| string.as_str().to_string()),
        _ => Some(String::from_utf8_lossy(value.value()).into_owned()),
    }
}

/// Maps common X.500 attribute names to their OID; anything else is treated
/// as an OID directly.
fn oid_for_attribute(name: &str) -> String {
    match name.trim().to_ascii_uppercase().as_str() {
        "CN" | "COMMONNAME" => "2.5.4.3",
        "SN" | "SURNAME" => "2.5.4.4",
        "C" | "COUNTRYNAME" => "2.5.4.6",
        "L" | "LOCALITYNAME" => "2.5.4.7",
        "ST" | "STATEORPROVINCENAME" => "2.5.4.8",
        "STREET" | "STREETADDRESS" => "2.5.4.9",
        "O" | "ORGANIZATIONNAME" => "2.5.4.10",
        "OU" | "ORGANIZATIONALUNITNAME" => "2.5.4.11",
        "T" | "TITLE" => "2.5.4.12",
        "POSTALCODE" | "POSTALCODE_ALT" => "2.5.4.17",
        "GN" | "GIVENNAME" => "2.5.4.42",
        "DNQUALIFIER" => "2.5.4.46",
        "PSEUDONYM" => "2.5.4.65",
        "UID" | "USERID" => "0.9.2342.19200300.100.1.1",
        "DC" | "DOMAINCOMPONENT" => "0.9.2342.19200300.100.1.25",
        "EMAILADDRESS" | "EMAIL" => "1.2.840.113549.1.9.1",
        other => other,
    }
    .to_string()
}

/// Authentication mechanisms used by the server, in configured order.
pub struct Authenticator {
    methods: Vec<AuthenticatorMethod>,
}

enum AuthenticatorMethod {
    Basic,
    ClientCertificate {
        user_extractor: Option<Extractor>,
        group_extractor: Option<Extractor>,
    },
    ForwardedClientCertificate {
        header_name: String,
        user_extractor: Option<Extractor>,
        group_extractor: Option<Extractor>,
        trusted_proxies: Vec<IpNet>,
    },
}

impl AuthenticatorMethod {
    /// Authenticates one mechanism. `Ok(None)` means its credentials are
    /// absent and the next mechanism may be tried; `Err` means credentials
    /// are present and invalid.
    fn authenticate(
        &self,
        rbac: &Rbac,
        headers: &HeaderMap,
        connection: &ConnectionInfo,
    ) -> Result<Option<AuthContext>, HttpError> {
        match self {
            Self::Basic => authenticate_basic(rbac, headers),
            Self::ClientCertificate {
                user_extractor,
                group_extractor,
            } => {
                let Some(certificate) = connection
                    .client_cert
                    .as_ref()
                    .and_then(|certificates| certificates.first())
                else {
                    return Ok(None);
                };
                let user = user_extractor
                    .as_ref()
                    .and_then(|extractor| {
                        extractor.extract_from_certificate(certificate.as_slice())
                    })
                    .map(|name| {
                        rbac.user_by_name(&name).ok_or_else(|| {
                            HttpError::unauthorized(format!(
                                "certificate identifies unknown user '{name}'"
                            ))
                        })
                    })
                    .transpose()?;
                let group = group_extractor
                    .as_ref()
                    .and_then(|extractor| {
                        extractor.extract_from_certificate(certificate.as_slice())
                    })
                    .map(|name| {
                        rbac.group_by_name(&name).ok_or_else(|| {
                            HttpError::unauthorized(format!(
                                "certificate identifies unknown group '{name}'"
                            ))
                        })
                    })
                    .transpose()?;
                Ok(Some(context_for(rbac, user, group)))
            }
            Self::ForwardedClientCertificate {
                header_name,
                user_extractor,
                group_extractor,
                trusted_proxies,
            } => {
                let Some(value) = headers
                    .get(header_name.as_str())
                    .and_then(|value| value.to_str().ok())
                else {
                    return Ok(None);
                };
                let peer: IpAddr = connection.peer.ip();
                if !forwarded_proxy_is_trusted(trusted_proxies, peer) {
                    debug!(
                        %peer,
                        "rejecting forwarded client certificate from untrusted address"
                    );
                    return Err(HttpError::unauthorized(
                        "forwarded client certificate authentication is not allowed from this address",
                    ));
                }
                let user = user_extractor
                    .as_ref()
                    .and_then(|extractor| extractor.extract_from_dn(value))
                    .map(|name| {
                        rbac.user_by_name(&name).ok_or_else(|| {
                            HttpError::unauthorized(format!(
                                "forwarded certificate identifies unknown user '{name}'"
                            ))
                        })
                    })
                    .transpose()?;
                let group = group_extractor
                    .as_ref()
                    .and_then(|extractor| extractor.extract_from_dn(value))
                    .map(|name| {
                        rbac.group_by_name(&name).ok_or_else(|| {
                            HttpError::unauthorized(format!(
                                "forwarded certificate identifies unknown group '{name}'"
                            ))
                        })
                    })
                    .transpose()?;
                Ok(Some(context_for(rbac, user, group)))
            }
        }
    }
}

impl Authenticator {
    /// Builds the configured authenticators in order; `None` means
    /// authentication is disabled.
    pub fn from_config(config: &ServerConfig) -> Option<Self> {
        if config.authentication.is_empty() {
            return None;
        }
        let methods = config
            .authentication
            .iter()
            .map(|method| match method {
                AuthenticationConfig::Basic => AuthenticatorMethod::Basic,
                AuthenticationConfig::ClientCertificate(cert) => {
                    AuthenticatorMethod::ClientCertificate {
                        user_extractor: cert.user_extractor.as_ref().map(Extractor::from_config),
                        group_extractor: cert.group_extractor.as_ref().map(Extractor::from_config),
                    }
                }
                AuthenticationConfig::ForwardedClientCertificate(forwarded) => {
                    AuthenticatorMethod::ForwardedClientCertificate {
                        header_name: forwarded.header_name.clone(),
                        user_extractor: forwarded
                            .user_extractor
                            .as_ref()
                            .map(Extractor::from_config),
                        group_extractor: forwarded
                            .group_extractor
                            .as_ref()
                            .map(Extractor::from_config),
                        trusted_proxies: config.bind.trusted_proxies.clone(),
                    }
                }
            })
            .collect();
        Some(Self { methods })
    }

    /// Authenticates a request, returning the anonymous identity when no
    /// mechanism finds credentials.
    pub fn authenticate(
        &self,
        rbac: &Rbac,
        headers: &HeaderMap,
        connection: &ConnectionInfo,
    ) -> Result<AuthContext, HttpError> {
        for method in &self.methods {
            if let Some(context) = method.authenticate(rbac, headers, connection)? {
                return Ok(context);
            }
        }
        Ok(context_for(rbac, Some(rbac.anonymous()), []))
    }
}

fn authenticate_basic(rbac: &Rbac, headers: &HeaderMap) -> Result<Option<AuthContext>, HttpError> {
    let Some(header) = headers.get(AUTHORIZATION) else {
        return Ok(None);
    };
    let Ok(header) = header.to_str() else {
        return Ok(None);
    };
    let Some((scheme, payload)) = header.split_once(' ') else {
        return Ok(None);
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return Ok(None);
    }
    let credentials = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .ok()
        .and_then(|decoded| String::from_utf8(decoded).ok())
        .and_then(|decoded| {
            decoded
                .split_once(':')
                .map(|(user, password)| (user.to_string(), password.to_string()))
        });
    let Some((username, password)) = credentials else {
        debug!("malformed basic authentication header");
        return Err(HttpError::unauthorized(
            "invalid basic authentication credentials",
        ));
    };
    let Some(user_index) = rbac.user_by_name(&username) else {
        debug!(user = %username, "authentication failed: unknown user");
        return Err(HttpError::unauthorized("invalid username or password"));
    };
    let Some(hash) = &rbac.users[user_index].password_hash else {
        debug!(user = %username, "authentication failed: user has no password");
        return Err(HttpError::unauthorized("invalid username or password"));
    };
    match verify_password(&password, hash) {
        Ok(true) => Ok(Some(context_for(rbac, Some(user_index), []))),
        Ok(false) => {
            debug!(user = %username, "authentication failed: wrong password");
            Err(HttpError::unauthorized("invalid username or password"))
        }
        Err(error) => {
            debug!(user = %username, "authentication failed: {error}");
            Err(HttpError::unauthorized("invalid username or password"))
        }
    }
}

/// Builds the RBAC model from a configuration.
pub fn build_rbac(config: &ServerConfig) -> Arc<Rbac> {
    Arc::new(Rbac::from_config(config))
}

#[cfg(test)]
pub(crate) fn context_for_test(rbac: &Rbac, user: usize) -> AuthContext {
    context_for(rbac, Some(user), [])
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbcs_common::config::ServerConfig;
    use std::sync::Arc;

    fn rbac_from(toml: &str) -> Arc<Rbac> {
        let config = ServerConfig::from_toml_str(toml).unwrap();
        build_rbac(&config)
    }

    #[test]
    fn anonymous_context_has_group_roles() {
        let rbac = rbac_from(
            r#"
[cache]
type = "in-memory"

[anonymous]

[[groups]]
name = "readers"
roles = ["reader"]
users = ["anonymous"]
"#,
        );
        let context = context_for(&rbac, Some(rbac.anonymous()), []);
        assert_eq!(context.roles, vec![Role::Reader]);
        assert_eq!(context.groups.len(), 1);
    }

    #[test]
    fn role_authorization() {
        assert!(authorize(&[Role::Reader], &Method::GET));
        assert!(authorize(&[Role::Reader], &Method::HEAD));
        assert!(authorize(&[Role::Writer], &Method::PUT));
        assert!(!authorize(&[Role::Healthcheck], &Method::GET));
        assert!(!authorize(&[Role::Healthcheck], &Method::HEAD));
        assert!(!authorize(&[Role::Reader], &Method::PUT));
        assert!(!authorize(&[Role::Reader], &Method::POST));
        assert!(!authorize(&[Role::Healthcheck], &Method::TRACE));
        assert!(!authorize(&[Role::Writer], &Method::TRACE));
        assert!(authorize_health_check(&[Role::Healthcheck]));
        assert!(!authorize_health_check(&[Role::Reader]));
        assert!(!authorize_health_check(&[Role::Writer]));
        assert!(!authorize_health_check(&[]));
    }

    #[test]
    fn extracts_from_certificates_and_dns() {
        let extractor = Extractor::from_config(&X500NameExtractorConfig {
            attribute_name: "CN".to_string(),
            pattern: "(.*)".to_string(),
        });
        let dn = "C=SG, L=Bugis, CN=woggioni@example.com, emailAddress=oggioni@example.com, \
                  street=1 Fraser Street\\, Duo Residences #23-05, postalCode=189350, GN=Walter, \
                  SN=Oggioni, pseudonym=woggioni";
        assert_eq!(
            extractor.extract_from_dn(dn).as_deref(),
            Some("woggioni@example.com")
        );
        assert_eq!(
            extractor.extract_from_dn("CN=ignored").as_deref(),
            Some("ignored")
        );
        assert_eq!(
            extractor
                .extract_from_dn("street=1 Fraser Street\\, Duo Residences")
                .as_deref(),
            None
        );
    }

    #[test]
    fn patterns_use_the_first_capture_group() {
        let extractor = Extractor::from_config(&X500NameExtractorConfig {
            attribute_name: "CN".to_string(),
            pattern: "user-(.*)@example.com".to_string(),
        });
        assert_eq!(
            extractor
                .extract_from_dn("CN=user-bob@example.com")
                .as_deref(),
            Some("bob")
        );
    }
}
