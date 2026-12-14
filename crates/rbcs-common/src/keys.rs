//! Cache key mapping shared by the storage backends.
//!
//! A logical key is optionally prefixed and/or hashed before being used as a
//! storage key. When a digest algorithm is configured the key is stored as a
//! lowercase hexadecimal digest, otherwise it is used verbatim (prefixed).

use crate::digest;

/// Maps logical cache keys to storage keys.
#[derive(Clone, Debug)]
pub struct KeyMapper {
    prefix: Option<String>,
    digest: Option<String>,
}

impl KeyMapper {
    pub fn new(prefix: Option<String>, digest: Option<&String>) -> Self {
        Self {
            prefix,
            digest: digest.cloned(),
        }
    }

    /// Maps `key` to its storage representation.
    pub fn map(&self, key: &str) -> String {
        let prefixed = match &self.prefix {
            Some(prefix) => format!("{key}{prefix}"),
            None => key.to_string(),
        };
        match &self.digest {
            Some(algorithm) => digest::hex(
                &digest::digest(algorithm, prefixed.as_bytes())
                    .expect("digest algorithm is validated at configuration time"),
            ),
            None => prefixed,
        }
    }

    /// Returns `true` when keys are stored as-is (no digest configured).
    pub fn is_identity(&self) -> bool {
        self.digest.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_mapping() {
        let mapper = KeyMapper::new(None, None);
        assert_eq!(mapper.map("some/key"), "some/key");
        assert!(mapper.is_identity());
    }

    #[test]
    fn prefix_is_appended_like_the_original_server() {
        let mapper = KeyMapper::new(Some(":rbcs".to_string()), None);
        assert_eq!(mapper.map("key"), "key:rbcs");
    }

    #[test]
    fn digest_mapping() {
        let mapper = KeyMapper::new(None, Some(&"SHA-256".to_string()));
        assert_eq!(
            mapper.map("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(!mapper.is_identity());
    }
}
