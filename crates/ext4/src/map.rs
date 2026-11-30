//! Logical-to-physical block mapping for both inode layouts:
//!
//! - extent trees (ext4): a B-tree rooted in `i_block`, any depth up to 5;
//! - classic block maps (ext2/3): 12 direct pointers, then single, double
//!   and triple indirect blocks; a zero pointer at any level is a hole.
//!
//! Each lookup answers with a [`Run`]: how many blocks from the asked one
//! on are contiguous on disk (or all holes), so a caller can turn one
//! extent into one big read. Lookups follow a single root-to-leaf path and
//! the extent tree's depth must drop by exactly one per level, so a corrupt
//! tree that points back at itself is reported instead of looping. Every
//! physical block number is checked against the filesystem size.

use std::sync::Arc;

use crate::Error;

/// Reads one filesystem block (through the journal overlay and cache).
pub type BlockReader<'a> = dyn FnMut(u64) -> Result<Arc<[u8]>, Error> + 'a;

/// A stretch of logical blocks with a uniform mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// First physical block, or `None` for a hole or an unwritten extent
    /// (both read as zeroes).
    pub phys: Option<u64>,
    /// Number of blocks, at least 1.
    pub len: u64,
}

const EXTENT_MAGIC: u16 = 0xF30A;
const MAX_DEPTH: u16 = 5;
/// Extent logical block numbers are 32-bit.
const EXTENT_LIMIT: u64 = 1 << 32;
/// A hole past everything a block map can address.
const FOREVER: u64 = u64::MAX / 2;

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn check_phys(start: u64, len: u64, blocks: u64) -> Result<(), Error> {
    if start == 0 || start >= blocks || len > blocks - start {
        return Err(Error::Corrupt(format!(
            "block run {start}+{len} is outside the filesystem ({blocks} blocks)"
        )));
    }
    Ok(())
}

/// Map `lblk` through the extent tree whose root is `root` (`i_block`, 60
/// bytes). `blocks` is the filesystem size in blocks.
pub fn extent_map(root: &[u8], lblk: u64, blocks: u64, read: &mut BlockReader) -> Result<Run, Error> {
    if lblk >= EXTENT_LIMIT {
        return Ok(Run { phys: None, len: FOREVER });
    }
    let mut node: Arc<[u8]> = Arc::from(root);
    // Logical blocks at or after `limit` belong to a later sibling subtree.
    let mut limit = EXTENT_LIMIT;
    let mut want_depth: Option<u16> = None;
    let hole = |end: u64| Ok(Run { phys: None, len: end.max(lblk + 1) - lblk });
    loop {
        let n = &node[..];
        if n.len() < 12 || le16(n, 0) != EXTENT_MAGIC {
            return Err(Error::Corrupt("bad extent header magic".into()));
        }
        let entries = usize::from(le16(n, 2));
        let max = usize::from(le16(n, 4));
        let depth = le16(n, 6);
        if entries > max || 12 + max * 12 > n.len() {
            return Err(Error::Corrupt(format!("extent node with {entries}/{max} entries does not fit")));
        }
        if depth > MAX_DEPTH || want_depth.is_some_and(|d| d != depth) {
            return Err(Error::Corrupt(format!(
                "extent node depth {depth} where {} was expected (loop in the extent tree?)",
                want_depth.unwrap_or(MAX_DEPTH)
            )));
        }
        let e = |i: usize| &n[12 + i * 12..24 + i * 12];
        if depth == 0 {
            for i in 0..entries {
                let x = e(i);
                let start = u64::from(le32(x, 0));
                let raw_len = le16(x, 4);
                let (len, unwritten) =
                    if raw_len > 32768 { (u64::from(raw_len - 32768), true) } else { (u64::from(raw_len), false) };
                if len == 0 {
                    continue;
                }
                if lblk < start {
                    return hole(start.min(limit));
                }
                if lblk < start + len {
                    let pstart = u64::from(le32(x, 8)) | (u64::from(le16(x, 6)) << 32);
                    check_phys(pstart, len, blocks)?;
                    let run_len = (start + len).min(limit).max(lblk + 1) - lblk;
                    let phys = if unwritten { None } else { Some(pstart + (lblk - start)) };
                    return Ok(Run { phys, len: run_len });
                }
            }
            return hole(limit);
        }
        // Index node: the last entry starting at or before lblk.
        let mut pick = None;
        for i in 0..entries {
            if u64::from(le32(e(i), 0)) <= lblk {
                pick = Some(i);
            } else {
                break;
            }
        }
        let Some(i) = pick else {
            let first = if entries > 0 { u64::from(le32(e(0), 0)) } else { limit };
            return hole(first.min(limit));
        };
        if i + 1 < entries {
            limit = limit.min(u64::from(le32(e(i + 1), 0)));
        }
        let x = e(i);
        let child = u64::from(le32(x, 4)) | (u64::from(le16(x, 8)) << 32);
        check_phys(child, 1, blocks)?;
        want_depth = Some(depth - 1);
        node = read(child)?;
    }
}

/// Map `lblk` through a classic block map. `iblock` is `i_block` (60
/// bytes), `bs` the block size.
pub fn block_map(iblock: &[u8], lblk: u64, bs: u32, blocks: u64, read: &mut BlockReader) -> Result<Run, Error> {
    let ptrs: Vec<u32> = (0..15).map(|i| le32(iblock, i * 4)).collect();
    if lblk < 12 {
        return run_in(&ptrs[..12], lblk as usize, blocks);
    }
    let p = u64::from(bs / 4);
    let mut rel = lblk - 12;
    let (mut ptr, mut span) = if rel < p {
        (ptrs[12], p)
    } else {
        rel -= p;
        if rel < p * p {
            (ptrs[13], p * p)
        } else {
            rel -= p * p;
            if rel < p * p * p {
                (ptrs[14], p * p * p)
            } else {
                return Ok(Run { phys: None, len: FOREVER });
            }
        }
    };
    loop {
        if ptr == 0 {
            return Ok(Run { phys: None, len: span - rel });
        }
        check_phys(u64::from(ptr), 1, blocks)?;
        let blk = read(u64::from(ptr))?;
        let child = span / p;
        let idx = (rel / child) as usize;
        if child == 1 {
            let arr: Vec<u32> = (0..p as usize).map(|i| le32(&blk, i * 4)).collect();
            return run_in(&arr, idx, blocks);
        }
        ptr = le32(&blk, idx * 4);
        rel %= child;
        span = child;
    }
}

/// Collects the physical blocks a file owns, with a budget so that a
/// corrupt tree whose nodes share children cannot blow up: a file can never
/// own more blocks than the filesystem has.
pub struct Owned<'a, 'b> {
    pub blocks: u64,
    pub read: &'a mut BlockReader<'b>,
    pub out: Vec<(u64, u64)>,
    budget: u64,
}

impl<'a, 'b> Owned<'a, 'b> {
    /// Start collecting for a filesystem of `blocks` blocks.
    pub fn new(blocks: u64, read: &'a mut BlockReader<'b>) -> Owned<'a, 'b> {
        Owned { blocks, read, out: Vec::new(), budget: blocks.saturating_mul(2).max(1024) }
    }

    fn take(&mut self, start: u64, len: u64) -> Result<(), Error> {
        check_phys(start, len, self.blocks)?;
        self.budget = self
            .budget
            .checked_sub(len.max(1))
            .ok_or_else(|| Error::Corrupt("file owns more blocks than the filesystem has (shared tree nodes?)".into()))?;
        match self.out.last_mut() {
            Some((s, l)) if *s + *l == start => *l += len,
            _ => self.out.push((start, len)),
        }
        Ok(())
    }

    /// Every block of an extent tree: leaves' extents (unwritten ones too,
    /// they are allocated) and the index/leaf node blocks.
    pub fn extents(&mut self, root: &[u8]) -> Result<(), Error> {
        self.extent_node(Arc::from(root), None)
    }

    fn extent_node(&mut self, node: Arc<[u8]>, want_depth: Option<u16>) -> Result<(), Error> {
        let n = &node[..];
        if n.len() < 12 || le16(n, 0) != EXTENT_MAGIC {
            return Err(Error::Corrupt("bad extent header magic".into()));
        }
        let entries = usize::from(le16(n, 2));
        let max = usize::from(le16(n, 4));
        let depth = le16(n, 6);
        if entries > max || 12 + max * 12 > n.len() {
            return Err(Error::Corrupt(format!("extent node with {entries}/{max} entries does not fit")));
        }
        if depth > MAX_DEPTH || want_depth.is_some_and(|d| d != depth) {
            return Err(Error::Corrupt(format!("extent node depth {depth} is wrong (loop in the extent tree?)")));
        }
        for i in 0..entries {
            let x = &n[12 + i * 12..24 + i * 12];
            if depth == 0 {
                let raw = le16(x, 4);
                let len = u64::from(if raw > 32768 { raw - 32768 } else { raw });
                if len > 0 {
                    let p = u64::from(le32(x, 8)) | (u64::from(le16(x, 6)) << 32);
                    self.take(p, len)?;
                }
            } else {
                let child = u64::from(le32(x, 4)) | (u64::from(le16(x, 8)) << 32);
                self.take(child, 1)?;
                let blk = (self.read)(child)?;
                self.extent_node(blk, Some(depth - 1))?;
            }
        }
        Ok(())
    }

    /// Every block of a classic block map: data and indirect blocks.
    pub fn block_map(&mut self, iblock: &[u8]) -> Result<(), Error> {
        for i in 0..15 {
            let p = u64::from(le32(iblock, i * 4));
            if p != 0 {
                let level = i.saturating_sub(11) as u32;
                self.indirect(p, level)?;
            }
        }
        Ok(())
    }

    fn indirect(&mut self, p: u64, level: u32) -> Result<(), Error> {
        self.take(p, 1)?;
        if level == 0 {
            return Ok(());
        }
        let blk = (self.read)(p)?;
        for k in 0..blk.len() / 4 {
            let c = u64::from(le32(&blk, k * 4));
            if c != 0 {
                self.indirect(c, level - 1)?;
            }
        }
        Ok(())
    }
}

/// The run starting at `arr[idx]` within one array of block pointers.
fn run_in(arr: &[u32], idx: usize, blocks: u64) -> Result<Run, Error> {
    let first = arr[idx];
    let rest = &arr[idx + 1..];
    if first == 0 {
        let n = 1 + rest.iter().take_while(|&&x| x == 0).count();
        return Ok(Run { phys: None, len: n as u64 });
    }
    let mut n = 1u64;
    for &x in rest {
        if u64::from(x) != u64::from(first) + n {
            break;
        }
        n += 1;
    }
    check_phys(u64::from(first), n, blocks)?;
    Ok(Run { phys: Some(u64::from(first)), len: n })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn header(entries: u16, max: u16, depth: u16) -> Vec<u8> {
        let mut h = vec![0u8; 12];
        h[0..2].copy_from_slice(&EXTENT_MAGIC.to_le_bytes());
        h[2..4].copy_from_slice(&entries.to_le_bytes());
        h[4..6].copy_from_slice(&max.to_le_bytes());
        h[6..8].copy_from_slice(&depth.to_le_bytes());
        h
    }
    fn leaf(start: u32, len: u16, phys: u64) -> Vec<u8> {
        let mut x = Vec::new();
        x.extend_from_slice(&start.to_le_bytes());
        x.extend_from_slice(&len.to_le_bytes());
        x.extend_from_slice(&((phys >> 32) as u16).to_le_bytes());
        x.extend_from_slice(&(phys as u32).to_le_bytes());
        x
    }
    fn index(start: u32, child: u64) -> Vec<u8> {
        let mut x = Vec::new();
        x.extend_from_slice(&start.to_le_bytes());
        x.extend_from_slice(&(child as u32).to_le_bytes());
        x.extend_from_slice(&((child >> 32) as u16).to_le_bytes());
        x.extend_from_slice(&[0, 0]);
        x
    }
    fn pad(mut v: Vec<u8>, n: usize) -> Vec<u8> {
        v.resize(n, 0);
        v
    }

    #[test]
    fn leaf_root_runs_holes_and_unwritten() {
        let mut root = header(2, 4, 0);
        root.extend(leaf(0, 10, 1000));
        root.extend(leaf(20, 32768 + 5, 2000));
        let root = pad(root, 60);
        let mut rd = |_b: u64| -> Result<Arc<[u8]>, Error> { panic!("no reads expected") };
        assert_eq!(extent_map(&root, 3, 1 << 20, &mut rd).unwrap(), Run { phys: Some(1003), len: 7 });
        assert_eq!(extent_map(&root, 12, 1 << 20, &mut rd).unwrap(), Run { phys: None, len: 8 });
        assert_eq!(extent_map(&root, 21, 1 << 20, &mut rd).unwrap(), Run { phys: None, len: 4 });
        assert_eq!(extent_map(&root, 25, 1 << 20, &mut rd).unwrap().phys, None);
        // Outside the filesystem.
        assert!(extent_map(&root, 0, 1005, &mut rd).is_err());
    }

    #[test]
    fn index_node_bounds_holes_and_detects_loops() {
        let mut blocks: HashMap<u64, Arc<[u8]>> = HashMap::new();
        let mut l1 = header(1, 340, 0);
        l1.extend(leaf(0, 4, 500));
        blocks.insert(50, Arc::from(pad(l1, 4096)));
        let mut l2 = header(1, 340, 0);
        l2.extend(leaf(100, 4, 600));
        blocks.insert(51, Arc::from(pad(l2, 4096)));
        let mut root = header(2, 4, 1);
        root.extend(index(0, 50));
        root.extend(index(100, 51));
        let root = pad(root, 60);
        let mut rd = |b: u64| blocks.get(&b).cloned().ok_or_else(|| Error::Corrupt("missing".into()));
        assert_eq!(extent_map(&root, 1, 1 << 20, &mut rd).unwrap(), Run { phys: Some(501), len: 3 });
        // The hole after the first leaf stops where the second subtree starts.
        assert_eq!(extent_map(&root, 10, 1 << 20, &mut rd).unwrap(), Run { phys: None, len: 90 });
        assert_eq!(extent_map(&root, 102, 1 << 20, &mut rd).unwrap(), Run { phys: Some(602), len: 2 });

        // A node that points to itself: same depth again.
        let mut selfref = header(1, 340, 1);
        selfref.extend(index(0, 70));
        let mut blocks2: HashMap<u64, Arc<[u8]>> = HashMap::new();
        blocks2.insert(70, Arc::from(pad(selfref, 4096)));
        let mut root2 = header(1, 4, 2);
        root2.extend(index(0, 70));
        let root2 = pad(root2, 60);
        let mut rd2 = |b: u64| blocks2.get(&b).cloned().ok_or_else(|| Error::Corrupt("missing".into()));
        let err = extent_map(&root2, 0, 1 << 20, &mut rd2).unwrap_err();
        assert!(err.to_string().contains("loop"), "{err}");
    }

    #[test]
    fn owned_blocks_and_shared_nodes() {
        let mut leaf_blk = header(2, 340, 0);
        leaf_blk.extend(leaf(0, 100, 1000));
        leaf_blk.extend(leaf(100, 32768 + 50, 1100));
        let leaf_blk: Arc<[u8]> = Arc::from(pad(leaf_blk, 4096));
        let mut root = header(1, 4, 1);
        root.extend(index(0, 60));
        let root = pad(root, 60);
        let lb = leaf_blk.clone();
        let mut rd = move |_b: u64| Ok(lb.clone());
        let mut own = Owned::new(1 << 20, &mut rd);
        own.extents(&root).unwrap();
        assert_eq!(own.out, vec![(60, 1), (1000, 150)]);

        // Four index entries sharing one leaf that claims most of a tiny
        // filesystem: more blocks than exist.
        let mut root = header(4, 4, 1);
        for i in 0..4 {
            root.extend(index(i * 1000, 60));
        }
        let root = pad(root, 60);
        let mut big = header(1, 340, 0);
        big.extend(leaf(0, 30000, 100));
        let big: Arc<[u8]> = Arc::from(pad(big, 4096));
        let mut rd = move |_b: u64| Ok(big.clone());
        let mut own = Owned::new(40000, &mut rd);
        assert!(own.extents(&root).is_err());
    }

    #[test]
    fn block_map_levels() {
        let bs = 1024u32;
        let mut iblock = vec![0u8; 60];
        for i in 0..12u32 {
            let v = if i < 6 { 100 + i } else { 0 };
            iblock[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        iblock[12 * 4..13 * 4].copy_from_slice(&300u32.to_le_bytes());
        let mut ind = vec![0u8; 1024];
        for i in 0..256u32 {
            ind[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&(1000 + i).to_le_bytes());
        }
        let ind: Arc<[u8]> = Arc::from(ind);
        let mut rd = |b: u64| {
            if b == 300 { Ok(ind.clone()) } else { Err(Error::Corrupt(format!("unexpected read {b}"))) }
        };
        assert_eq!(block_map(&iblock, 2, bs, 1 << 20, &mut rd).unwrap(), Run { phys: Some(102), len: 4 });
        assert_eq!(block_map(&iblock, 6, bs, 1 << 20, &mut rd).unwrap(), Run { phys: None, len: 6 });
        assert_eq!(block_map(&iblock, 12, bs, 1 << 20, &mut rd).unwrap(), Run { phys: Some(1000), len: 256 });
        // Double indirect pointer is zero: the whole double range is a hole.
        assert_eq!(block_map(&iblock, 12 + 256, bs, 1 << 20, &mut rd).unwrap(), Run { phys: None, len: 256 * 256 });
    }
}
