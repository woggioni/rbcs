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
    let metadata: CacheValueMetadata = postcard::from_bytes(&bytes[HEADER_LEN..header_len])
        .map_err(|e| CacheError::backend(format!("corrupt cache value: {e}")))?;
    Ok(Header {
        metadata,
        compressed: bytes[5] & FLAG_COMPRESSED != 0,
        len: header_len,
    })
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
}
