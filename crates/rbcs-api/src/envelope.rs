//! Versioned binary envelope for stored cache values.
//!
//! All cache backends store values with the same layout:
//!
//! ```text
//! magic "RBCS" (4 bytes) | version (1 byte) | flags (1 byte)
//! | metadata length (u32 LE) | metadata (postcard) | payload
//! ```
//!
//! The payload is optionally zlib-compressed; the flag in the header tells
//! which representation is used. The envelope makes stored values
//! self-describing and allows the format to evolve.

use crate::{CacheError, CacheValueMetadata};

/// Magic bytes at the start of every stored value.
pub const MAGIC: &[u8; 4] = b"RBCS";
/// Current envelope version.
pub const VERSION: u8 = 1;
/// Flag bit set when the payload is zlib-compressed.
pub const FLAG_COMPRESSED: u8 = 1;
/// Size of the fixed envelope header.
pub const HEADER_LEN: usize = 4 + 1 + 1 + 4;
/// Maximum accepted metadata size.
pub const MAX_METADATA_LEN: u32 = 1 << 20;
/// ETag placeholder with the same encoded length as any real one, for headers
/// that must be written before the value's digest is known and are rewritten
/// in place afterwards.
pub const PLACEHOLDER_ETAG: &str = "00000000000000000000000000000000";

/// Decoded envelope header.
#[derive(Debug)]
pub struct Header {
    pub metadata: CacheValueMetadata,
    pub compressed: bool,
    /// Number of bytes occupied by the header itself.
    pub len: usize,
}

/// Encodes the envelope header for `metadata`.
pub fn encode_header(
    metadata: &CacheValueMetadata,
    compressed: bool,
) -> Result<Vec<u8>, CacheError> {
    let metadata_bytes = postcard::to_allocvec(metadata)
        .map_err(|e| CacheError::backend(format!("failed to serialize metadata: {e}")))?;
    if metadata_bytes.len() as u32 > MAX_METADATA_LEN {
        return Err(CacheError::backend("cache metadata is too large"));
    }
    let mut header = Vec::with_capacity(HEADER_LEN + metadata_bytes.len());
    header.extend_from_slice(MAGIC);
    header.push(VERSION);
    header.push(u8::from(compressed));
    header.extend_from_slice(&(metadata_bytes.len() as u32).to_le_bytes());
    header.extend_from_slice(&metadata_bytes);
    Ok(header)
}

/// Decodes an envelope header from the beginning of `bytes`.
pub fn decode_header(bytes: &[u8]) -> Result<Header, CacheError> {
    let metadata_len = peek_metadata_len(bytes)?;
    let header_len = HEADER_LEN + metadata_len as usize;
    if bytes.len() < header_len {
        return Err(CacheError::backend(
            "corrupt cache value: truncated metadata",
        ));
    }
    decode_metadata(&bytes[HEADER_LEN..header_len]).map(|metadata| Header {
        metadata,
        compressed: bytes[5] & FLAG_COMPRESSED != 0,
        len: header_len,
    })
}

/// Metadata layout used before the `etag` field existed.
#[derive(serde::Deserialize)]
struct LegacyMetadata {
    content_disposition: Option<String>,
    mime_type: Option<String>,
}

fn decode_metadata(bytes: &[u8]) -> Result<CacheValueMetadata, CacheError> {
    if let Ok(metadata) = postcard::from_bytes(bytes) {
        return Ok(metadata);
    }
    // Values written before the `etag` field existed. postcard ignores trailing
    // bytes, so the old layout is only accepted when it covers all of `bytes`.
    match postcard::take_from_bytes(bytes)
        .ok()
        .filter(|(_, rest)| rest.is_empty())
    {
        Some((
            LegacyMetadata {
                content_disposition,
                mime_type,
            },
            _,
        )) => Ok(CacheValueMetadata::new(content_disposition, mime_type)),
        None => Err(CacheError::backend(
            "corrupt cache value: unknown metadata layout",
        )),
    }
}

/// Validates the fixed part of an envelope header and returns the metadata
/// length. `prefix` must contain at least [`HEADER_LEN`] bytes.
pub fn peek_metadata_len(prefix: &[u8]) -> Result<u32, CacheError> {
    if prefix.len() < HEADER_LEN {
        return Err(CacheError::backend("corrupt cache value: truncated header"));
    }
    if &prefix[..4] != MAGIC {
        return Err(CacheError::backend("corrupt cache value: bad magic"));
    }
    if prefix[4] != VERSION {
        return Err(CacheError::backend(format!(
            "unsupported cache value version {}",
            prefix[4]
        )));
    }
    let metadata_len = u32::from_le_bytes([prefix[6], prefix[7], prefix[8], prefix[9]]);
    if metadata_len > MAX_METADATA_LEN {
        return Err(CacheError::backend(
            "corrupt cache value: metadata too large",
        ));
    }
    Ok(metadata_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let metadata = CacheValueMetadata::new(Some("inline".into()), Some("text/plain".into()));
        let header = encode_header(&metadata, true).unwrap();
        let decoded = decode_header(&header).unwrap();
        assert!(decoded.compressed);
        assert_eq!(decoded.metadata, metadata);
        assert_eq!(decoded.len, header.len());
    }

    #[test]
    fn rejects_corruption() {
        assert!(decode_header(b"nope").is_err());
        assert!(decode_header(b"RBCS\x01\x00\x00\x00\x00\x00").is_err());
        let mut valid = encode_header(&CacheValueMetadata::default(), false).unwrap();
        valid[0] = b'X';
        assert!(decode_header(&valid).is_err());
    }

    #[test]
    fn decodes_values_written_before_etags() {
        #[derive(serde::Serialize)]
        struct Legacy {
            content_disposition: Option<String>,
            mime_type: Option<String>,
        }
        let mut header = b"RBCS\x01\x00".to_vec();
        let metadata = postcard::to_allocvec(&Legacy {
            content_disposition: Some("inline".into()),
            mime_type: Some("text/plain".into()),
        })
        .unwrap();
        header.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
        header.extend_from_slice(&metadata);

        let decoded = decode_header(&header).unwrap();
        assert_eq!(
            decoded.metadata,
            CacheValueMetadata::new(Some("inline".into()), Some("text/plain".into()))
        );
    }

    #[test]
    fn truncated_etag_is_not_mistaken_for_a_legacy_value() {
        let metadata = CacheValueMetadata {
            etag: Some(PLACEHOLDER_ETAG.to_owned()),
            ..Default::default()
        };
        let header = encode_header(&metadata, false).unwrap();
        assert!(decode_header(&header[..header.len() - 1]).is_err());
    }

    #[test]
    fn placeholder_etag_keeps_the_header_length() {
        let mut metadata = CacheValueMetadata::new(Some("inline".into()), None);
        metadata.etag = Some(PLACEHOLDER_ETAG.to_owned());
        let placeholder = encode_header(&metadata, true).unwrap();
        metadata.etag = Some("5eb63bbbe01eeed093cb22bb8f5acdc3".to_owned());
        assert_eq!(
            placeholder.len(),
            encode_header(&metadata, true).unwrap().len()
        );
    }
}
