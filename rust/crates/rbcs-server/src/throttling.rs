//! Token-bucket request throttling.
//!
//! Quotas can be attached to users (a personal quota or the per-user quota of
//! their groups), to groups (a cumulative quota) and to the anonymous user
//! (applied per client address).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rbcs_common::config::{QuotaConfig, ServerConfig};

use crate::auth::{AuthContext, Rbac};

/// A single token bucket.
#[derive(Debug)]
pub struct Bucket {
    state: Mutex<BucketState>,
    /// Tokens added per second.
    rate: f64,
    /// Maximum number of tokens.
    capacity: f64,
}

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    updated: Instant,
}

impl Bucket {
    fn new(quota: &QuotaConfig) -> Self {
        let rate = quota.calls as f64 / quota.period.as_secs_f64();
        Self {
            state: Mutex::new(BucketState {
                tokens: quota.initial_available_calls() as f64,
                updated: Instant::now(),
            }),
            rate,
            capacity: quota.max_available_calls() as f64,
        }
    }

    fn refill(state: &mut BucketState, rate: f64, capacity: f64) {
        let now = Instant::now();
        let elapsed = now.duration_since(state.updated).as_secs_f64();
        state.tokens = (state.tokens + elapsed * rate).min(capacity);
        state.updated = now;
    }

    /// Returns `None` when a token is available, otherwise the estimated
    /// time until one becomes available.
    fn availability(&self) -> Option<Duration> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::refill(&mut state, self.rate, self.capacity);
        if state.tokens >= 1.0 {
            None
        } else {
            let missing = 1.0 - state.tokens;
            Some(Duration::from_secs_f64(missing / self.rate))
        }
    }

    fn consume(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::refill(&mut state, self.rate, self.capacity);
        state.tokens = (state.tokens - 1.0).max(0.0);
    }
}

/// Outcome of the throttling check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleDecision {
    /// The request can proceed immediately.
    Allow,
    /// The request should be delayed by the given duration.
    Delay(Duration),
    /// The request must be rejected with `429 Too Many Requests`.
    Reject(Duration),
}

pub struct Throttling {
    user_buckets: Vec<Vec<Arc<Bucket>>>,
    group_buckets: Vec<Option<Arc<Bucket>>>,
    anonymous_quota: Option<QuotaConfig>,
    address_buckets: Mutex<HashMap<IpAddr, Arc<Bucket>>>,
    delay_response: bool,
    wait_threshold: Duration,
}

impl Throttling {
    pub fn from_config(config: &ServerConfig, rbac: &Rbac) -> Self {
        let mut user_buckets = Vec::with_capacity(rbac.users.len());
        for (index, user) in rbac.users.iter().enumerate() {
            let mut buckets = Vec::new();
            if index == rbac.anonymous() {
                if let Some(quota) = config.anonymous.as_ref().and_then(|a| a.quota.as_ref()) {
                    buckets.push(Arc::new(Bucket::new(quota)));
                }
            } else if let Some(quota) = config
                .users
                .iter()
                .find(|u| u.name == user.name)
                .and_then(|user| user.quota.as_ref())
            {
                buckets.push(Arc::new(Bucket::new(quota)));
            } else {
                for group_index in &user.groups {
                    if let Some(quota) = config.groups[*group_index].user_quota.as_ref() {
                        buckets.push(Arc::new(Bucket::new(quota)));
                    }
                }
            }
            user_buckets.push(buckets);
        }
        let group_buckets = config
            .groups
            .iter()
            .map(|group| {
                group
                    .group_quota
                    .as_ref()
                    .map(|quota| Arc::new(Bucket::new(quota)))
            })
            .collect();
        let wait_threshold = [
            config.connection.idle_timeout,
            config.connection.read_idle_timeout,
            config.connection.write_idle_timeout,
        ]
        .into_iter()
        .filter(|timeout| !timeout.is_zero())
        .min()
        .map(|timeout| timeout / 2)
        .unwrap_or(Duration::MAX);
        Self {
            user_buckets,
            group_buckets,
            anonymous_quota: config.anonymous.as_ref().and_then(|a| a.quota.clone()),
            address_buckets: Mutex::new(HashMap::new()),
            delay_response: config.rate_limiter.delay_response,
            wait_threshold,
        }
    }

    fn buckets_for(&self, context: Option<&AuthContext>, peer: IpAddr) -> Vec<Arc<Bucket>> {
        let mut buckets: Vec<Arc<Bucket>> = Vec::new();
        let mut address_bucket = false;
        match context {
            Some(context) => {
                if let Some(user) = context.user {
                    buckets.extend(self.user_buckets[user].iter().cloned());
                }
                for group in &context.groups {
                    if let Some(bucket) = &self.group_buckets[*group] {
                        buckets.push(Arc::clone(bucket));
                    }
                }
                if context.user.is_none() && context.groups.is_empty() {
                    address_bucket = true;
                }
            }
            None => address_bucket = true,
        }
        if address_bucket && let Some(quota) = &self.anonymous_quota {
            let mut map = self
                .address_buckets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            buckets.push(Arc::clone(
                map.entry(peer)
                    .or_insert_with(|| Arc::new(Bucket::new(quota))),
            ));
        }
        buckets
    }

    /// Consumes one call token, returning how the request should be handled.
    pub fn check(&self, context: Option<&AuthContext>, peer: IpAddr) -> ThrottleDecision {
        let buckets = self.buckets_for(context, peer);
        let mut wait: Option<Duration> = None;
        for bucket in &buckets {
            if let Some(candidate) = bucket.availability() {
                wait = Some(match wait {
                    Some(current) => current.max(candidate),
                    None => candidate,
                });
            }
        }
        match wait {
            None => {
                for bucket in &buckets {
                    bucket.consume();
                }
                ThrottleDecision::Allow
            }
            Some(wait) => {
                if self.delay_response && wait < self.wait_threshold {
                    ThrottleDecision::Delay(wait)
                } else {
                    ThrottleDecision::Reject(wait)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbcs_common::config::ServerConfig;
    use std::sync::Arc;

    fn setup(toml: &str) -> (Arc<Rbac>, Throttling) {
        let config = ServerConfig::from_toml_str(toml).unwrap();
        let rbac = crate::auth::build_rbac(&config);
        let throttling = Throttling::from_config(&config, &rbac);
        (rbac, throttling)
    }

    fn anonymous_context(rbac: &Rbac) -> AuthContext {
        AuthContext {
            user: Some(rbac.anonymous()),
            groups: Vec::new(),
            roles: Vec::new(),
            label: "anonymous".to_string(),
        }
    }

    #[test]
    fn allows_within_quota_and_rejects_after() {
        let (rbac, throttling) = setup(
            r#"
[cache]
type = "in-memory"

[anonymous]
quota = { calls = 1, period = "1h", initial-available-calls = 1, max-available-calls = 1 }
"#,
        );
        let context = anonymous_context(&rbac);
        let peer = "127.0.0.1".parse().unwrap();
        assert_eq!(
            throttling.check(Some(&context), peer),
            ThrottleDecision::Allow
        );
        assert!(matches!(
            throttling.check(Some(&context), peer),
            ThrottleDecision::Reject(_)
        ));
    }

    #[test]
    fn delays_when_configured() {
        let (rbac, throttling) = setup(
            r#"
[cache]
type = "in-memory"

[connection]
idle-timeout = "3h"
read-idle-timeout = "3h"
write-idle-timeout = "3h"

[rate-limiter]
delay-response = true

[anonymous]
quota = { calls = 1, period = "1h", initial-available-calls = 0, max-available-calls = 1 }
"#,
        );
        let context = anonymous_context(&rbac);
        let peer = "127.0.0.1".parse().unwrap();
        assert!(matches!(
            throttling.check(Some(&context), peer),
            ThrottleDecision::Delay(_)
        ));
    }

    #[test]
    fn group_quota_applies_to_members() {
        let (rbac, throttling) = setup(
            r#"
[cache]
type = "in-memory"

[[users]]
name = "bob"
password = "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$aGFzaA"

[[groups]]
name = "team"
users = ["bob"]
roles = ["writer"]
group-quota = { calls = 1, period = "1h", initial-available-calls = 1, max-available-calls = 1 }
"#,
        );
        let user = rbac.user_by_name("bob").unwrap();
        let context = crate::auth::context_for_test(rbac.as_ref(), user);
        let peer = "127.0.0.1".parse().unwrap();
        assert_eq!(
            throttling.check(Some(&context), peer),
            ThrottleDecision::Allow
        );
        assert!(matches!(
            throttling.check(Some(&context), peer),
            ThrottleDecision::Reject(_)
        ));
    }
}
