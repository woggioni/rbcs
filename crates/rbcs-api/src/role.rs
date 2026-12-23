/// Roles that can be granted to users or groups.
///
/// The role determines which requests a client is allowed to perform:
///
/// * [`Role::Reader`] grants `GET` and `HEAD` on cache keys
/// * [`Role::Writer`] grants `PUT` and `POST`
/// * [`Role::Healthcheck`] grants the health check, a `GET` or `HEAD` without
///   a key
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Reader,
    Writer,
    Healthcheck,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Reader, Role::Writer, Role::Healthcheck];

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Reader => "reader",
            Role::Writer => "writer",
            Role::Healthcheck => "healthcheck",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
