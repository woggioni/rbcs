//! Key digest algorithms.
//!
//! Cache keys can optionally be hashed before being stored. The algorithm
//! names accepted in configuration files follow the usual OpenSSL/JCA style
//! (`MD5`, `SHA-256`, `SHA3-224`, ...); matching is case-insensitive and
//! ignores `-` and `_` separators.

/// MD5 and the [`Digest`] trait, re-exported for callers that hash a stream
/// incrementally (cache backends deriving the `ETag` of a value).
pub use md5::{Digest, Md5};

use sha1::Sha1;
use sha2::{Sha224, Sha256, Sha384, Sha512, Sha512_224, Sha512_256};
use sha3::{Sha3_224, Sha3_256, Sha3_384, Sha3_512};

use crate::error::ConfigError;

/// Returns the canonical name of a digest algorithm, or `None` when the
/// algorithm is not supported.
pub fn canonical_algorithm(name: &str) -> Option<&'static str> {
    let normalized = name.trim().to_ascii_lowercase().replace(['-', '_'], "");
    Some(match normalized.as_str() {
        "md5" => "MD5",
        "sha1" => "SHA-1",
        "sha224" => "SHA-224",
        "sha256" => "SHA-256",
        "sha384" => "SHA-384",
        "sha512" => "SHA-512",
        "sha512224" => "SHA-512/224",
        "sha512256" => "SHA-512/256",
        "sha3224" => "SHA3-224",
        "sha3256" => "SHA3-256",
        "sha3384" => "SHA3-384",
        "sha3512" => "SHA3-512",
        _ => return None,
    })
}

fn unsupported(name: &str) -> ConfigError {
    ConfigError::Validation(format!(
        "unsupported digest algorithm '{name}'; supported algorithms: \
         MD5, SHA-1, SHA-224, SHA-256, SHA-384, SHA-512, SHA-512/224, SHA-512/256, \
         SHA3-224, SHA3-256, SHA3-384, SHA3-512"
    ))
}

/// Computes the digest of `data` with the named algorithm.
pub fn digest(algorithm: &str, data: &[u8]) -> Result<Vec<u8>, ConfigError> {
    let canonical = canonical_algorithm(algorithm).ok_or_else(|| unsupported(algorithm))?;
    Ok(match canonical {
        "MD5" => Md5::digest(data).to_vec(),
        "SHA-1" => Sha1::digest(data).to_vec(),
        "SHA-224" => Sha224::digest(data).to_vec(),
        "SHA-256" => Sha256::digest(data).to_vec(),
        "SHA-384" => Sha384::digest(data).to_vec(),
        "SHA-512" => Sha512::digest(data).to_vec(),
        "SHA-512/224" => Sha512_224::digest(data).to_vec(),
        "SHA-512/256" => Sha512_256::digest(data).to_vec(),
        "SHA3-224" => Sha3_224::digest(data).to_vec(),
        "SHA3-256" => Sha3_256::digest(data).to_vec(),
        "SHA3-384" => Sha3_384::digest(data).to_vec(),
        "SHA3-512" => Sha3_512::digest(data).to_vec(),
        _ => unreachable!("canonical_algorithm only returns known algorithms"),
    })
}

/// Computes the lowercase hexadecimal digest of `data`.
pub fn digest_hex(algorithm: &str, data: &[u8]) -> Result<String, ConfigError> {
    Ok(hex(&digest(algorithm, data)?))
}

/// Lowercase hexadecimal encoding.
pub fn hex(data: &[u8]) -> String {
    let mut result = String::with_capacity(data.len() * 2);
    for byte in data {
        use std::fmt::Write as _;
        let _ = write!(result, "{byte:02x}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        assert_eq!(
            digest_hex("MD5", b"abc").unwrap(),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            digest_hex("SHA-256", b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            digest_hex("sha3-224", b"abc").unwrap(),
            "e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf"
        );
    }

    #[test]
    fn aliases() {
        for alias in ["sha256", "SHA256", "sha_256", "Sha-256"] {
            assert_eq!(canonical_algorithm(alias), Some("SHA-256"));
        }
        assert!(canonical_algorithm("crc32").is_none());
        assert!(digest("nope", b"x").is_err());
    }
}
