//! AWS Signature Version 4 signing for S3 object requests.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::SystemTime;

use sha2::{Digest as _, Sha256};

/// SHA-256 of an empty payload, used for requests without a body.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Computes the `Authorization` header of a request following AWS Signature
/// Version 4.
#[derive(Clone, Debug)]
pub struct SigV4Signer {
    access_key: String,
    secret_key: String,
    region: String,
}

impl SigV4Signer {
    pub fn new(access_key: String, secret_key: String, region: String) -> Self {
        Self {
            access_key,
            secret_key,
            region,
        }
    }

    /// Computes the `Authorization` header value.
    ///
    /// `path` is the request target as sent on the wire. `headers` must use
    /// lowercase names and include `host`, `x-amz-date` and
    /// `x-amz-content-sha256`.
    pub fn authorization_header(
        &self,
        method: &str,
        path: &str,
        headers: &BTreeMap<String, String>,
    ) -> String {
        let amz_date = headers.get("x-amz-date").map(String::as_str).unwrap_or("");
        let date_stamp = amz_date.get(..8).unwrap_or("");
        let payload_hash = headers
            .get("x-amz-content-sha256")
            .map(String::as_str)
            .unwrap_or("");

        let mut canonical = String::new();
        canonical.push_str(method);
        canonical.push('\n');
        canonical.push_str(path);
        canonical.push_str("\n\n");
        for (name, value) in headers {
            canonical.push_str(name);
            canonical.push(':');
            canonical.push_str(value.trim());
            canonical.push('\n');
        }
        canonical.push('\n');

        let mut signed_headers = String::new();
        for (index, name) in headers.keys().enumerate() {
            if index > 0 {
                signed_headers.push(';');
            }
            signed_headers.push_str(name);
        }
        canonical.push_str(&signed_headers);
        canonical.push('\n');
        canonical.push_str(payload_hash);

        let scope = format!("{date_stamp}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical.as_bytes())
        );

        let k_secret = format!("AWS4{}", self.secret_key);
        let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, self.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature =
            rbcs_common::digest::hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key
        )
    }
}

/// Computes the lowercase hexadecimal SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    rbcs_common::digest::hex(&Sha256::digest(data))
}

/// Formats `time` as an AWS SigV4 timestamp (`YYYYMMDDTHHMMSSZ`, UTC).
pub fn format_amz_date(time: SystemTime) -> String {
    humantime::format_rfc3339_seconds(time)
        .to_string()
        .replace(['-', ':'], "")
}

/// Encodes an S3 object key for the request path following AWS SigV4 URI rules
/// (preserving `/` as path separator).
pub fn encode_key(key: &str) -> String {
    let mut encoded = String::with_capacity(key.len());
    for byte in key.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(byte as char);
            }
            other => {
                let _ = write!(encoded, "%{other:02X}");
            }
        }
    }
    encoded
}

/// RFC 2104 HMAC-SHA256.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_LEN: usize = 64;
    let mut key_block = [0u8; BLOCK_LEN];
    if key.len() > BLOCK_LEN {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5cu8; BLOCK_LEN];
    for i in 0..BLOCK_LEN {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn matches_the_example_of_the_aws_documentation() {
        // Worked example from the AWS S3 Developer Guide.
        let signer = SigV4Signer::new(
            "AKIAIOSFODNN7EXAMPLE".to_string(),
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            "us-east-1".to_string(),
        );
        let headers = BTreeMap::from([
            (
                "host".to_string(),
                "examplebucket.s3.amazonaws.com".to_string(),
            ),
            ("range".to_string(), "bytes=0-9".to_string()),
            ("x-amz-content-sha256".to_string(), EMPTY_SHA256.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ]);
        let result = signer.authorization_header("GET", "/test.txt", &headers);
        assert_eq!(
            result,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn hmac_handles_long_keys() {
        // RFC 4231 test case 6: 131-byte key of 0xaa.
        let key = [0xaau8; 131];
        let data = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_eq!(
            rbcs_common::digest::hex(&hmac_sha256(&key, data)),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn encodes_keys_preserving_slashes() {
        assert_eq!(
            encode_key("some key/with+chars~1.2_3-4"),
            "some%20key/with%2Bchars~1.2_3-4"
        );
    }

    #[test]
    fn formats_amz_date() {
        assert_eq!(format_amz_date(UNIX_EPOCH), "19700101T000000Z");
        // 2013-05-24T00:00:00Z
        let t = UNIX_EPOCH + Duration::from_secs(1_369_353_600);
        assert_eq!(format_amz_date(t), "20130524T000000Z");
    }
}
