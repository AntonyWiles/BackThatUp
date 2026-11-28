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

/// Partition and volume metadata recorded for full partition backups.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionInfo {
    /// Mount root, e.g. `C:\`.
    pub mount: String,
    /// Volume GUID path, e.g. `\\?\Volume{...}\`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub volume_guid: String,
    /// Volume label.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Filesystem name (NTFS, ReFS, FAT32, exFAT).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filesystem: String,
    /// Partition table style: `gpt`, `mbr`, `raw`, or `unknown`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub style: String,
    /// Physical disk index (e.g. 0 for Disk 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_number: Option<u32>,
    /// 1-based partition number on the physical disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_number: Option<u32>,
    /// Byte offset of the partition on the physical disk.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub offset: u64,
    /// Total partition size in bytes.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub size: u64,
    /// Bytes per sector (typically 512 or 4096).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub sector_size: u32,
    /// Bytes per cluster (e.g. 4096).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub cluster_size: u32,
    /// GPT partition GUID, or MBR partition type hex.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_id: String,
    /// GPT partition type GUID.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub partition_type: String,
    /// Whether this was the Windows system partition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_system: bool,
}

/// One non-zero block in a raw partition image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBlock {
    /// Byte offset within the partition.
    pub offset: u64,
    /// Uncompressed byte length of this block.
    pub length: u32,
    /// Content-addressed chunk holding this block's bytes.
    pub chunk: ChunkId,
}

/// Raw sector-level partition image layout stored inside a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionImage {
    /// Fixed block size used to slice the partition (typically 1 MiB).
    pub block_size: u32,
    /// Total logical size of the imaged partition in bytes.
    pub total_bytes: u64,
    /// Whether unallocated clusters were skipped via the volume bitmap.
    #[serde(default)]
    pub used_clusters_only: bool,
    /// Bytes skipped because they were unallocated in the volume bitmap.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unallocated_bytes: u64,
    /// Bytes zeroed out because they belonged to excluded files or folders.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub excluded_bytes: u64,
    /// Bytes elided because the block was all zeroes.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub zero_bytes: u64,
    /// Number of excluded files whose clusters were zeroed out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub excluded_files: u64,
    /// Non-zero stored blocks, sorted by offset. Gaps represent zeroes.
    /// Empty when the blocks are in a [`container`](Self::container).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<ImageBlock>,
    /// File name, in the repository's `images/` folder, of the single-file
    /// container holding the blocks. Empty for images stored as chunks.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub container: String,
    /// Blocks in the container.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stored_blocks: u64,
    /// Size of the container file.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stored_bytes: u64,
}

impl PartitionImage {
    /// Number of non-zero blocks stored.
    pub fn block_count(&self) -> u64 {
        if self.container.is_empty() {
            self.blocks.len() as u64
        } else {
            self.stored_blocks
        }
    }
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
    /// Partition and volume metadata, present for full partition backups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<PartitionInfo>,
    /// Raw sector-level partition image blocks, present for raw image backups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<PartitionImage>,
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
    /// Files whose data had gone missing from the repository and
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

    /// True if this snapshot is a full partition backup (either raw image or file-based).
    pub fn is_partition(&self) -> bool {
        self.partition.is_some() || self.image.is_some()
    }

    /// True if this snapshot stores a raw sector-level partition image.
    pub fn is_image(&self) -> bool {
        self.image.is_some()
    }

    /// The image container this snapshot keeps its blocks in, if any.
    pub fn container(&self) -> Option<&str> {
        self.image
            .as_ref()
            .map(|i| i.container.as_str())
            .filter(|c| !c.is_empty())
    }

    /// Every chunk id referenced by this snapshot (file entries and/or raw image blocks).
    pub fn referenced_chunks(&self) -> impl Iterator<Item = ChunkId> + '_ {
        let file_chunks = self.entries.iter().flat_map(|e| e.chunks.iter().copied());
        let image_chunks = self
            .image
            .iter()
            .flat_map(|img| img.blocks.iter().map(|b| b.chunk));
        file_chunks.chain(image_chunks)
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
