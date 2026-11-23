//! Snapshot model: what one backup run saw.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ignore::Ignore;

/// BLAKE3 hash of a chunk's plaintext. Also its file name in the repository.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkId(pub [u8; 32]);

impl ChunkId {
    pub fn of(data: &[u8]) -> Self {
        ChunkId(*blake3::hash(data).as_bytes())
    }

    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 64 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(ChunkId(out))
    }
}

impl fmt::Debug for ChunkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChunkId({})", &self.to_hex()[..12])
    }
}

impl fmt::Display for ChunkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for ChunkId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ChunkId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ChunkId::from_hex(&s).ok_or_else(|| serde::de::Error::custom("invalid chunk id"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dir,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Path relative to the snapshot source, `/`-separated.
    pub path: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub size: u64,
    /// Last-modified time, nanoseconds since the Unix epoch.
    #[serde(default)]
    pub mtime_ns: i64,
    /// Windows file attributes (read-only, hidden, system...).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub attrs: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ChunkId>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    /// Unix seconds when the backup started.
    pub time: u64,
    /// The same, in nanoseconds, so two snapshots in one second still sort
    /// correctly. 0 in snapshots made before this field existed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub time_ns: u64,
    pub host: String,
    /// Absolute path that was backed up.
    pub source: String,
    /// The files were read from a Volume Shadow Copy, so they are all as
    /// they were at one instant, open and locked files included.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vss: bool,
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// Files and folders left out by ignore rules.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub excluded: u64,
    /// The ignore rules this backup used.
    #[serde(default, skip_serializing_if = "Ignore::is_empty")]
    pub ignore: Ignore,
    /// Paths that were skipped, with the reason (locked, access denied...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Unchanged files whose data had gone missing from the repository and
    /// was stored again (see `backup::Stats::restored_files`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restored: Vec<String>,
    pub entries: Vec<Entry>,
}

impl Snapshot {
    /// Sort key: when the backup started, as precisely as is known.
    pub fn order(&self) -> u128 {
        if self.time_ns > 0 {
            self.time_ns as u128
        } else {
            self.time as u128 * 1_000_000_000
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let id = ChunkId::of(b"abc");
        assert_eq!(ChunkId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(ChunkId::from_hex("zz"), None);
        // Known BLAKE3 test vector for "abc".
        assert!(id.to_hex().starts_with("6437b3ac38465133"));
    }
}
