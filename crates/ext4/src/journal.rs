//! In-memory jbd2 journal recovery.
//!
//! A filesystem read from a shadow copy of a running VM is in the state a
//! power cut would leave: metadata changes may sit committed in the
//! journal but not yet be written to their home blocks. The kernel and
//! e2fsck fix that by replaying the journal; this does the same replay but
//! writes nothing: the result is an overlay `filesystem block â†’ journal
//! block` that every later read consults before the device.
//!
//! The replay follows the kernel's `fs/jbd2/recovery.c` in three passes
//! over the log, starting at the journal superblock's `s_start` with
//! sequence `s_sequence`:
//!
//! 1. **Scan** finds the end of the valid log: the first block whose magic
//!    or sequence number does not continue the log, or the first commit
//!    whose checksum (crc32 v1, or crc32c v2/v3) fails. A transaction whose
//!    descriptor or revoke block fails its checksum is treated as the end
//!    too (stale or torn).
//! 2. **Revoke** collects the revoke records of every complete transaction:
//!    a block revoked in transaction T is not replayed from T or earlier.
//! 3. **Replay** maps every tagged block of every complete transaction, in
//!    order, so the newest copy wins. Data blocks whose tag checksum fails
//!    are skipped (with a warning); escaped blocks get their magic number
//!    restored when read.
//!
//! Tag formats for all of `64bit`, `csum_v2` and `csum_v3` are handled.
//! Fast-commit blocks are not replayed (the log before them is), and an
//! external journal device is not supported.

use std::collections::{BTreeMap, HashMap};

use crate::Error;
use crate::crc::{crc32_be, crc32c};

/// The jbd2 magic number, also written back into escaped blocks.
pub const MAGIC: u32 = 0xC03B_3998;

const DESCRIPTOR: u32 = 1;
const COMMIT: u32 = 2;
const SB_V1: u32 = 3;
const SB_V2: u32 = 4;
const REVOKE: u32 = 5;

const COMPAT_CHECKSUM: u32 = 0x1;
const INCOMPAT_REVOKE: u32 = 0x1;
const INCOMPAT_64BIT: u32 = 0x2;
const INCOMPAT_CSUM_V2: u32 = 0x8;
const INCOMPAT_CSUM_V3: u32 = 0x10;
const INCOMPAT_FAST_COMMIT: u32 = 0x20;

const FLAG_ESCAPE: u32 = 1;
const FLAG_SAME_UUID: u32 = 2;
const FLAG_LAST_TAG: u32 = 8;

/// Where the newest committed copy of a filesystem block lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Redirect {
    /// Physical filesystem block holding the journal copy.
    pub phys: u64,
    /// The copy had its leading magic number escaped: put it back.
    pub escape: bool,
}

/// Access to the journal's blocks (journal-relative numbers).
pub trait JournalIo {
    /// Number of blocks in the journal file.
    fn blocks(&self) -> u64;
    /// Read journal block `j` (one block).
    fn read(&mut self, j: u64) -> Result<Vec<u8>, Error>;
    /// Physical filesystem block of journal block `j`.
    fn phys(&mut self, j: u64) -> Result<u64, Error>;
}

/// What recovery found.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Whether the journal needed recovery at all (`s_start != 0`).
    pub needed: bool,
    /// Number of complete transactions replayed.
    pub transactions: u32,
    /// Filesystem block â†’ newest journal copy.
    pub overlay: BTreeMap<u64, Redirect>,
    /// Problems found on the way (bad checksums and the like).
    pub warnings: Vec<String>,
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}
fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// `a > b` in wrapping sequence-number order.
fn tid_gt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

struct Journal {
    bs: usize,
    first: u64,
    /// One past the last block of the log area.
    last: u64,
    start: u64,
    sequence: u32,
    compat: u32,
    incompat: u32,
    seed: u32,
}

impl Journal {
    fn csum(&self) -> bool {
        self.incompat & (INCOMPAT_CSUM_V2 | INCOMPAT_CSUM_V3) != 0
    }
    fn is64(&self) -> bool {
        self.incompat & INCOMPAT_64BIT != 0
    }
    fn tag_bytes(&self) -> usize {
        if self.incompat & INCOMPAT_CSUM_V3 != 0 {
            return 16;
        }
        let mut sz = 12;
        if self.incompat & INCOMPAT_CSUM_V2 != 0 {
            sz += 2;
        }
        if self.is64() { sz } else { sz - 4 }
    }
    fn wrap(&self, j: u64) -> u64 {
        if j >= self.last { j - (self.last - self.first) } else { j }
    }
    /// Checksum of a descriptor or revoke block (tail in the last 4 bytes).
    fn tail_ok(&self, b: &[u8]) -> bool {
        if !self.csum() {
            return true;
        }
        let at = self.bs - 4;
        let mut c = crc32c(self.seed, &b[..at]);
        c = crc32c(c, &[0; 4]);
        c == be32(b, at)
    }
    fn commit_ok(&self, b: &[u8]) -> bool {
        if !self.csum() {
            return true;
        }
        let mut c = crc32c(self.seed, &b[..16]);
        c = crc32c(c, &[0; 4]);
        c = crc32c(c, &b[20..]);
        c == be32(b, 16)
    }
    /// The tags of a descriptor block.
    fn tags(&self, b: &[u8]) -> Vec<Tag> {
        let tb = self.tag_bytes();
        let end = self.bs - if self.csum() { 4 } else { 0 };
        let v3 = self.incompat & INCOMPAT_CSUM_V3 != 0;
        let mut out = Vec::new();
        let mut p = 12;
        while p + tb <= end {
            let t = &b[p..p + tb];
            let (flags, csum, high) = if v3 {
                (be32(t, 4), be32(t, 12), be32(t, 8))
            } else {
                (u32::from(be16(t, 6)), u32::from(be16(t, 4)), if self.is64() { be32(t, 8) } else { 0 })
            };
            let mut blocknr = u64::from(be32(t, 0));
            if self.is64() {
                blocknr |= u64::from(high) << 32;
            }
            out.push(Tag { blocknr, flags, csum });
            p += tb;
            if flags & FLAG_SAME_UUID == 0 {
                p += 16;
            }
            if flags & FLAG_LAST_TAG != 0 {
                break;
            }
        }
        out
    }
    fn data_ok(&self, tag: &Tag, seq: u32, data: &[u8]) -> bool {
        if !self.csum() {
            return true;
        }
        let c = crc32c(crc32c(self.seed, &seq.to_be_bytes()), data);
        if self.incompat & INCOMPAT_CSUM_V3 != 0 { tag.csum == c } else { tag.csum == (c & 0xFFFF) }
    }
}

struct Tag {
    blocknr: u64,
    flags: u32,
    csum: u32,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Pass {
    Scan,
    Revoke,
    Replay,
}

/// Read the journal superblock and, if the log needs recovery, replay it
/// in memory. `fs_bs` is the filesystem block size and `fs_blocks` its
/// size in blocks (tags pointing past it are skipped).
pub fn recover(io: &mut dyn JournalIo, fs_bs: u32, fs_blocks: u64) -> Result<Outcome, Error> {
    let mut out = Outcome::default();
    if io.blocks() < 2 {
        return Err(Error::Corrupt("the journal is too small".into()));
    }
    let sb = io.read(0)?;
    if sb.len() < 1024 || be32(&sb, 0) != MAGIC {
        return Err(Error::Corrupt("bad journal superblock magic".into()));
    }
    let btype = be32(&sb, 4);
    if btype != SB_V1 && btype != SB_V2 {
        return Err(Error::Corrupt(format!("unknown journal superblock type {btype}")));
    }
    let jbs = be32(&sb, 0xC);
    if jbs != fs_bs {
        return Err(Error::Unsupported(format!(
            "journal block size {jbs} differs from the filesystem's {fs_bs}"
        )));
    }
    let maxlen = u64::from(be32(&sb, 0x10));
    let first = u64::from(be32(&sb, 0x14));
    let sequence = be32(&sb, 0x18);
    let start = u64::from(be32(&sb, 0x1C));
    let (compat, incompat) = if btype == SB_V2 { (be32(&sb, 0x24), be32(&sb, 0x28)) } else { (0, 0) };
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&sb[0x30..0x40]);
    if start == 0 {
        return Ok(out);
    }
    out.needed = true;
    if maxlen > io.blocks() || first == 0 || first >= maxlen {
        return Err(Error::Corrupt(format!(
            "journal superblock says log {first}..{maxlen} but the journal has {} blocks",
            io.blocks()
        )));
    }
    let mut last = maxlen;
    if incompat & INCOMPAT_FAST_COMMIT != 0 {
        let fc = match be32(&sb, 0x54) {
            0 => 256,
            n => u64::from(n),
        };
        if maxlen > fc && maxlen - fc > first {
            last = maxlen - fc;
        }
    }
    if start < first || start >= last {
        return Err(Error::Corrupt(format!("journal log start {start} is outside {first}..{last}")));
    }
    let j = Journal {
        bs: fs_bs as usize,
        first,
        last,
        start,
        sequence,
        compat,
        incompat,
        seed: crc32c(!0, &uuid),
    };
    if j.csum() {
        let mut c = crc32c(!0, &sb[..0xFC]);
        c = crc32c(c, &[0; 4]);
        c = crc32c(c, &sb[0x100..1024]);
        if c != be32(&sb, 0xFC) {
            out.warnings.push("journal superblock checksum mismatch".into());
        }
    }

    let mut revoked: HashMap<u64, u32> = HashMap::new();
    let end = pass(&j, io, Pass::Scan, None, &mut revoked, &mut out, fs_blocks)?;
    out.transactions = end.wrapping_sub(sequence);
    if out.transactions == 0 {
        return Ok(out);
    }
    if incompat & INCOMPAT_REVOKE != 0 {
        pass(&j, io, Pass::Revoke, Some(end), &mut revoked, &mut out, fs_blocks)?;
    }
    pass(&j, io, Pass::Replay, Some(end), &mut revoked, &mut out, fs_blocks)?;
    Ok(out)
}

/// One walk over the log. Returns the sequence number at which it stopped
/// (for the scan: the first transaction that is not complete).
fn pass(
    j: &Journal,
    io: &mut dyn JournalIo,
    pass: Pass,
    end: Option<u32>,
    revoked: &mut HashMap<u64, u32>,
    out: &mut Outcome,
    fs_blocks: u64,
) -> Result<u32, Error> {
    let mut next = j.start;
    let mut seq = j.sequence;
    let mut steps: u64 = 0;
    let log_len = j.last - j.first;
    let mut crc32_sum = !0u32;
    // A descriptor/revoke block of this transaction failed its checksum.
    let mut torn = false;
    loop {
        if end.is_some_and(|e| !tid_gt(e, seq)) {
            break;
        }
        // The log can never be longer than the journal: stop a corrupt one
        // from going round forever.
        if steps > log_len {
            out.warnings.push("journal log wraps onto itself; stopped".into());
            break;
        }
        let here = next;
        let b = match io.read(here) {
            Ok(b) => b,
            Err(e) => {
                out.warnings.push(format!("journal block {here} unreadable: {e}"));
                break;
            }
        };
        next = j.wrap(next + 1);
        steps += 1;
        if be32(&b, 0) != MAGIC || be32(&b, 8) != seq {
            break;
        }
        match be32(&b, 4) {
            DESCRIPTOR => {
                if !j.tail_ok(&b) {
                    torn = true;
                }
                let tags = j.tags(&b);
                if pass == Pass::Scan && j.compat & COMPAT_CHECKSUM != 0 && !torn {
                    crc32_sum = crc32_be(crc32_sum, &b);
                    for _ in &tags {
                        let d = io.read(next)?;
                        crc32_sum = crc32_be(crc32_sum, &d);
                        next = j.wrap(next + 1);
                    }
                    steps += tags.len() as u64;
                    continue;
                }
                if pass != Pass::Replay {
                    next = j.wrap(next + tags.len() as u64 % log_len);
                    steps += tags.len() as u64;
                    continue;
                }
                for tag in &tags {
                    let at = next;
                    next = j.wrap(next + 1);
                    steps += 1;
                    if revoked.get(&tag.blocknr).is_some_and(|&r| !tid_gt(seq, r)) {
                        continue;
                    }
                    if tag.blocknr >= fs_blocks {
                        out.warnings.push(format!(
                            "journal transaction {seq} logs block {} past the end of the filesystem; skipped",
                            tag.blocknr
                        ));
                        continue;
                    }
                    if j.csum() {
                        let d = io.read(at)?;
                        if !j.data_ok(tag, seq, &d) {
                            out.warnings.push(format!(
                                "journal copy of block {} in transaction {seq} fails its checksum; skipped",
                                tag.blocknr
                            ));
                            continue;
                        }
                    }
                    let phys = io.phys(at)?;
                    out.overlay.insert(tag.blocknr, Redirect { phys, escape: tag.flags & FLAG_ESCAPE != 0 });
                }
            }
            COMMIT => {
                if pass == Pass::Scan {
                    if j.compat & COMPAT_CHECKSUM != 0 {
                        let found = be32(&b, 16);
                        let (ty, sz) = (b[12], b[13]);
                        let ok = (crc32_sum == found && ty == 1 && sz == 4) || (ty == 0 && sz == 0 && found == 0);
                        crc32_sum = !0;
                        if !ok {
                            out.warnings.push(format!("journal commit {seq} fails its checksum; log ends there"));
                            break;
                        }
                    }
                    if !j.commit_ok(&b) {
                        out.warnings.push(format!("journal commit {seq} fails its checksum; log ends there"));
                        break;
                    }
                    if torn {
                        out.warnings.push(format!(
                            "journal transaction {seq} has a block failing its checksum; log ends there"
                        ));
                        break;
                    }
                }
                torn = false;
                seq = seq.wrapping_add(1);
            }
            REVOKE => {
                if !j.tail_ok(&b) {
                    torn = true;
                }
                if pass == Pass::Revoke {
                    let rsize = if j.is64() { 8 } else { 4 };
                    let limit = j.bs - if j.csum() { 4 } else { 0 };
                    let count = (be32(&b, 12) as usize).min(limit);
                    let mut p = 16;
                    while p + rsize <= count {
                        let blk = if j.is64() {
                            (u64::from(be32(&b, p)) << 32) | u64::from(be32(&b, p + 4))
                        } else {
                            u64::from(be32(&b, p))
                        };
                        let e = revoked.entry(blk).or_insert(seq);
                        if tid_gt(seq, *e) {
                            *e = seq;
                        }
                        p += rsize;
                    }
                }
            }
            _ => break,
        }
    }
    Ok(seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BS: usize = 1024;

    /// A journal held in memory; journal block j lives at fs block 5000 + j.
    struct Mem {
        blocks: Vec<Vec<u8>>,
    }
    impl JournalIo for Mem {
        fn blocks(&self) -> u64 {
            self.blocks.len() as u64
        }
        fn read(&mut self, j: u64) -> Result<Vec<u8>, Error> {
            self.blocks.get(j as usize).cloned().ok_or_else(|| Error::Corrupt("past journal".into()))
        }
        fn phys(&mut self, j: u64) -> Result<u64, Error> {
            Ok(5000 + j)
        }
    }

    fn hdr(ty: u32, seq: u32) -> Vec<u8> {
        let mut b = vec![0u8; BS];
        b[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&ty.to_be_bytes());
        b[8..12].copy_from_slice(&seq.to_be_bytes());
        b
    }

    struct Builder {
        j: Journal,
        blocks: Vec<Vec<u8>>,
    }

    impl Builder {
        fn new(incompat: u32, len: usize) -> Builder {
            let uuid = [7u8; 16];
            let mut sb = hdr(SB_V2, 0);
            sb[0xC..0x10].copy_from_slice(&(BS as u32).to_be_bytes());
            sb[0x10..0x14].copy_from_slice(&(len as u32).to_be_bytes());
            sb[0x14..0x18].copy_from_slice(&1u32.to_be_bytes());
            sb[0x18..0x1C].copy_from_slice(&10u32.to_be_bytes());
            sb[0x1C..0x20].copy_from_slice(&1u32.to_be_bytes());
            sb[0x28..0x2C].copy_from_slice(&incompat.to_be_bytes());
            sb[0x30..0x40].copy_from_slice(&uuid);
            let mut blocks = vec![vec![0u8; BS]; len];
            blocks[0] = sb;
            let j = Journal {
                bs: BS,
                first: 1,
                last: len as u64,
                start: 1,
                sequence: 10,
                compat: 0,
                incompat,
                seed: crc32c(!0, &uuid),
            };
            Builder { j, blocks }
        }
        fn put(&mut self, at: usize, b: Vec<u8>) {
            self.blocks[at] = b;
        }
        /// A descriptor at `at` for `targets`, followed by data blocks
        /// filled with `fill`.
        fn transaction(&mut self, at: usize, seq: u32, targets: &[u64], fill: u8) -> usize {
            let mut d = hdr(DESCRIPTOR, seq);
            let tb = self.j.tag_bytes();
            let mut p = 12;
            let mut datas = Vec::new();
            for (i, &t) in targets.iter().enumerate() {
                let mut data = vec![fill; BS];
                let mut flags = if i > 0 { FLAG_SAME_UUID } else { 0 };
                if i == 0 {
                    // First data block starts with the magic: escape it.
                    data[0..4].copy_from_slice(&[0, 0, 0, 0]);
                    flags |= FLAG_ESCAPE;
                }
                if i + 1 == targets.len() {
                    flags |= FLAG_LAST_TAG;
                }
                let c = crc32c(crc32c(self.j.seed, &seq.to_be_bytes()), &data);
                let tag = &mut d[p..p + tb];
                tag[0..4].copy_from_slice(&(t as u32).to_be_bytes());
                if self.j.incompat & INCOMPAT_CSUM_V3 != 0 {
                    tag[4..8].copy_from_slice(&flags.to_be_bytes());
                    tag[8..12].copy_from_slice(&((t >> 32) as u32).to_be_bytes());
                    tag[12..16].copy_from_slice(&c.to_be_bytes());
                } else {
                    tag[4..6].copy_from_slice(&(c as u16).to_be_bytes());
                    tag[6..8].copy_from_slice(&(flags as u16).to_be_bytes());
                }
                p += tb + if flags & FLAG_SAME_UUID == 0 { 16 } else { 0 };
                datas.push(data);
            }
            self.seal(&mut d);
            self.put(at, d);
            for (i, data) in datas.into_iter().enumerate() {
                self.put(at + 1 + i, data);
            }
            at + 1 + targets.len()
        }
        fn seal(&self, b: &mut [u8]) {
            if self.j.csum() {
                let c = crc32c(self.j.seed, &b[..BS - 4]);
                let c = crc32c(c, &[0; 4]);
                b[BS - 4..].copy_from_slice(&c.to_be_bytes());
            }
        }
        fn commit(&mut self, at: usize, seq: u32) -> usize {
            let mut b = hdr(COMMIT, seq);
            if self.j.csum() {
                let c = crc32c(self.j.seed, &b);
                b[16..20].copy_from_slice(&c.to_be_bytes());
            }
            self.put(at, b);
            at + 1
        }
        fn revoke(&mut self, at: usize, seq: u32, blocks: &[u64]) -> usize {
            let mut b = hdr(REVOKE, seq);
            let mut p = 16;
            for &blk in blocks {
                if self.j.is64() {
                    b[p..p + 8].copy_from_slice(&blk.to_be_bytes());
                    p += 8;
                } else {
                    b[p..p + 4].copy_from_slice(&(blk as u32).to_be_bytes());
                    p += 4;
                }
            }
            b[12..16].copy_from_slice(&(p as u32).to_be_bytes());
            self.seal(&mut b);
            self.put(at, b);
            at + 1
        }
        fn finish(mut self) -> Mem {
            if self.j.csum() {
                let sb = &mut self.blocks[0];
                let mut c = crc32c(!0, &sb[..0xFC]);
                c = crc32c(c, &[0; 4]);
                c = crc32c(c, &sb[0x100..1024]);
                sb[0xFC..0x100].copy_from_slice(&c.to_be_bytes());
            }
            Mem { blocks: self.blocks }
        }
    }

    fn scenario(incompat: u32) {
        let mut b = Builder::new(incompat | INCOMPAT_REVOKE, 64);
        // T10: blocks 100, 101. T11: block 100 again, revoke 101. T12: no commit.
        let at = b.transaction(1, 10, &[100, 101], 0xAA);
        let at = b.commit(at, 10);
        let at = b.transaction(at, 11, &[100], 0xBB);
        let at = b.revoke(at, 11, &[101]);
        let at = b.commit(at, 11);
        b.transaction(at, 12, &[200], 0xCC);
        let mut io = b.finish();
        let out = recover(&mut io, BS as u32, 1 << 20).unwrap();
        assert!(out.needed);
        assert_eq!(out.transactions, 2, "{:?}", out.warnings);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        // Block 100: newest copy, from T11 (journal block 6), escaped.
        assert_eq!(out.overlay.get(&100), Some(&Redirect { phys: 5006, escape: true }));
        assert_eq!(out.overlay.get(&101), None, "revoked");
        assert_eq!(out.overlay.get(&200), None, "uncommitted");
    }

    #[test]
    fn replay_plain() {
        scenario(0);
    }

    #[test]
    fn replay_64bit_csum_v2() {
        scenario(INCOMPAT_64BIT | INCOMPAT_CSUM_V2);
    }

    #[test]
    fn replay_csum_v3() {
        scenario(INCOMPAT_64BIT | INCOMPAT_CSUM_V3);
    }

    #[test]
    fn bad_commit_checksum_ends_log_and_bad_data_is_skipped() {
        let mut b = Builder::new(INCOMPAT_CSUM_V3, 64);
        let at = b.transaction(1, 10, &[100, 101], 0xAA);
        let at = b.commit(at, 10);
        let at2 = b.transaction(at, 11, &[300], 0xBB);
        b.commit(at2, 11);
        // Corrupt T11's commit block and T10's second data block.
        b.blocks[at2][40] ^= 1;
        b.blocks[3][100] ^= 1;
        let mut io = b.finish();
        let out = recover(&mut io, BS as u32, 1 << 20).unwrap();
        assert_eq!(out.transactions, 1);
        assert!(out.overlay.contains_key(&100));
        assert!(!out.overlay.contains_key(&101));
        assert!(!out.overlay.contains_key(&300));
        assert_eq!(out.warnings.len(), 2, "{:?}", out.warnings);
    }

    #[test]
    fn clean_journal_needs_nothing() {
        let mut b = Builder::new(0, 16);
        b.blocks[0][0x1C..0x20].copy_from_slice(&0u32.to_be_bytes());
        let mut io = b.finish();
        let out = recover(&mut io, BS as u32, 1 << 20).unwrap();
        assert!(!out.needed);
        assert!(out.overlay.is_empty());
    }

    #[test]
    fn endless_descriptor_ring_stops() {
        // Every block is a descriptor of the same transaction with no tags
        // used and no commit: the walk must stop.
        let mut b = Builder::new(0, 16);
        for i in 1..16 {
            let mut d = hdr(DESCRIPTOR, 10);
            d[12..16].copy_from_slice(&0u32.to_be_bytes());
            d[18..20].copy_from_slice(&((FLAG_LAST_TAG | FLAG_SAME_UUID) as u16).to_be_bytes());
            b.put(i, d);
        }
        let mut io = b.finish();
        let out = recover(&mut io, BS as u32, 1 << 20).unwrap();
        assert_eq!(out.transactions, 0);
    }
}
