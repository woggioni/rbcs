//! Password hashing and verification.
//!
//! Passwords are stored as Argon2id PHC strings, for example:
//!
//! ```text
//! $argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$Z7KX...
//! ```
//!
//! Use `rbcs password` to generate a hash.

use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};

/// Errors raised while hashing or verifying passwords.
#[derive(Debug, thiserror::Error)]
pub enum PasswordError {
    #[error("failed to hash password: {0}")]
    Hash(String),
    #[error("unsupported password hash format: {0}")]
    Unsupported(String),
}

/// Hashes `password` with Argon2id and the default parameters.
pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| PasswordError::Hash(e.to_string()))
}

/// Verifies `password` against an Argon2 PHC hash.
///
/// Returns `Ok(false)` when the password does not match, and an error only
/// when the stored hash is malformed or uses an unsupported algorithm.
pub fn verify_password(password: &str, encoded: &str) -> Result<bool, PasswordError> {
    let parsed = PasswordHash::new(encoded)
        .map_err(|e| PasswordError::Unsupported(format!("{encoded}: {e}")))?;
    match parsed.algorithm.as_str() {
        "argon2id" | "argon2i" | "argon2d" => {}
        other => {
            return Err(PasswordError::Unsupported(format!(
                "algorithm '{other}' is not supported, only Argon2 hashes are accepted"
            )));
        }
    }
    Ok(Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify() {
        let hash = hash_password("hunter2").unwrap();
        assert!(hash.starts_with("$argon2id$"));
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
        let error = verify_password("x", "not-a-hash").unwrap_err();
        assert!(matches!(error, PasswordError::Unsupported(_)));
    }
}
