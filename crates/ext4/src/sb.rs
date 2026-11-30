//! The superblock and the group descriptor table: parsing, sanity checks,
//! and the layout rules (which groups carry superblock/GDT backups, where
//! descriptor blocks live under `meta_bg`) that both the descriptor reader
//! and the `BLOCK_UNINIT` bitmap reconstruction need.

use crate::Error;
use crate::crc::{crc16, crc32c};

/// Byte offset of the primary superblock from the start of the partition.
pub const SB_OFFSET: u64 = 1024;
/// Size of the on-disk superblock.
pub const SB_SIZE: usize = 1024;
const MAGIC: u16 = 0xEF53;

pub const COMPAT_HAS_JOURNAL: u32 = 0x4;
pub const COMPAT_SPARSE_SUPER2: u32 = 0x200;

pub const INCOMPAT_FILETYPE: u32 = 0x2;
pub const INCOMPAT_RECOVER: u32 = 0x4;
pub const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
pub const INCOMPAT_META_BG: u32 = 0x10;
pub const INCOMPAT_64BIT: u32 = 0x80;
pub const INCOMPAT_FLEX_BG: u32 = 0x200;
pub const INCOMPAT_CSUM_SEED: u32 = 0x2000;
pub const INCOMPAT_INLINE_DATA: u32 = 0x8000;

pub const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
pub const RO_COMPAT_HUGE_FILE: u32 = 0x8;
pub const RO_COMPAT_GDT_CSUM: u32 = 0x10;
pub const RO_COMPAT_BIGALLOC: u32 = 0x200;
pub const RO_COMPAT_METADATA_CSUM: u32 = 0x400;

/// Group descriptor flags.
pub const BG_INODE_UNINIT: u16 = 0x1;
pub const BG_BLOCK_UNINIT: u16 = 0x2;

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The fields of the superblock this reader uses, already sanity-checked.
#[derive(Debug, Clone)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub first_data_block: u32,
    pub block_size: u32,
    /// Blocks per cluster (1 unless bigalloc).
    pub cluster_ratio: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub inode_size: u16,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub uuid: [u8; 16],
    pub volume_name: [u8; 16],
    pub reserved_gdt_blocks: u16,
    pub journal_inum: u32,
    pub desc_size: u32,
    pub first_meta_bg: u32,
    pub backup_bgs: [u32; 2],
    /// Seed for metadata checksums (`s_checksum_seed` or crc32c of the uuid).
    pub csum_seed: u32,
    /// Whether the stored superblock checksum matched (true without metadata_csum).
    pub csum_ok: bool,
    /// Number of block groups.
    pub groups: u32,
}

impl Superblock {
    /// Parse and check the 1024-byte superblock. `dev_size` bounds the
    /// filesystem size, so every block number below `blocks_count` is a
    /// readable byte offset.
    pub fn parse(b: &[u8], dev_size: u64) -> Result<Superblock, Error> {
        if b.len() < SB_SIZE || le16(b, 0x38) != MAGIC {
            return Err(Error::Corrupt("no ext2/3/4 superblock (bad magic)".into()));
        }
        let log_bs = le32(b, 0x18);
        if log_bs > 6 {
            return Err(Error::Corrupt(format!("block size 1024 << {log_bs} is out of range")));
        }
        let block_size = 1024u32 << log_bs;
        let incompat = le32(b, 0x60);
        let ro_compat = le32(b, 0x64);
        let is64 = incompat & INCOMPAT_64BIT != 0;
        let mut blocks_count = u64::from(le32(b, 0x4));
        if is64 {
            blocks_count |= u64::from(le32(b, 0x150)) << 32;
        }
        let first_data_block = le32(b, 0x14);
        let blocks_per_group = le32(b, 0x20);
        let inodes_per_group = le32(b, 0x28);
        let inodes_count = le32(b, 0x0);
        let cluster_ratio = if ro_compat & RO_COMPAT_BIGALLOC != 0 {
            let log_cs = le32(b, 0x1C);
            if log_cs < log_bs || log_cs - log_bs > 16 {
                return Err(Error::Corrupt(format!("cluster size 1024 << {log_cs} is out of range")));
            }
            1u32 << (log_cs - log_bs)
        } else {
            1
        };
        let bits = u64::from(block_size) * 8;
        if blocks_per_group == 0
            || !blocks_per_group.is_multiple_of(8)
            || u64::from(blocks_per_group) > bits * u64::from(cluster_ratio)
        {
            return Err(Error::Corrupt(format!("{blocks_per_group} blocks per group is out of range")));
        }
        if inodes_per_group == 0 || u64::from(inodes_per_group) > bits {
            return Err(Error::Corrupt(format!("{inodes_per_group} inodes per group is out of range")));
        }
        if first_data_block > 1 || u64::from(first_data_block) >= blocks_count {
            return Err(Error::Corrupt(format!("first data block {first_data_block} is out of range")));
        }
        let dev_blocks = dev_size / u64::from(block_size);
        if blocks_count > dev_blocks {
            return Err(Error::Corrupt(format!(
                "the filesystem says it has {blocks_count} blocks of {block_size} bytes, but the partition only holds {dev_blocks}"
            )));
        }
        let groups64 = (blocks_count - u64::from(first_data_block)).div_ceil(u64::from(blocks_per_group));
        let groups = u32::try_from(groups64).map_err(|_| Error::Corrupt("too many block groups".into()))?;
        if u64::from(inodes_count) > u64::from(groups) * u64::from(inodes_per_group) {
            return Err(Error::Corrupt(format!("{inodes_count} inodes do not fit in {groups} groups")));
        }
        let inode_size = if le32(b, 0x4C) == 0 { 128 } else { le16(b, 0x58) };
        if inode_size < 128 || !inode_size.is_power_of_two() || u32::from(inode_size) > block_size {
            return Err(Error::Corrupt(format!("inode size {inode_size} is out of range")));
        }
        let desc_size = if is64 {
            let d = u32::from(le16(b, 0xFE));
            if d < 64 || !d.is_power_of_two() || d > block_size {
                return Err(Error::Corrupt(format!("group descriptor size {d} is out of range")));
            }
            d
        } else {
            32
        };
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[0x68..0x78]);
        let mut volume_name = [0u8; 16];
        volume_name.copy_from_slice(&b[0x78..0x88]);
        let csum_seed = if incompat & INCOMPAT_CSUM_SEED != 0 { le32(b, 0x270) } else { crc32c(!0, &uuid) };
        let csum_ok = ro_compat & RO_COMPAT_METADATA_CSUM == 0 || crc32c(!0, &b[..0x3FC]) == le32(b, 0x3FC);
        Ok(Superblock {
            inodes_count,
            blocks_count,
            first_data_block,
            block_size,
            cluster_ratio,
            blocks_per_group,
            inodes_per_group,
            inode_size,
            compat: le32(b, 0x5C),
            incompat,
            ro_compat,
            uuid,
            volume_name,
            reserved_gdt_blocks: le16(b, 0xCE),
            journal_inum: le32(b, 0xE0),
            desc_size,
            first_meta_bg: le32(b, 0x104),
            backup_bgs: [le32(b, 0x24C), le32(b, 0x250)],
            csum_seed,
            csum_ok,
            groups,
        })
    }

    /// Group descriptors per descriptor block.
    pub fn desc_per_block(&self) -> u32 {
        self.block_size / self.desc_size
    }

    /// Number of blocks the full descriptor table takes.
    pub fn gdt_blocks(&self) -> u32 {
        self.groups.div_ceil(self.desc_per_block())
    }

    /// Whether group descriptor checksums (and so the UNINIT flags) are in use.
    pub fn has_group_csum(&self) -> bool {
        self.ro_compat & (RO_COMPAT_GDT_CSUM | RO_COMPAT_METADATA_CSUM) != 0
    }

    fn has_meta_bg(&self) -> bool {
        self.incompat & INCOMPAT_META_BG != 0
    }

    /// First block of `group`.
    pub fn group_first_block(&self, group: u32) -> u64 {
        u64::from(group) * u64::from(self.blocks_per_group) + u64::from(self.first_data_block)
    }

    /// Number of blocks in `group` (the last one may be short).
    pub fn blocks_in_group(&self, group: u32) -> u64 {
        let first = self.group_first_block(group);
        (self.blocks_count - first.min(self.blocks_count)).min(u64::from(self.blocks_per_group))
    }

    /// Whether `group` carries a superblock (and so a GDT) backup
    /// (`ext4_bg_has_super`).
    pub fn has_super(&self, group: u32) -> bool {
        if group == 0 {
            return true;
        }
        if self.compat & COMPAT_SPARSE_SUPER2 != 0 {
            return group == self.backup_bgs[0] || group == self.backup_bgs[1];
        }
        if group <= 1 || self.ro_compat & RO_COMPAT_SPARSE_SUPER == 0 {
            return true;
        }
        if group & 1 == 0 {
            return false;
        }
        is_power_of(group, 3) || is_power_of(group, 5) || is_power_of(group, 7)
    }

    /// GDT blocks in a group that is not covered by `meta_bg`
    /// (`ext4_bg_num_gdb_nometa`).
    fn num_gdb_nometa(&self, group: u32) -> u64 {
        if !self.has_super(group) {
            0
        } else if self.has_meta_bg() {
            u64::from(self.first_meta_bg)
        } else {
            u64::from(self.gdt_blocks())
        }
    }

    /// GDT blocks in a `meta_bg` group (`ext4_bg_num_gdb_meta`).
    fn num_gdb_meta(&self, group: u32) -> u64 {
        let dpb = self.desc_per_block();
        let first = group / dpb * dpb;
        let last = first.saturating_add(dpb - 1);
        u64::from(group == first || group == first.saturating_add(1) || group == last)
    }

    /// Blocks at the start of `group` taken by the superblock backup, the
    /// GDT and the reserved GDT blocks (`ext4_num_base_meta_blocks`).
    pub fn base_meta_blocks(&self, group: u32) -> u64 {
        let mut n = u64::from(self.has_super(group));
        let meta_start = u64::from(self.first_meta_bg) * u64::from(self.desc_per_block());
        if !self.has_meta_bg() || u64::from(group) < meta_start {
            if n != 0 {
                n += self.num_gdb_nometa(group);
                n += u64::from(self.reserved_gdt_blocks);
            }
        } else {
            n += self.num_gdb_meta(group);
        }
        n
    }

    /// Block number of descriptor block `i` of the primary table
    /// (`descriptor_loc`).
    pub fn desc_block(&self, i: u32) -> u64 {
        let first = u64::from(self.first_data_block);
        if !self.has_meta_bg() || i < self.first_meta_bg {
            return first + 1 + u64::from(i);
        }
        let bg = u64::from(i) * u64::from(self.desc_per_block());
        let bg32 = u32::try_from(bg).unwrap_or(u32::MAX);
        let mut has = u64::from(self.has_super(bg32));
        if self.block_size == 1024 && first == 0 {
            has += 1;
        }
        bg * u64::from(self.blocks_per_group) + first + has
    }
}

fn is_power_of(mut n: u32, base: u32) -> bool {
    while n > 1 && n.is_multiple_of(base) {
        n /= base;
    }
    n == 1
}

/// One group descriptor.
#[derive(Debug, Clone, Copy, Default)]
pub struct Group {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub free_blocks: u32,
    pub flags: u16,
    /// Whether the stored checksum matched (true when there is none).
    pub csum_ok: bool,
}

impl Group {
    /// Parse descriptor `group` from `d` (`desc_size` bytes).
    pub fn parse(sb: &Superblock, group: u32, d: &[u8]) -> Group {
        let wide = sb.desc_size >= 64;
        let hi32 = |at: usize| if wide { u64::from(le32(d, at)) << 32 } else { 0 };
        let hi16 = |at: usize| if wide { u32::from(le16(d, at)) << 16 } else { 0 };
        let stored = le16(d, 0x1E);
        let csum_ok = if sb.ro_compat & RO_COMPAT_METADATA_CSUM != 0 {
            let mut c = crc32c(sb.csum_seed, &group.to_le_bytes());
            c = crc32c(c, &d[..0x1E]);
            c = crc32c(c, &[0, 0]);
            c = crc32c(c, &d[0x20..]);
            (c & 0xFFFF) as u16 == stored
        } else if sb.ro_compat & RO_COMPAT_GDT_CSUM != 0 {
            let mut c = crc16(!0, &sb.uuid);
            c = crc16(c, &group.to_le_bytes());
            c = crc16(c, &d[..0x1E]);
            if wide {
                c = crc16(c, &d[0x20..]);
            }
            c == stored
        } else {
            true
        };
        Group {
            block_bitmap: u64::from(le32(d, 0x0)) | hi32(0x20),
            inode_bitmap: u64::from(le32(d, 0x4)) | hi32(0x24),
            inode_table: u64::from(le32(d, 0x8)) | hi32(0x28),
            free_blocks: u32::from(le16(d, 0xC)) | hi16(0x2C),
            flags: le16(d, 0x12),
            csum_ok,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb() -> Superblock {
        Superblock {
            inodes_count: 0,
            blocks_count: 32768 * 100,
            first_data_block: 0,
            block_size: 4096,
            cluster_ratio: 1,
            blocks_per_group: 32768,
            inodes_per_group: 8192,
            inode_size: 256,
            compat: 0,
            incompat: 0,
            ro_compat: RO_COMPAT_SPARSE_SUPER,
            uuid: [0; 16],
            volume_name: [0; 16],
            reserved_gdt_blocks: 10,
            journal_inum: 8,
            desc_size: 32,
            first_meta_bg: 0,
            backup_bgs: [0; 2],
            csum_seed: 0,
            csum_ok: true,
            groups: 100,
        }
    }

    #[test]
    fn sparse_super_groups() {
        let s = sb();
        let with: Vec<u32> = (0..100).filter(|&g| s.has_super(g)).collect();
        assert_eq!(with, vec![0, 1, 3, 5, 7, 9, 25, 27, 49, 81]);
        let mut s2 = s.clone();
        s2.compat |= COMPAT_SPARSE_SUPER2;
        s2.backup_bgs = [1, 99];
        let with: Vec<u32> = (0..100).filter(|&g| s2.has_super(g)).collect();
        assert_eq!(with, vec![0, 1, 99]);
    }

    #[test]
    fn meta_bg_layout() {
        let mut s = sb();
        s.incompat |= INCOMPAT_META_BG;
        s.first_meta_bg = 1;
        s.reserved_gdt_blocks = 0;
        // 128 descriptors per block: block 0 is classic, block 1 lives in group 128.
        s.groups = 300;
        s.blocks_count = 32768 * 300;
        assert_eq!(s.desc_block(0), 1);
        assert_eq!(s.desc_block(1), 128 * 32768);
        assert_eq!(s.desc_block(2), 256 * 32768);
        // Group 129 (no super, second of its meta group) holds a GDT copy.
        assert_eq!(s.base_meta_blocks(129), 1);
        assert_eq!(s.base_meta_blocks(130), 0);
        assert_eq!(s.base_meta_blocks(255), 1);
        // Group 0: superblock + first_meta_bg GDT blocks.
        assert_eq!(s.base_meta_blocks(0), 2);
    }
}
