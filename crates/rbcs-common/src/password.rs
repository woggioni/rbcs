//! Password hashing and verification.
//!
//! Passwords are stored as salted SHA-256 strings, for example:
//!
//! ```text
//! $sha256$<base64 salt>$<base64 digest>
//! ```
//!
//! The digest is `SHA-256(salt || password)` with a random 16-byte salt.
//!
//! Use `rbcs password` to generate a hash.

use base64::Engine as _;
use rand::Rng as _;
use sha2::{Digest as _, Sha256};

const PREFIX: &str = "$sha256$";
const SALT_LEN: usize = 16;

/// Errors raised while hashing or verifying passwords.
#[derive(Debug, thiserror::Error)]
pub enum PasswordError {
    #[error("unsupported password hash format: {0}")]
    Unsupported(String),
}

fn digest(salt: &[u8], password: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(password.as_bytes());
    hasher.finalize().into()
}

/// Hashes `password` with a random salt using SHA-256.
pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    let mut salt = [0u8; SALT_LEN];
    rand::rng().fill(&mut salt);
    let digest = digest(&salt, password);
    let engine = base64::engine::general_purpose::STANDARD;
    Ok(format!(
        "{PREFIX}{}${}",
        engine.encode(salt),
        engine.encode(digest)
    ))
}

/// Verifies `password` against a salted SHA-256 hash.
///
/// Returns `Ok(false)` when the password does not match, and an error only
/// when the stored hash is malformed or uses an unsupported algorithm.
pub fn verify_password(password: &str, encoded: &str) -> Result<bool, PasswordError> {
    let body = encoded.strip_prefix(PREFIX).ok_or_else(|| {
        PasswordError::Unsupported(format!(
            "{encoded}: expected a '{PREFIX}<salt>$<digest>' hash"
        ))
    })?;
    let (salt, expected) = body.split_once('$').ok_or_else(|| {
        PasswordError::Unsupported(format!("{encoded}: missing salt or digest separator"))
    })?;
    let engine = base64::engine::general_purpose::STANDARD;
    let salt = engine
        .decode(salt)
        .map_err(|error| PasswordError::Unsupported(format!("{encoded}: invalid salt: {error}")))?;
    if salt.len() != SALT_LEN {
        return Err(PasswordError::Unsupported(format!(
            "{encoded}: salt must be {SALT_LEN} bytes"
        )));
    }
    let expected = engine.decode(expected).map_err(|error| {
        PasswordError::Unsupported(format!("{encoded}: invalid digest: {error}"))
    })?;
    if expected.len() != 32 {
        return Err(PasswordError::Unsupported(format!(
            "{encoded}: digest must be 32 bytes"
        )));
    }
    let actual = digest(&salt, password);
    let difference = actual
        .iter()
        .zip(&expected)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right));
    Ok(difference == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify() {
        let hash = hash_password("hunter2").unwrap();
        assert!(hash.starts_with("$sha256$"));
        assert!(verify_password("hunter2", &hash).unwrap());
        assert!(!verify_password("hunter3", &hash).unwrap());
    }

    #[test]
    fn hashes_are_salted() {
        let first = hash_password("same").unwrap();
        let second = hash_password("same").unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn rejects_foreign_formats() {
        for encoded in [
            "not-a-hash",
            "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$Z7KX",
            "$sha256$not-base64!$Z7KX",
            "$sha256$c2FsdA$Z7KX",
        ] {
            let error = verify_password("x", encoded).unwrap_err();
            assert!(matches!(error, PasswordError::Unsupported(_)));
        }
    }
}
