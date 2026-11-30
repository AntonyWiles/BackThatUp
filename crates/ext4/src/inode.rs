//! On-disk inodes: field decoding (wide uid/gid, 64-bit sizes, timestamps
//! with nanoseconds and epoch bits, huge_file block counts), the in-inode
//! extended attribute area (where inline data keeps its tail as the
//! `system.data` attribute), and directory entry blocks.

use crate::Kind;

pub const FL_ENCRYPT: u32 = 0x800;
pub const FL_HUGE_FILE: u32 = 0x4_0000;
pub const FL_EXTENTS: u32 = 0x8_0000;
pub const FL_INLINE_DATA: u32 = 0x1000_0000;

const XATTR_MAGIC: u32 = 0xEA02_0000;
const XATTR_INDEX_SYSTEM: u8 = 7;

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// One inode's raw bytes (at least 128) and its decoded basics.
#[derive(Debug, Clone)]
pub struct Inode {
    pub raw: Vec<u8>,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub links: u16,
    pub flags: u32,
    pub file_acl: u64,
    /// `i_blocks` as stored (512-byte units unless `FL_HUGE_FILE`).
    pub blocks_raw: u64,
    /// Bytes of the large-inode area in use (0 when absent or corrupt).
    pub extra_isize: usize,
}

impl Inode {
    /// Decode `raw` (the full on-disk inode). `huge_file`: the feature is on.
    pub fn parse(raw: Vec<u8>, huge_file: bool) -> Inode {
        let r = &raw;
        let mut blocks_raw = u64::from(le32(r, 0x1C));
        if huge_file {
            blocks_raw |= u64::from(le16(r, 0x74)) << 32;
        }
        let extra_isize = if r.len() > 128 {
            let e = usize::from(le16(r, 0x80));
            if e.is_multiple_of(4) && 128 + e <= r.len() { e } else { 0 }
        } else {
            0
        };
        Inode {
            mode: le16(r, 0x0),
            uid: u32::from(le16(r, 0x2)) | (u32::from(le16(r, 0x78)) << 16),
            gid: u32::from(le16(r, 0x18)) | (u32::from(le16(r, 0x7A)) << 16),
            size: u64::from(le32(r, 0x4)) | (u64::from(le32(r, 0x6C)) << 32),
            links: le16(r, 0x1A),
            flags: le32(r, 0x20),
            file_acl: u64::from(le32(r, 0x68)) | (u64::from(le16(r, 0x76)) << 32),
            blocks_raw,
            extra_isize,
            raw,
        }
    }

    /// The 60-byte `i_block` area.
    pub fn iblock(&self) -> &[u8] {
        &self.raw[0x28..0x64]
    }

    /// The file type from the mode.
    pub fn kind(&self) -> Kind {
        kind_from_mode(self.mode)
    }

    /// Whether the extra field at `off` (absolute, 4 bytes) is present.
    fn has_extra(&self, off: usize) -> bool {
        off + 4 <= 128 + self.extra_isize
    }

    /// A timestamp in nanoseconds since the epoch: `base` is the seconds
    /// field, `extra` the matching `_extra` field (if the inode has it).
    pub fn time(&self, base: usize, extra: usize) -> i64 {
        let secs = i64::from(le32(&self.raw, base) as i32);
        let (epoch, nsec) = if self.has_extra(extra) {
            let x = le32(&self.raw, extra);
            (i64::from(x & 3), i64::from(x >> 2))
        } else {
            (0, 0)
        };
        let secs = secs + (epoch << 32);
        secs.saturating_mul(1_000_000_000).saturating_add(nsec)
    }

    /// Creation time, when the inode is large enough to hold one.
    pub fn crtime(&self) -> Option<i64> {
        if self.has_extra(0x90) { Some(self.time(0x90, 0x94)) } else { None }
    }

    /// Allocated size in 512-byte units.
    pub fn sectors(&self, block_size: u32) -> u64 {
        if self.flags & FL_HUGE_FILE != 0 {
            self.blocks_raw.saturating_mul(u64::from(block_size / 512))
        } else {
            self.blocks_raw
        }
    }

    /// Whether a symlink keeps its target in `i_block`
    /// (`ext4_inode_is_fast_symlink`).
    pub fn is_fast_symlink(&self, block_size: u32, cluster_bytes: u64) -> bool {
        if self.flags & FL_INLINE_DATA != 0 {
            return false;
        }
        let ea = if self.file_acl != 0 { cluster_bytes >> 9 } else { 0 };
        self.sectors(block_size).saturating_sub(ea) == 0 && self.size < 60
    }

    /// Device numbers (major, minor) of a character or block device.
    pub fn rdev(&self) -> (u32, u32) {
        let b = self.iblock();
        let old = le32(b, 0);
        if old != 0 {
            ((old >> 8) & 0xFF, old & 0xFF)
        } else {
            let new = le32(b, 4);
            ((new & 0xF_FF00) >> 8, (new & 0xFF) | ((new >> 12) & 0xF_FF00))
        }
    }

    /// The value of the in-inode `system.data` attribute (the inline data
    /// past the first 60 bytes), if there is one.
    pub fn inline_tail(&self) -> Option<&[u8]> {
        let r = &self.raw;
        let start = 128 + self.extra_isize;
        if self.extra_isize == 0 || start + 4 > r.len() || le32(r, start) != XATTR_MAGIC {
            return None;
        }
        let base = start + 4;
        let mut p = base;
        while p + 16 <= r.len() {
            if le32(r, p) == 0 {
                break;
            }
            let name_len = usize::from(r[p]);
            let index = r[p + 1];
            let voff = usize::from(le16(r, p + 2));
            let vinum = le32(r, p + 4);
            let vsize = le32(r, p + 8) as usize;
            let name_end = p + 16 + name_len;
            if name_end > r.len() {
                return None;
            }
            if index == XATTR_INDEX_SYSTEM && &r[p + 16..name_end] == b"data" && vinum == 0 {
                let v = base.checked_add(voff)?;
                let e = v.checked_add(vsize)?;
                return r.get(v..e);
            }
            p = (name_end + 3) & !3;
        }
        None
    }
}

/// The file type in a mode.
pub fn kind_from_mode(mode: u16) -> Kind {
    match mode & 0xF000 {
        0x1000 => Kind::Fifo,
        0x2000 => Kind::CharDev,
        0x4000 => Kind::Dir,
        0x6000 => Kind::BlockDev,
        0x8000 => Kind::File,
        0xA000 => Kind::Symlink,
        0xC000 => Kind::Socket,
        _ => Kind::Unknown,
    }
}

/// The file type in a directory entry (`None` when unknown/absent).
pub fn kind_from_dirent(t: u8) -> Option<Kind> {
    Some(match t {
        1 => Kind::File,
        2 => Kind::Dir,
        3 => Kind::CharDev,
        4 => Kind::BlockDev,
        5 => Kind::Fifo,
        6 => Kind::Socket,
        7 => Kind::Symlink,
        _ => return None,
    })
}

/// A directory entry as stored.
#[derive(Debug, Clone)]
pub struct RawEntry {
    pub ino: u32,
    pub name: Vec<u8>,
    pub file_type: u8,
}

/// Parse the linear chain of directory entries in `data` (one directory
/// block, or one inline region). `filetype`: the high byte of `name_len` is
/// a file type. `block_size` matters only for 64 KiB blocks, whose
/// `rec_len` has a special encoding. Unused entries (inode 0, which also
/// covers htree index blocks' fake entries and checksum tails) are skipped.
/// Returns false if the chain is corrupt (entries up to there are kept).
pub fn parse_dirents(data: &[u8], filetype: bool, block_size: u32, out: &mut Vec<RawEntry>) -> bool {
    let mut p = 0;
    while p + 8 <= data.len() {
        let ino = le32(data, p);
        let raw_rec = u32::from(le16(data, p + 4));
        let rec_len = if block_size < 65536 {
            raw_rec
        } else if raw_rec == 65535 || raw_rec == 0 {
            block_size
        } else {
            (raw_rec & 65532) | ((raw_rec & 3) << 16)
        } as usize;
        let (name_len, ft) = if filetype {
            (usize::from(data[p + 6]), data[p + 7])
        } else {
            (usize::from(le16(data, p + 6)), 0)
        };
        if rec_len < 8 || !rec_len.is_multiple_of(4) || rec_len > data.len() - p || 8 + name_len > rec_len {
            return false;
        }
        if ino != 0 && name_len > 0 {
            out.push(RawEntry { ino, name: data[p + 8..p + 8 + name_len].to_vec(), file_type: ft });
        }
        p += rec_len;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirent(ino: u32, name: &[u8], ft: u8, rec_len: u16) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&ino.to_le_bytes());
        v.extend_from_slice(&rec_len.to_le_bytes());
        v.push(name.len() as u8);
        v.push(ft);
        v.extend_from_slice(name);
        v.resize(rec_len as usize, 0);
        v
    }

    #[test]
    fn htree_root_and_node_blocks_yield_only_real_entries() {
        // dx_root: "." (12) and ".." covering the rest of the block.
        let mut root = dirent(2, b".", 2, 12);
        root.extend(dirent(2, b"..", 2, 1024 - 12));
        // Index data inside the ".." entry looks like garbage dirents.
        root[40..44].copy_from_slice(&1234u32.to_le_bytes());
        let mut out = Vec::new();
        assert!(parse_dirents(&root, true, 1024, &mut out));
        assert_eq!(out.len(), 2);
        // dx_node: one fake entry, inode 0, covering the block.
        let mut node = dirent(0, b"", 0, 1024);
        node[20..24].copy_from_slice(&99u32.to_le_bytes());
        out.clear();
        assert!(parse_dirents(&node, true, 1024, &mut out));
        assert!(out.is_empty());
        // A leaf with a checksum tail.
        let mut leaf = dirent(12, b"hello", 1, 1024 - 12);
        leaf.extend(dirent(0, b"", 0xDE, 12));
        out.clear();
        assert!(parse_dirents(&leaf, true, 1024, &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, b"hello");
    }

    #[test]
    fn corrupt_rec_len_stops_without_looping() {
        let mut b = dirent(12, b"a", 1, 12);
        b.extend(dirent(13, b"b", 1, 0));
        b.resize(1024, 0);
        let mut out = Vec::new();
        assert!(!parse_dirents(&b, true, 1024, &mut out));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn rec_len_64k_encoding() {
        let mut b = vec![0u8; 65536];
        b[0..4].copy_from_slice(&11u32.to_le_bytes());
        b[4..6].copy_from_slice(&65535u16.to_le_bytes());
        b[6] = 1;
        b[7] = 1;
        b[8] = b'x';
        let mut out = Vec::new();
        assert!(parse_dirents(&b, true, 65536, &mut out));
        assert_eq!(out.len(), 1);
    }
}
