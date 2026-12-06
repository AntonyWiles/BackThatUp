//! On-disk object envelope used for chunks and snapshots.
//!
//! ```text
//! offset  size  field
//! 0       4     magic "BTUO"
//! 4       1     format version (1)
//! 5       1     flags: bit 0 = zstd-compressed, bit 1 = encrypted (reserved)
//! 6       ..    payload
//! ```
//!
//! Compression is skipped when it doesn't make the payload smaller (already
//! compressed media, archives...), so a "compressed" repository never stores
//! more than the raw size plus 6 bytes per chunk.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

const MAGIC: &[u8; 4] = b"BTUO";
const VERSION: u8 = 1;
const HEADER: usize = 6;
const FLAG_ZSTD: u8 = 1 << 0;
const KNOWN_FLAGS: u8 = FLAG_ZSTD;
/// Sizes up to this are allocated up front as the frame says; past it (a
/// damaged size, or something huge) the data is streamed instead.
const MAX_OBJECT: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    None,
    Fast,
    Balanced,
    Max,
}

impl Compression {
    /// zstd level, or `None` for no compression.
    ///
    /// Measured on 1 MiB chunks (one thread; backups use one per core):
    /// level 1 runs at 600-800 MB/s, level 3 at 370-460 MB/s and stores 1-5
    /// points less, level 6 halves the speed again for 1-2 points more, and
    /// level 19 manages 6-12 MB/s for another 1-5 points. Hence 1, 3 and 19.
    pub fn level(self) -> Option<i32> {
        match self {
            Compression::None => None,
            Compression::Fast => Some(1),
            Compression::Balanced => Some(3),
            Compression::Max => Some(19),
        }
    }

    /// For new repositories: costs little CPU (the backup reads files far
    /// slower than one core compresses them at this level) and usually saves
    /// a third or more of the space.
    pub const DEFAULT: Compression = Compression::Balanced;

    pub fn as_str(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Fast => "fast",
            Compression::Balanced => "balanced",
            Compression::Max => "max",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "none" => Compression::None,
            "fast" => Compression::Fast,
            "balanced" => Compression::Balanced,
            "max" => Compression::Max,
            _ => return None,
        })
    }
}

/// Wrap `data` in an object envelope, compressing it if that helps.
pub fn encode(data: &[u8], compression: Compression) -> Vec<u8> {
    if let Some(level) = compression.level()
        && let Ok(packed) = zstd::bulk::compress(data, level)
        && packed.len() < data.len()
    {
        return with_header(FLAG_ZSTD, &packed);
    }
    with_header(0, data)
}

fn with_header(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(flags);
    out.extend_from_slice(payload);
    out
}

/// Unwrap an object envelope, returning the original bytes.
pub fn decode(obj: &[u8]) -> Result<Vec<u8>> {
    if obj.len() < HEADER || &obj[..4] != MAGIC {
        return Err(Error::Corrupt(
            "not a BackThatUp object (bad header)".into(),
        ));
    }
    if obj[4] != VERSION {
        return Err(Error::Corrupt(format!(
            "object format version {} is not supported",
            obj[4]
        )));
    }
    let flags = obj[5];
    if flags & !KNOWN_FLAGS != 0 {
        return Err(Error::Corrupt(format!(
            "object uses unsupported features (flags {flags:#04x})"
        )));
    }
    let payload = &obj[HEADER..];
    if flags & FLAG_ZSTD != 0 {
        // Frames written by `encode` carry their size: unpack straight into
        // a buffer of that size, with no stream buffers or regrowing.
        let out = match zstd::zstd_safe::get_frame_content_size(payload) {
            Ok(Some(n)) if n <= MAX_OBJECT => zstd::bulk::decompress(payload, n as usize),
            _ => zstd::decode_all(payload),
        };
        out.map_err(|e| {
            if e.kind() == std::io::ErrorKind::OutOfMemory || e.to_string().contains("memory") {
                Error::Invalid(format!("not enough memory to unpack the backup's data ({e})"))
            } else {
                Error::Corrupt(format!("decompression failed: {e}"))
            }
        })
    } else {
        Ok(payload.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_level() {
        let text = b"the quick brown fox jumps over the lazy dog ".repeat(100);
        for c in [
            Compression::None,
            Compression::Fast,
            Compression::Balanced,
            Compression::Max,
        ] {
            let obj = encode(&text, c);
            assert_eq!(decode(&obj).unwrap(), text, "{c:?}");
            if c == Compression::None {
                assert_eq!(obj.len(), text.len() + HEADER);
            } else {
                assert!(obj.len() < text.len() / 4, "{c:?} should compress");
            }
        }
    }

    #[test]
    fn stores_incompressible_data_raw() {
        // xorshift noise: zstd can't shrink it.
        let mut x = 0x2545F4914F6CDD1Du64;
        let noise: Vec<u8> = (0..10_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let obj = encode(&noise, Compression::Max);
        assert_eq!(obj[5], 0, "should not be flagged compressed");
        assert_eq!(decode(&obj).unwrap(), noise);
    }

    #[test]
    fn rejects_damage() {
        let mut obj = encode(b"hello", Compression::None);
        obj[0] = b'X';
        assert!(decode(&obj).is_err());
        let mut obj = encode(b"hello", Compression::None);
        obj[5] = 0b10; // encrypted flag: not supported yet
        assert!(decode(&obj).is_err());
    }
}
