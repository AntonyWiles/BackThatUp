//! Shrink an NTFS volume as it is restored, without Windows: what
//! `ntfsresize` does, done to the volume in a backup on its way out.
//!
//! Clusters in use past the new end get free clusters below it, and every
//! runlist naming them is rewritten; the cluster bitmap is cut to the new
//! size, `$BadClus` is shortened, and the boot sector (and its copy, which
//! moves to the new last sector) gets the new size. [`Shrunk`] then reads
//! as the smaller volume, block by block: each cluster from where it was,
//! with the rewritten metadata laid over.
//!
//! Only runlists and the boot sector name clusters (index blocks and
//! attribute lists name VCNs and file records), so nothing else changes.
//! The volume must have been left clean, its log empty: a log replayed
//! later would write to the old places.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};

use crate::error::{Error, Result};
use crate::partition::BlockSource;

const MFT: u64 = 0;
const MFT_MIRR: u64 = 1;
const LOGFILE: u64 = 2;
const BITMAP: u64 = 6;
pub(crate) const ROOT: u64 = 5;
const BADCLUS: u64 = 8;
/// Records below this are the system's own.
const FIRST_USER: u64 = 24;
const ATTR_LIST: u32 = 0x20;
pub(crate) const FILE_NAME: u32 = 0x30;
pub(crate) const DATA: u32 = 0x80;
const END: u32 = 0xFFFF_FFFF;
const STRIDE: usize = 512;
/// Volume shadow copy storage files end with this name.
pub(crate) const VSS_STORE: &str = "{3808876b-c176-4e48-b7ae-04046e6cc752}";

fn no(why: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("the NTFS volume can't be shrunk: {why}"))
}

pub(crate) fn le16(b: &[u8], a: usize) -> u16 {
    u16::from_le_bytes([b[a], b[a + 1]])
}
fn le32(b: &[u8], a: usize) -> u32 {
    u32::from_le_bytes(b[a..a + 4].try_into().expect("4"))
}
pub(crate) fn le64(b: &[u8], a: usize) -> u64 {
    u64::from_le_bytes(b[a..a + 8].try_into().expect("8"))
}
fn put32(b: &mut [u8], a: usize, v: u32) {
    b[a..a + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], a: usize, v: u64) {
    b[a..a + 8].copy_from_slice(&v.to_le_bytes());
}

/// A stretch of a stream: `len` clusters from `vcn`, at `lcn` (`None`: a
/// hole).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    pub vcn: u64,
    pub lcn: Option<u64>,
    pub len: u64,
}

fn signed(b: &[u8]) -> i64 {
    let mut v = 0i64;
    for (i, &x) in b.iter().enumerate() {
        v |= i64::from(x) << (8 * i);
    }
    let bits = 8 * b.len();
    if bits < 64 && b.last().is_some_and(|&x| x & 0x80 != 0) {
        v |= -1i64 << bits;
    }
    v
}

/// Fewest little-endian bytes that read back as `v` (sign-extended).
fn signed_bytes(v: i64) -> Vec<u8> {
    let mut n = 1;
    while n < 8 {
        let half = 1i64 << (8 * n - 1);
        if (-half..half).contains(&v) {
            break;
        }
        n += 1;
    }
    v.to_le_bytes()[..n].to_vec()
}

pub(crate) fn decode_runs(mp: &[u8], first_vcn: u64) -> Result<Vec<Run>> {
    let bad = || no("a file's cluster list is damaged");
    let mut out = Vec::new();
    let (mut p, mut vcn, mut lcn) = (0usize, first_vcn, 0i64);
    while p < mp.len() && mp[p] != 0 {
        let h = mp[p];
        let (ln, on) = (usize::from(h & 0xF), usize::from(h >> 4));
        if ln == 0 || ln > 8 || on > 8 || p + 1 + ln + on > mp.len() {
            return Err(bad());
        }
        let len = signed(&mp[p + 1..p + 1 + ln]);
        if len <= 0 {
            return Err(bad());
        }
        let at = if on == 0 {
            None
        } else {
            lcn += signed(&mp[p + 1 + ln..p + 1 + ln + on]);
            if lcn < 0 {
                return Err(bad());
            }
            Some(lcn as u64)
        };
        out.push(Run { vcn, lcn: at, len: len as u64 });
        vcn += len as u64;
        p += 1 + ln + on;
    }
    Ok(out)
}

pub(crate) fn encode_runs(runs: &[Run]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev = 0i64;
    for r in runs {
        let l = signed_bytes(r.len as i64);
        let o = match r.lcn {
            Some(c) => {
                let d = signed_bytes(c as i64 - prev);
                prev = c as i64;
                d
            }
            None => Vec::new(),
        };
        out.push(((o.len() as u8) << 4) | l.len() as u8);
        out.extend(l);
        out.extend(o);
    }
    out.push(0);
    out
}

/// Join runs that follow on from each other.
fn merge(runs: Vec<Run>) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    for r in runs {
        if let Some(l) = out.last_mut() {
            let joins = match (l.lcn, r.lcn) {
                (None, None) => true,
                (Some(a), Some(b)) => a + l.len == b,
                _ => false,
            };
            if joins && l.vcn + l.len == r.vcn {
                l.len += r.len;
                continue;
            }
        }
        out.push(r);
    }
    out
}

/// Undo a file record's update sequence (the last two bytes of every
/// 512 were swapped for a check value when it was written).
pub(crate) fn unfix(b: &mut [u8]) -> bool {
    let off = usize::from(le16(b, 4));
    let cnt = usize::from(le16(b, 6));
    if cnt < 2 || (cnt - 1) * STRIDE != b.len() || off + 2 * cnt > b.len() {
        return false;
    }
    let usn = [b[off], b[off + 1]];
    for i in 1..cnt {
        let end = i * STRIDE;
        if b[end - 2..end] != usn {
            return false;
        }
        b[end - 2] = b[off + 2 * i];
        b[end - 1] = b[off + 2 * i + 1];
    }
    true
}

/// Put the update sequence back, as on disk.
fn refix(b: &mut [u8]) {
    let off = usize::from(le16(b, 4));
    let cnt = usize::from(le16(b, 6));
    let usn = [b[off], b[off + 1]];
    for i in 1..cnt {
        let end = i * STRIDE;
        b[off + 2 * i] = b[end - 2];
        b[off + 2 * i + 1] = b[end - 1];
        b[end - 2..end].copy_from_slice(&usn);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Attr {
    pub off: usize,
    pub len: usize,
    pub ty: u32,
    pub nonres: bool,
    pub name: String,
}

pub(crate) fn attrs(b: &[u8]) -> Option<Vec<Attr>> {
    let used = le32(b, 0x18) as usize;
    if used > b.len() {
        return None;
    }
    let mut off = usize::from(le16(b, 0x14));
    let mut out = Vec::new();
    loop {
        if off + 4 > used {
            return None;
        }
        let ty = le32(b, off);
        if ty == END {
            break;
        }
        if off + 16 > used {
            return None;
        }
        let len = le32(b, off + 4) as usize;
        if len < 24 || !len.is_multiple_of(8) || off + len > used {
            return None;
        }
        let nonres = b[off + 8] != 0;
        let nl = usize::from(b[off + 9]);
        let noff = usize::from(le16(b, off + 10));
        if nl > 0 && noff + 2 * nl > len {
            return None;
        }
        if nonres && len < 64 {
            return None;
        }
        let units: Vec<u16> = (0..nl).map(|i| le16(b, off + noff + 2 * i)).collect();
        out.push(Attr { off, len, ty, nonres, name: String::from_utf16_lossy(&units) });
        off += len;
    }
    Some(out)
}

pub(crate) fn runs_of(b: &[u8], a: &Attr) -> Result<Vec<Run>> {
    let mpo = usize::from(le16(b, a.off + 32));
    if mpo >= a.len {
        return Err(no("a file record is damaged"));
    }
    decode_runs(&b[a.off + mpo..a.off + a.len], le64(b, a.off + 16))
}

/// Give attribute `a` of record `b` the runlist `runs`. `false` when the
/// record has no room for it.
fn set_runs(b: &mut Vec<u8>, a: &Attr, runs: &[Run]) -> bool {
    let mpo = usize::from(le16(b, a.off + 32));
    let mp = encode_runs(runs);
    let new_len = (mpo + mp.len()).div_ceil(8) * 8;
    let used = le32(b, 0x18) as usize;
    let alloc = (le32(b, 0x1C) as usize).min(b.len());
    let new_used = used - a.len + new_len;
    if new_used > alloc {
        return false;
    }
    let mut nb = b[..a.off + mpo].to_vec();
    nb.extend_from_slice(&mp);
    nb.resize(a.off + new_len, 0);
    nb.extend_from_slice(&b[a.off + a.len..used]);
    nb.resize(b.len(), 0);
    put32(&mut nb, a.off + 4, new_len as u32);
    put32(&mut nb, 0x18, new_used as u32);
    *b = nb;
    true
}

/// Whether non-resident attribute `a` of record `b` has the compressed
/// size field at +64: its header is 72 bytes, not 64 (compressed and
/// sparse attributes). The header ends where its name starts, or where its
/// mapping pairs start when it has no name. Mapping pairs at 72 alone don't
/// say: a named attribute such as `$BadClus:$Bad` keeps its name at 64.
fn has_compressed_size(b: &[u8], a: &Attr) -> bool {
    let end = if b[a.off + 9] > 0 { le16(b, a.off + 10) } else { le16(b, a.off + 32) };
    usize::from(end) >= 72
}

/// What a record holds, to check that rewriting it lost nothing: its
/// attributes' types and names, in order.
fn shape(b: &[u8]) -> Option<blake3::Hash> {
    let mut h = blake3::Hasher::new();
    for a in attrs(b)? {
        h.update(&a.ty.to_le_bytes());
        h.update(a.name.as_bytes());
        h.update(&[0]);
    }
    Some(h.finalize())
}

/// Check rewritten record `rec` against its `shape` before: the same
/// attributes, every cluster list readable and inside `n` clusters.
fn check_record(rec: u64, b: &[u8], before: Option<&blake3::Hash>, n: u64) -> Result<()> {
    let bad = |why: &str| no(format!("rewriting file record {rec} would damage it ({why})"));
    let list = attrs(b).ok_or_else(|| bad("its attributes no longer read"))?;
    if before.is_some_and(|s| shape(b).as_ref() != Some(s)) {
        return Err(bad("an attribute or its name changed"));
    }
    for a in list.iter().filter(|a| a.nonres) {
        for r in runs_of(b, a).map_err(|_| bad("a cluster list no longer reads"))? {
            if r.lcn.is_some_and(|l| l + r.len > n) {
                return Err(bad("it still names clusters past the new end"));
            }
        }
    }
    Ok(())
}

/// Cut `$BadClus`'s `$Bad` stream (in record `b`), which is as long as the
/// volume, to `n` clusters of `cs` bytes.
fn cut_bad(b: &mut Vec<u8>, n: u64, cs: u64) -> Result<()> {
    let Some(a) = data_attr(b, "$Bad") else { return Ok(()) };
    if !a.nonres {
        return Err(no("its bad cluster list is laid out oddly"));
    }
    let init = le64(b, a.off + 56);
    let mut runs = Vec::new();
    for r in runs_of(b, &a)? {
        if let Some(l) = r.lcn
            && l + r.len > n
        {
            return Err(no("it has bad clusters past the new end"));
        }
        if r.vcn < n {
            runs.push(Run { len: r.len.min(n - r.vcn), ..r });
        }
    }
    let have: u64 = runs.iter().map(|r| r.len).sum();
    if have < n {
        runs.push(Run { vcn: have, lcn: None, len: n - have });
    }
    let runs = merge(runs);
    if !set_runs(b, &a, &runs) {
        return Err(no("its bad cluster list's record is full"));
    }
    let a = data_attr(b, "$Bad").expect("still there");
    put64(b, a.off + 24, n - 1);
    put64(b, a.off + 40, n * cs);
    put64(b, a.off + 48, n * cs);
    put64(b, a.off + 56, init.min(n * cs));
    if has_compressed_size(b, &a) {
        let real: u64 = runs.iter().filter(|r| r.lcn.is_some()).map(|r| r.len).sum();
        put64(b, a.off + 64, real * cs);
    }
    Ok(())
}

/// The unnamed (or `name`d) `$DATA` attribute of a record.
fn data_attr(b: &[u8], name: &str) -> Option<Attr> {
    attrs(b)?.into_iter().find(|a| a.ty == DATA && a.name == name)
}

fn read_at<R: Read + Seek>(fs: &mut R, pos: u64, len: usize) -> Result<Vec<u8>> {
    let mut b = vec![0u8; len];
    fs.seek(SeekFrom::Start(pos))
        .and_then(|_| fs.read_exact(&mut b))
        .map_err(|e| Error::Invalid(format!("reading the backup at {pos:#x}: {e}")))?;
    Ok(b)
}

/// Where bytes `[from, from + len)` of a stream with `runs` are on the
/// volume: `(offset, length)` pieces.
fn pieces(runs: &[Run], cs: u64, from: u64, len: u64) -> Result<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    let (mut at, end) = (from, from + len);
    while at < end {
        let vcn = at / cs;
        let r = runs
            .iter()
            .find(|r| r.vcn <= vcn && vcn < r.vcn + r.len)
            .ok_or_else(|| no("a system file is shorter than it says"))?;
        let lcn = r.lcn.ok_or_else(|| no("a system file has a hole in it"))?;
        let n = end.min((r.vcn + r.len) * cs) - at;
        out.push(((lcn + vcn - r.vcn) * cs + at % cs, n));
        at += n;
    }
    Ok(out)
}

fn read_stream<R: Read + Seek>(fs: &mut R, runs: &[Run], cs: u64, from: u64, len: u64) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len as usize);
    for (p, n) in pieces(runs, cs, from, len)? {
        out.extend(read_at(fs, p, n as usize)?);
    }
    Ok(out)
}

/// The value of an attribute, resident or not.
fn attr_value<R: Read + Seek>(fs: &mut R, b: &[u8], a: &Attr, cs: u64) -> Result<Vec<u8>> {
    if !a.nonres {
        let len = le32(b, a.off + 16) as usize;
        let off = usize::from(le16(b, a.off + 20));
        return b
            .get(a.off + off..a.off + off + len)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| no("a file record is damaged"));
    }
    let size = le64(b, a.off + 48);
    read_stream(fs, &runs_of(b, a)?, cs, 0, size)
}

/// The NTFS boot sector's numbers.
#[derive(Debug, Clone)]
pub(crate) struct Boot {
    bytes: Vec<u8>,
    bps: u64,
    spc: u64,
    pub cs: u64,
    pub rs: u64,
    total_sectors: u64,
    pub mft_lcn: u64,
}

pub(crate) fn boot<R: Read + Seek>(fs: &mut R) -> Result<Boot> {
    let b = read_at(fs, 0, 512)?;
    if &b[3..11] != b"NTFS    " {
        return Err(no("it is not NTFS"));
    }
    let bps = u64::from(le16(&b, 0x0B));
    let raw = b[0x0D];
    let spc = if raw <= 0x80 { u64::from(raw) } else { 1u64 << (256 - u32::from(raw)) };
    if !(256..=4096).contains(&bps) || !bps.is_power_of_two() || spc == 0 {
        return Err(no("its boot sector is damaged"));
    }
    let cs = bps * spc;
    let r = b[0x40] as i8;
    let rs = if r > 0 { r as u64 * cs } else { 1u64 << u32::from(r.unsigned_abs()) };
    if !(512..=65536).contains(&rs) || rs % 512 != 0 {
        return Err(no("its boot sector is damaged"));
    }
    let bytes = if bps > 512 { read_at(fs, 0, bps as usize)? } else { b };
    Ok(Boot {
        bps,
        spc,
        cs,
        rs,
        total_sectors: le64(&bytes, 0x28),
        mft_lcn: le64(&bytes, 0x30),
        bytes,
    })
}

/// `$MFT`'s own cluster list (with any extents kept in other records), the
/// extension records holding those extents, and its size in bytes.
#[allow(clippy::type_complexity)]
pub(crate) fn mft_layout<R: Read + Seek>(fs: &mut R, bt: &Boot) -> Result<(Vec<Run>, BTreeMap<u64, Vec<u8>>, u64)> {
    let (cs, rs) = (bt.cs, bt.rs);
    let mut r0 = read_at(fs, bt.mft_lcn * cs, rs as usize)?;
    if !unfix(&mut r0) {
        return Err(no("its master file table starts damaged"));
    }
    let a0 = data_attr(&r0, "").ok_or_else(|| no("its master file table has no data"))?;
    let mft_size = le64(&r0, a0.off + 48);
    let mut mft_runs = runs_of(&r0, &a0)?;
    let mut ext: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    if let Some(al) = attrs(&r0).unwrap_or_default().into_iter().find(|a| a.ty == ATTR_LIST) {
        let list = attr_value(fs, &r0, &al, cs)?;
        let mut p = 0;
        while p + 26 <= list.len() {
            let ty = le32(&list, p);
            let elen = usize::from(le16(&list, p + 4));
            if elen < 26 {
                break;
            }
            let named = list[p + 6] != 0;
            let rec = le64(&list, p + 16) & 0xFFFF_FFFF_FFFF;
            let low = le64(&list, p + 8);
            if ty == DATA && !named && rec != MFT {
                let mut b = read_stream(fs, &mft_runs, cs, rec * rs, rs)?;
                if !unfix(&mut b) {
                    return Err(no(format!("file record {rec} is damaged")));
                }
                let a = attrs(&b)
                    .unwrap_or_default()
                    .into_iter()
                    .find(|a| a.ty == DATA && a.name.is_empty() && a.nonres && le64(&b, a.off + 16) == low)
                    .ok_or_else(|| no("its master file table's cluster list is damaged"))?;
                mft_runs.extend(runs_of(&b, &a)?);
                mft_runs.sort_by_key(|r| r.vcn);
                ext.insert(rec, b);
            }
            p += elen;
        }
    }
    Ok((mft_runs, ext, mft_size))
}

/// The smallest size the NTFS volume in `fs` can be shrunk to: what it
/// uses, plus room to work in. Reads its cluster bitmap.
pub fn min_size<R: Read + Seek>(fs: &mut R) -> Result<u64> {
    let bt = boot(fs)?;
    let mut r6 = read_at(fs, (bt.mft_lcn) * bt.cs + BITMAP * bt.rs, bt.rs as usize)?;
    if !unfix(&mut r6) {
        return Err(no("its cluster bitmap's record is damaged"));
    }
    let a = data_attr(&r6, "").ok_or_else(|| no("it has no cluster bitmap"))?;
    let bits = attr_value(fs, &r6, &a, bt.cs)?;
    let clusters = bt.total_sectors / bt.spc;
    let used: u64 = bits
        .iter()
        .take(clusters.div_ceil(8) as usize)
        .map(|b| u64::from(b.count_ones()))
        .sum();
    Ok(room(used * bt.cs, bt.bps))
}

/// Used bytes plus working room, as a whole number of MiB.
pub fn room(used: u64, _bps: u64) -> u64 {
    const MIB: u64 = 1 << 20;
    (used + (used / 50).max(256 * MIB)).div_ceil(MIB) * MIB
}

/// The volume shrunk: a [`BlockSource`] of `new_total` bytes.
pub struct Shrunk<R> {
    fs: R,
    cs: u64,
    new_total: u64,
    /// Clusters in the new volume.
    clusters: u64,
    /// Its cluster bitmap.
    used: Vec<u8>,
    /// `(new lcn, old lcn, clusters)`, by new lcn.
    moves: Vec<(u64, u64, u64)>,
    /// Bytes laid over what is read, by offset.
    patches: Vec<(u64, Vec<u8>)>,
    block: u64,
    blocks: Vec<u64>,
    /// Bytes of data moved to below the new end.
    pub moved: u64,
    /// Shadow copy storage files (`System Volume Information/...`):
    /// moving clusters spoils the shadow copies, so delete these after.
    pub stale: Vec<String>,
}

fn bit(b: &[u8], c: u64) -> bool {
    b.get((c / 8) as usize).is_some_and(|&x| x & (1 << (c % 8)) != 0)
}

fn set_bits(b: &mut [u8], from: u64, len: u64, on: bool) {
    for c in from..from + len {
        let (i, m) = ((c / 8) as usize, 1u8 << (c % 8));
        if let Some(x) = b.get_mut(i) {
            if on {
                *x |= m;
            } else {
                *x &= !m;
            }
        }
    }
}

/// Free stretches of clusters below `n`, as `(length, start)`.
fn free_extents(bits: &[u8], n: u64) -> BTreeSet<(u64, u64)> {
    let mut out = BTreeSet::new();
    let mut c = 0u64;
    let mut start: Option<u64> = None;
    while c < n {
        // Whole bytes at a time where possible.
        if c.is_multiple_of(8) && c + 8 <= n {
            let x = bits.get((c / 8) as usize).copied().unwrap_or(0xFF);
            if x == 0xFF {
                if let Some(s) = start.take() {
                    out.insert((c - s, s));
                }
                c += 8;
                continue;
            }
            if x == 0 {
                start.get_or_insert(c);
                c += 8;
                continue;
            }
        }
        if bit(bits, c) {
            if let Some(s) = start.take() {
                out.insert((c - s, s));
            }
        } else {
            start.get_or_insert(c);
        }
        c += 1;
    }
    if let Some(s) = start {
        out.insert((n - s, s));
    }
    out
}

/// Take up to `want` clusters: the smallest free stretch that holds them
/// all, else the largest there is.
fn alloc(free: &mut BTreeSet<(u64, u64)>, want: u64) -> Option<(u64, u64)> {
    let pick = free.range((want, 0)..).next().copied().or_else(|| free.iter().next_back().copied())?;
    free.remove(&pick);
    let (len, start) = pick;
    let got = len.min(want);
    if len > got {
        free.insert((len - got, start + got));
    }
    Some((start, got))
}

/// Clusters moved: `(new lcn, old lcn, clusters)`.
type Moves = Vec<(u64, u64, u64)>;

/// Give `left` clusters of data now at `old` (from `vcn` on) new places
/// from `free`, onto `out`. `None` when there is no room.
fn place(
    out: &mut Vec<Run>,
    (mut vcn, mut old, mut left): (u64, u64, u64),
    free: &mut BTreeSet<(u64, u64)>,
    bm: &mut [u8],
    moves: &mut Moves,
) -> Option<()> {
    while left > 0 {
        let (start, got) = alloc(free, left)?;
        out.push(Run { vcn, lcn: Some(start), len: got });
        set_bits(bm, start, got, true);
        if start != old {
            moves.push((start, old, got));
        }
        vcn += got;
        old += got;
        left -= got;
    }
    Some(())
}

/// `runs` with what lies at or past cluster `n` moved below it, each
/// piece to the free stretch that fits it best.
fn move_past(runs: &[Run], n: u64, free: &mut BTreeSet<(u64, u64)>, bm: &mut [u8], moves: &mut Moves) -> Option<Vec<Run>> {
    let mut out = Vec::new();
    for r in runs {
        let Some(l) = r.lcn else {
            out.push(*r);
            continue;
        };
        if l + r.len <= n {
            out.push(*r);
            continue;
        }
        let keep = n.saturating_sub(l).min(r.len);
        if keep > 0 {
            out.push(Run { vcn: r.vcn, lcn: Some(l), len: keep });
        }
        place(&mut out, (r.vcn + keep, l + keep, r.len - keep), free, bm, moves)?;
    }
    Some(out)
}

/// `runs` all moved (their clusters must be free in `bm` and `free`), into
/// as few stretches as there can be: for a record that can't hold the
/// longer list [`move_past`] makes.
fn move_all(runs: &[Run], free: &mut BTreeSet<(u64, u64)>, bm: &mut [u8], moves: &mut Moves) -> Option<Vec<Run>> {
    let mut want: u64 = runs.iter().filter(|r| r.lcn.is_some()).map(|r| r.len).sum();
    let mut out = Vec::new();
    let (mut at, mut have) = (0u64, 0u64);
    for r in runs {
        let Some(l) = r.lcn else {
            out.push(*r);
            continue;
        };
        let mut done = 0;
        while done < r.len {
            if have == 0 {
                (at, have) = alloc(free, want)?;
            }
            let take = have.min(r.len - done);
            out.push(Run { vcn: r.vcn + done, lcn: Some(at), len: take });
            set_bits(bm, at, take, true);
            if at != l + done {
                moves.push((at, l + done, take));
            }
            at += take;
            have -= take;
            want -= take;
            done += take;
        }
    }
    // What is left of the last stretch is free again.
    if have > 0 {
        free.insert((have, at));
    }
    Some(out)
}

/// The path of directory record `r` from the root (`/` between names),
/// from `dirs` (record: parent, name); `None` when the chain breaks.
fn dir_path(dirs: &HashMap<u64, (u64, String)>, mut r: u64) -> Option<String> {
    let mut names = Vec::new();
    for _ in 0..1024 {
        if r == ROOT {
            names.reverse();
            return Some(names.join("/"));
        }
        let (p, n) = dirs.get(&r)?;
        names.push(n.as_str());
        r = *p;
    }
    None
}

/// Empty the unnamed `$DATA` of record `b` (a file the backup zeroed):
/// its clusters, which it returns, are freed. `None` when it can't be done
/// in this record alone (resident data, or data listed in other records).
fn empty_data(b: &mut Vec<u8>) -> Result<Option<Vec<Run>>> {
    let Some(list) = attrs(b) else { return Ok(None) };
    if list.iter().any(|a| a.ty == ATTR_LIST) {
        return Ok(None);
    }
    let Some(a) = data_attr(b, "") else { return Ok(None) };
    if !a.nonres || le64(b, a.off + 16) != 0 {
        return Ok(None);
    }
    let runs = runs_of(b, &a)?;
    if !set_runs(b, &a, &[]) {
        return Ok(None);
    }
    let a = data_attr(b, "").expect("still there");
    // No clusters: highest VCN -1, every size 0.
    put64(b, a.off + 24, u64::MAX);
    put64(b, a.off + 40, 0);
    put64(b, a.off + 48, 0);
    put64(b, a.off + 56, 0);
    if has_compressed_size(b, &a) {
        put64(b, a.off + 64, 0);
    }
    Ok(Some(runs))
}

/// Plan shrinking the NTFS volume in `fs` (`old_total` bytes) to
/// `new_total` bytes, read in blocks of `block_size`. Fails, before
/// anything is written anywhere, when it can't be done.
///
/// `drop` names files the backup zeroed (excluded; `/` between names,
/// from the root): their data is not kept, so its clusters count as free
/// (the files are left empty, and deleted after the restore).
pub fn shrink<R: Read + Seek>(
    mut fs: R,
    old_total: u64,
    new_total: u64,
    block_size: u32,
    drop: &[String],
) -> Result<Shrunk<R>> {
    let drop_paths: HashSet<String> = drop.iter().map(|p| p.trim_matches('/').replace('\\', "/").to_lowercase()).collect();
    let drop_names: HashSet<String> =
        drop_paths.iter().map(|p| p.rsplit('/').next().unwrap_or(p).to_string()).collect();
    // Directories (record: parent, name) and files named like one to drop.
    let mut dirs: HashMap<u64, (u64, String)> = HashMap::new();
    let mut cands: Vec<(u64, u64, String)> = Vec::new();
    let bt = boot(&mut fs)?;
    let (cs, rs, bps, spc) = (bt.cs, bt.rs, bt.bps, bt.spc);
    if new_total >= old_total || !new_total.is_multiple_of(bps) {
        return Err(no(format!("{new_total} bytes is not a smaller whole number of sectors")));
    }
    let old_clusters = bt.total_sectors / spc;
    let new_ts = new_total / bps - 1;
    let n = new_ts / spc;
    if n >= old_clusters {
        return Err(no("the new size is not smaller"));
    }

    let (mft_runs, ext, mft_size) = mft_layout(&mut fs, &bt)?;
    let nrec = mft_size / rs;

    // The records to change: those naming clusters past the new end, and
    // the system files whose sizes change.
    let mut kept: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut stale = Vec::new();
    {
        let mut rec_no = 0u64;
        let mut pending: Vec<u8> = Vec::new();
        'runs: for run in &mft_runs {
            let lcn = run.lcn.ok_or_else(|| no("its master file table has a hole in it"))?;
            let (mut pos, mut left) = (lcn * cs, run.len * cs);
            while left > 0 {
                let k = left.min(8 << 20);
                pending.extend(read_at(&mut fs, pos, k as usize)?);
                pos += k;
                left -= k;
                let mut at = 0usize;
                while pending.len() - at >= rs as usize {
                    if rec_no >= nrec {
                        break 'runs;
                    }
                    let mut b = pending[at..at + rs as usize].to_vec();
                    at += rs as usize;
                    let no_ = rec_no;
                    rec_no += 1;
                    // Not in use (the system files are checked for below).
                    if &b[..4] != b"FILE" || le16(&b, 0x16) & 1 == 0 {
                        continue;
                    }
                    if !unfix(&mut b) {
                        return Err(no(format!("file record {no_} is damaged")));
                    }
                    let list = attrs(&b).ok_or_else(|| no(format!("file record {no_} is damaged")))?;
                    let is_dir = le16(&b, 0x16) & 2 != 0;
                    let mut past = false;
                    for a in &list {
                        if a.ty == FILE_NAME && !a.nonres {
                            let v = &b[a.off + usize::from(le16(&b, a.off + 20))..a.off + a.len];
                            if v.len() > 66 {
                                let nl = usize::from(v[64]);
                                if 66 + 2 * nl <= v.len() {
                                    let units: Vec<u16> = (0..nl).map(|i| le16(v, 66 + 2 * i)).collect();
                                    let name = String::from_utf16_lossy(&units);
                                    if name.to_ascii_lowercase().ends_with(VSS_STORE) && !stale.iter().any(|s: &String| s.ends_with(&name)) {
                                        stale.push(format!("System Volume Information/{name}"));
                                    }
                                    // Not a DOS 8.3 alias.
                                    if v[65] != 2 {
                                        let parent = le64(v, 0) & 0xFFFF_FFFF_FFFF;
                                        if is_dir {
                                            dirs.insert(no_, (parent, name));
                                        } else if no_ >= FIRST_USER && drop_names.contains(&name.to_lowercase()) {
                                            cands.push((no_, parent, name));
                                        }
                                    }
                                }
                            }
                        }
                        if !a.nonres {
                            continue;
                        }
                        for r in runs_of(&b, a)? {
                            if let Some(l) = r.lcn {
                                if l + r.len > old_clusters {
                                    return Err(no(format!("file record {no_} names clusters past the end")));
                                }
                                past |= l + r.len > n;
                            }
                        }
                    }
                    if past || [MFT, MFT_MIRR, LOGFILE, BITMAP, BADCLUS].contains(&no_) {
                        kept.insert(no_, b);
                    }
                }
                pending.drain(..at);
            }
        }
    }
    for r in [MFT, MFT_MIRR, LOGFILE, BITMAP, BADCLUS] {
        if !kept.contains_key(&r) {
            return Err(no(format!("system file record {r} is missing")));
        }
    }
    // What each record was, to patch only those that change. Hashes, not
    // copies: a big volume can have a hundred thousand records to keep,
    // and the recovery environment has little memory.
    let original: HashMap<u64, blake3::Hash> = kept.iter().map(|(&r, b)| (r, blake3::hash(b))).collect();
    let mut shapes: HashMap<u64, blake3::Hash> = kept.iter().filter_map(|(&r, b)| Some((r, shape(b)?))).collect();

    // Clean?
    {
        let b = &kept[&LOGFILE];
        let a = data_attr(b, "").ok_or_else(|| no("it has no log"))?;
        let size = le64(b, a.off + 48).min(2 * 65536);
        let log = read_stream(&mut fs, &runs_of(b, &a)?, cs, 0, size)?;
        if !crate::ntfsimg::log_clean(&log) {
            return Err(no("Windows did not close it cleanly (its log still has changes to apply)"));
        }
    }

    // The cluster bitmap, cut to the new size.
    let new_bm_len = n.div_ceil(8).div_ceil(8) * 8;
    let bm_clusters = new_bm_len.div_ceil(cs);
    let old_used: u64;
    let mut bm = {
        let b = &kept[&BITMAP];
        let a = data_attr(b, "").ok_or_else(|| no("it has no cluster bitmap"))?;
        let mut v = attr_value(&mut fs, b, &a, cs)?;
        if (v.len() as u64) < old_clusters.div_ceil(8) {
            return Err(no("its cluster bitmap is too short"));
        }
        old_used = v[..old_clusters.div_ceil(8) as usize].iter().map(|b| u64::from(b.count_ones())).sum();
        v.resize(new_bm_len as usize, 0);
        v.shrink_to_fit();
        v
    };
    // Bits past the end of the volume read as 0 for now; set at the end.
    for c in n..new_bm_len * 8 {
        set_bits(&mut bm, c, 1, false);
    }
    {
        let b = kept.get_mut(&BITMAP).expect("kept");
        let a = data_attr(b, "").ok_or_else(|| no("it has no cluster bitmap"))?;
        if !a.nonres || le64(b, a.off + 16) != 0 {
            return Err(no("its cluster bitmap is laid out oddly"));
        }
        let mut runs = Vec::new();
        for r in runs_of(b, &a)? {
            if r.vcn >= bm_clusters {
                if let Some(l) = r.lcn {
                    set_bits(&mut bm, l, r.len.min(n.saturating_sub(l)), false);
                }
                continue;
            }
            let keep = r.len.min(bm_clusters - r.vcn);
            if let Some(l) = r.lcn
                && keep < r.len
            {
                set_bits(&mut bm, l + keep, (r.len - keep).min(n.saturating_sub(l + keep)), false);
            }
            runs.push(Run { len: keep, ..r });
        }
        if runs.iter().map(|r| r.len).sum::<u64>() != bm_clusters {
            return Err(no("its cluster bitmap is shorter than it says"));
        }
        if !set_runs(b, &a, &runs) {
            return Err(no("its cluster bitmap's record is full"));
        }
        let a = data_attr(b, "").expect("still there");
        put64(b, a.off + 24, bm_clusters - 1);
        put64(b, a.off + 40, bm_clusters * cs);
        put64(b, a.off + 48, new_bm_len);
        put64(b, a.off + 56, new_bm_len);
    }

    // $BadClus: its $Bad stream is as long as the volume.
    cut_bad(kept.get_mut(&BADCLUS).expect("kept"), n, cs)?;

    // The files the backup zeroed: left empty, their clusters free.
    let mut emptied = 0u64;
    {
        let mut recs = BTreeSet::new();
        for (rec, parent, name) in &cands {
            if let Some(dir) = dir_path(&dirs, *parent) {
                let full = if dir.is_empty() { name.clone() } else { format!("{dir}/{name}") };
                if drop_paths.contains(&full.to_lowercase()) {
                    recs.insert(*rec);
                }
            }
        }
        for rec in recs {
            let mut b = match kept.get(&rec) {
                Some(b) => b.clone(),
                None => {
                    let mut b = read_stream(&mut fs, &mft_runs, cs, rec * rs, rs)?;
                    if !unfix(&mut b) {
                        return Err(no(format!("file record {rec} is damaged")));
                    }
                    if let Some(s) = shape(&b) {
                        shapes.insert(rec, s);
                    }
                    b
                }
            };
            let Some(runs) = empty_data(&mut b)? else { continue };
            for r in &runs {
                if let Some(l) = r.lcn {
                    set_bits(&mut bm, l, (l + r.len).min(n).saturating_sub(l), false);
                    emptied += r.len;
                }
            }
            kept.insert(rec, b);
        }
    }
    let old_used = old_used.saturating_sub(emptied);
    std::mem::drop((dirs, cands));

    // Move what is past the new end into free space below it.
    let mut free = free_extents(&bm, n);
    let mut moves: Moves = Vec::new();
    let short = || {
        no(format!(
            "the data on it doesn't fit; it needs at least {} MiB",
            room(old_used * cs, bps) >> 20
        ))
    };
    for (&rec, b) in kept.iter_mut() {
        let mut idx = 0;
        while let Some(a) = attrs(b).and_then(|l| l.get(idx).cloned()) {
            idx += 1;
            if !a.nonres {
                continue;
            }
            let runs = runs_of(b, &a)?;
            if !runs.iter().any(|r| r.lcn.is_some_and(|l| l + r.len > n)) {
                continue;
            }
            let mark = moves.len();
            let out = move_past(&runs, n, &mut free, &mut bm, &mut moves).ok_or_else(short)?;
            if set_runs(b, &a, &merge(out)) {
                continue;
            }
            let full = || no(format!("file record {rec} is too full to take its moved data's new places"));
            if rec < FIRST_USER {
                return Err(full());
            }
            // Too many pieces for its record: put back what was placed,
            // free all its clusters and move all of it, in as few
            // stretches as there are.
            for &(s, _, g) in &moves[mark..] {
                set_bits(&mut bm, s, g, false);
            }
            moves.truncate(mark);
            for r in &runs {
                if let Some(l) = r.lcn {
                    set_bits(&mut bm, l, (l + r.len).min(n).saturating_sub(l), false);
                }
            }
            free = free_extents(&bm, n);
            let out = move_all(&runs, &mut free, &mut bm, &mut moves).ok_or_else(short)?;
            if !set_runs(b, &a, &merge(out)) {
                return Err(full());
            }
        }
    }
    let moved = moves.iter().map(|m| m.2).sum::<u64>() * cs;
    moves.sort_unstable();
    for c in n..new_bm_len * 8 {
        set_bits(&mut bm, c, 1, true);
    }

    // Where the changed records, bitmap and boot sectors now go.
    let fin = |r: u64| kept.get(&r).or_else(|| ext.get(&r));
    let stream_runs = |b: &[u8]| -> Result<Vec<Run>> {
        let a = data_attr(b, "").ok_or_else(|| no("a system file has no data"))?;
        runs_of(b, &a)
    };
    let mut new_mft = stream_runs(fin(MFT).expect("kept"))?;
    for r in ext.keys() {
        let b = fin(*r).expect("ext");
        for a in attrs(b).unwrap_or_default() {
            if a.ty == DATA && a.name.is_empty() && a.nonres {
                new_mft.extend(runs_of(b, &a)?);
            }
        }
    }
    new_mft.sort_by_key(|r| r.vcn);
    let mirr_b = fin(MFT_MIRR).expect("kept");
    let mirr_runs = stream_runs(mirr_b)?;
    let mirr_count = data_attr(mirr_b, "").map_or(0, |a| le64(mirr_b, a.off + 48)) / rs;
    let bm_runs = stream_runs(fin(BITMAP).expect("kept"))?;
    // The records become the patches: moved, not copied, where a record
    // is in one piece (as it nearly always is).
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    for (r, mut raw) in std::mem::take(&mut kept) {
        if original.get(&r) == Some(&blake3::hash(&raw)) {
            continue;
        }
        check_record(r, &raw, shapes.get(&r), n)?;
        refix(&mut raw);
        let mut put = |runs: &[Run], raw: &[u8]| -> Result<()> {
            let mut at = 0usize;
            for (p, len) in pieces(runs, cs, r * rs, rs)? {
                patches.push((p, raw[at..at + len as usize].to_vec()));
                at += len as usize;
            }
            Ok(())
        };
        if r < mirr_count {
            put(&mirr_runs, &raw)?;
        }
        match pieces(&new_mft, cs, r * rs, rs)?.as_slice() {
            &[(p, len)] if len == raw.len() as u64 => patches.push((p, raw)),
            _ => put(&new_mft, &raw)?,
        }
    }
    std::mem::drop(original);
    let mut bm_bytes = bm.clone();
    bm_bytes.resize((bm_clusters * cs) as usize, 0);
    let mut at = 0usize;
    for (p, len) in pieces(&bm_runs, cs, 0, bm_clusters * cs)? {
        patches.push((p, bm_bytes[at..at + len as usize].to_vec()));
        at += len as usize;
    }
    let lcn0 = |runs: &[Run]| runs.first().and_then(|r| r.lcn).ok_or_else(|| no("a system file has no clusters"));
    let mut nb = bt.bytes.clone();
    put64(&mut nb, 0x28, new_ts);
    put64(&mut nb, 0x30, lcn0(&new_mft)?);
    put64(&mut nb, 0x38, lcn0(&mirr_runs)?);
    patches.push((0, nb.clone()));
    patches.push((new_ts * bps, nb));
    patches.sort_by_key(|p| p.0);
    for w in patches.windows(2) {
        if w[0].0 + w[0].1.len() as u64 > w[1].0 {
            return Err(no("its new layout overlaps itself"));
        }
    }

    // The blocks to write: every one holding a cluster in use, the tail
    // (the boot sector's copy) and anything patched.
    let block = u64::from(block_size).max(4096);
    let mut blocks = Vec::new();
    let mut pi = 0usize;
    let mut k = 0u64;
    while k < new_total {
        let e = (k + block).min(new_total);
        while pi < patches.len() && patches[pi].0 + patches[pi].1.len() as u64 <= k {
            pi += 1;
        }
        let patched = pi < patches.len() && patches[pi].0 < e;
        let tail = e > n * cs;
        let c1 = e.div_ceil(cs).min(n);
        let any = patched || tail || (k / cs..c1).any(|c| bit(&bm, c));
        if any {
            blocks.push(k);
        }
        k = e;
    }
    Ok(Shrunk {
        fs,
        cs,
        new_total,
        clusters: n,
        used: bm,
        moves,
        patches,
        block,
        blocks,
        moved,
        stale: if moved > 0 { stale } else { Vec::new() },
    })
}

impl<R: Read + Seek> Shrunk<R> {
    /// Where new cluster `c`'s data was.
    fn source(&self, c: u64) -> u64 {
        let i = self.moves.partition_point(|m| m.0 <= c);
        if i > 0 {
            let (new, old, len) = self.moves[i - 1];
            if c < new + len {
                return old + (c - new);
            }
        }
        c
    }

    /// Clusters in the new volume.
    pub fn clusters(&self) -> u64 {
        self.clusters
    }
}

impl<R: crate::pipeline::Pieces> BlockSource for Shrunk<R> {
    fn total_bytes(&self) -> u64 {
        self.new_total
    }
    fn block_size(&self) -> u32 {
        self.block as u32
    }
    fn len(&self) -> usize {
        self.blocks.len()
    }
    fn block(&self, i: usize) -> (u64, u32) {
        let a = self.blocks[i];
        (a, (self.new_total - a).min(self.block) as u32)
    }
    fn read(&mut self, i: usize) -> Result<Vec<u8>> {
        self.fetch(i)?.assemble(None)
    }
    /// The block's clusters in use, from wherever they were, then the
    /// patches; clusters not in use stay zero.
    fn fetch(&mut self, i: usize) -> Result<crate::pipeline::Fetched> {
        use crate::pipeline::{Fetched, Piece, PieceSrc};
        let (a, len) = self.block(i);
        let e = a + u64::from(len);
        let mut pieces = Vec::new();
        let cs = self.cs;
        let c1 = e.div_ceil(cs).min(self.clusters);
        let mut c = a / cs;
        while c < c1 {
            if !bit(&self.used, c) {
                c += 1;
                continue;
            }
            let src = self.source(c);
            let mut k = 1;
            while c + k < c1 && bit(&self.used, c + k) && self.source(c + k) == src + k {
                k += 1;
            }
            let from = a.max(c * cs);
            let to = e.min((c + k) * cs);
            let pos = src * cs + (from - c * cs);
            self.fs
                .pieces(pos, (to - from) as usize, (from - a) as usize, &mut pieces)
                .map_err(|e| Error::Invalid(format!("reading the backup at {pos:#x}: {e}")))?;
            c += k;
        }
        let first = self.patches.partition_point(|p| p.0 + p.1.len() as u64 <= a);
        for (p, data) in &self.patches[first..] {
            if *p >= e {
                break;
            }
            let from = (*p).max(a);
            let to = (p + data.len() as u64).min(e);
            pieces.push(Piece {
                at: (from - a) as usize,
                from: PieceSrc::Plain(std::sync::Arc::new(data[(from - p) as usize..(to - p) as usize].to_vec())),
                skip: 0,
                n: (to - from) as usize,
            });
        }
        Ok(Fetched { len: len as usize, pieces })
    }
    /// Every block holding data is in the list.
    fn zeros(&self) -> Option<Vec<(u64, u64)>> {
        Some(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runlists_round_trip() {
        let runs = vec![
            Run { vcn: 0, lcn: Some(786_432), len: 64 },
            Run { vcn: 64, lcn: None, len: 16 },
            Run { vcn: 80, lcn: Some(12), len: 300_000 },
            Run { vcn: 300_080, lcn: Some(5_000_000_000), len: 1 },
            Run { vcn: 300_081, lcn: Some(127), len: 128 },
        ];
        let mp = encode_runs(&runs);
        assert_eq!(decode_runs(&mp, 0).unwrap(), runs);
        // A known encoding: 0x21 0x18 0x34 0x56 = 24 clusters at 0x5634.
        assert_eq!(
            decode_runs(&[0x21, 0x18, 0x34, 0x56, 0], 0).unwrap(),
            vec![Run { vcn: 0, lcn: Some(0x5634), len: 0x18 }]
        );
        assert_eq!(encode_runs(&[Run { vcn: 0, lcn: Some(0x5634), len: 0x18 }]), vec![0x21, 0x18, 0x34, 0x56, 0]);
        for v in [0i64, 1, -1, 127, 128, -128, -129, 32767, 32768, i64::MAX, i64::MIN] {
            assert_eq!(signed(&signed_bytes(v)), v, "{v}");
        }
    }

    #[test]
    fn merges_and_allocates() {
        let m = merge(vec![
            Run { vcn: 0, lcn: Some(10), len: 5 },
            Run { vcn: 5, lcn: Some(15), len: 5 },
            Run { vcn: 10, lcn: None, len: 2 },
            Run { vcn: 12, lcn: None, len: 2 },
            Run { vcn: 14, lcn: Some(30), len: 1 },
        ]);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0], Run { vcn: 0, lcn: Some(10), len: 10 });
        // Free: 2..5 (3), 8..16 (8), 20..24 (4) of 24.
        let mut bits = vec![0xFFu8; 3];
        for c in (2..5).chain(8..16).chain(20..24) {
            set_bits(&mut bits, c, 1, false);
        }
        let mut free = free_extents(&bits, 24);
        assert_eq!(free.iter().copied().collect::<Vec<_>>(), vec![(3, 2), (4, 20), (8, 8)]);
        // Best fit, then the largest piece.
        assert_eq!(alloc(&mut free, 4), Some((20, 4)));
        assert_eq!(alloc(&mut free, 10), Some((8, 8)));
        assert_eq!(alloc(&mut free, 2), Some((2, 2)));
        assert_eq!(alloc(&mut free, 2), Some((4, 1)));
        assert_eq!(alloc(&mut free, 1), None);
    }

    #[test]
    fn update_sequences_round_trip() {
        let mut r = vec![0u8; 1024];
        r[..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes());
        r[0x30..0x32].copy_from_slice(&[7, 0]);
        r[510] = 0xAB;
        r[1023] = 0xCD;
        let plain = r.clone();
        refix(&mut r);
        assert_eq!(&r[510..512], &[7, 0]);
        assert!(unfix(&mut r));
        // The array now holds the bytes it stood in for.
        assert_eq!(&r[0x32..0x36], &[0xAB, 0, 0, 0xCD]);
        assert_eq!(r[..0x32], plain[..0x32]);
        assert_eq!(r[0x36..], plain[0x36..]);
    }

    /// A 1 KiB file record holding one non-resident unnamed `$DATA` with
    /// `runs`.
    fn record_with_data(runs: &[Run]) -> Vec<u8> {
        let mut b = vec![0u8; 1024];
        b[..4].copy_from_slice(b"FILE");
        put32(&mut b, 0x1C, 1024);
        b[0x14] = 0x38;
        let off = 0x38;
        let mp = encode_runs(runs);
        let len = (64 + mp.len()).div_ceil(8) * 8;
        put32(&mut b, off, DATA);
        put32(&mut b, off + 4, len as u32);
        b[off + 8] = 1;
        b[off + 32] = 64;
        let clusters: u64 = runs.iter().map(|r| r.len).sum();
        put64(&mut b, off + 24, clusters - 1);
        put64(&mut b, off + 40, clusters * 4096);
        put64(&mut b, off + 48, clusters * 4096 - 100);
        put64(&mut b, off + 56, clusters * 4096 - 100);
        b[off + 64..off + 64 + mp.len()].copy_from_slice(&mp);
        put32(&mut b, off + len, END);
        put32(&mut b, 0x18, (off + len + 8) as u32);
        b
    }

    #[test]
    fn empties_a_dropped_files_data() {
        let runs = vec![Run { vcn: 0, lcn: Some(1000), len: 50 }, Run { vcn: 50, lcn: Some(90_000), len: 7 }];
        let mut b = record_with_data(&runs);
        assert_eq!(runs_of(&b, &data_attr(&b, "").unwrap()).unwrap(), runs);
        assert_eq!(empty_data(&mut b).unwrap(), Some(runs));
        let a = data_attr(&b, "").unwrap();
        assert!(runs_of(&b, &a).unwrap().is_empty());
        assert_eq!(le64(&b, a.off + 24), u64::MAX);
        assert_eq!([40, 48, 56].map(|o| le64(&b, a.off + o)), [0, 0, 0]);
        assert_eq!(a.len, 72, "the attribute shrinks to its header and an empty runlist");
        assert_eq!(le32(&b, a.off + a.len), END);
        assert_eq!(le32(&b, 0x18) as usize, a.off + a.len + 8);
        // Resident data, or data listed elsewhere: left alone.
        let mut r = record_with_data(&[Run { vcn: 0, lcn: Some(5), len: 1 }]);
        r[0x38 + 8] = 0;
        assert_eq!(empty_data(&mut r).unwrap(), None);
    }

    /// `$BadClus` (record 8) as Windows 11 formats it: the used part, from
    /// a 2 GB volume (490,479 clusters of 4 KiB). Its `$Bad` stream is not
    /// sparse-flagged: a 64-byte header, the name at 64, the mapping pairs
    /// (one hole as long as the volume) at 72.
    const BADCLUS: &str = "\
        46494c4530000300f35320000000000008000100380001007801000000040000\
        0000000000000000050000000800000004000000000000001000000060000000\
        00001800000000004800000018000000248bc4277e84dd01248bc4277e84dd01\
        248bc4277e84dd01248bc4277e84dd0106000000000000000000000000000000\
        0000000000010000000000000000000000000000000000003000000070000000\
        000018000000030052000000180001000500000000000500248bc4277e84dd01\
        248bc4277e84dd01248bc4277e84dd01248bc4277e84dd010000000000000000\
        000000000000000006000000000000000803240042006100640043006c007500\
        7300000000000000800000001800000000001800000002000000000018000000\
        800000005000000001044000000001000000000000000000ee7b070000000000\
        480000000000000000f0be770000000000f0be77000000000000000000000000\
        240042006100640003ef7b0700000000ffffffff00000000";

    fn badclus() -> Vec<u8> {
        let mut b: Vec<u8> =
            (0..BADCLUS.len() / 2).map(|i| u8::from_str_radix(&BADCLUS[2 * i..2 * i + 2], 16).unwrap()).collect();
        b.resize(1024, 0);
        b
    }

    #[test]
    fn cutting_the_bad_cluster_list_keeps_its_name() {
        // A shrink wrote the compressed size over `$Bad`'s name (mapping
        // pairs at 72 taken for a 72-byte header): Windows then found
        // record 8 corrupt, would not mount the volume, and a system
        // volume stopped with NTFS_FILE_SYSTEM on boot.
        let mut b = badclus();
        let before = shape(&b).unwrap();
        let a = data_attr(&b, "$Bad").unwrap();
        assert!(!has_compressed_size(&b, &a));
        assert_eq!(runs_of(&b, &a).unwrap(), vec![Run { vcn: 0, lcn: None, len: 490_479 }]);
        let n = 293_630u64;
        cut_bad(&mut b, n, 4096).unwrap();
        let a = data_attr(&b, "$Bad").expect("$Bad is still found by its name");
        assert_eq!(&b[a.off + 64..a.off + 72], &[0x24, 0, 0x42, 0, 0x61, 0, 0x64, 0], "the name is intact");
        assert_eq!(runs_of(&b, &a).unwrap(), vec![Run { vcn: 0, lcn: None, len: n }]);
        assert_eq!(le64(&b, a.off + 24), n - 1);
        assert_eq!([40, 48].map(|o| le64(&b, a.off + o)), [n * 4096; 2]);
        assert_eq!(le64(&b, a.off + 56), 0, "nothing was initialized, and still isn't");
        assert_eq!(shape(&b), Some(before));
        check_record(8, &b, Some(&before), n).unwrap();
        // Everything before $Bad is as it was.
        let orig = badclus();
        assert_eq!(b[..a.off], orig[..a.off]);
    }

    #[test]
    fn compressed_size_only_in_long_headers() {
        let mut b = record_with_data(&[Run { vcn: 0, lcn: Some(5), len: 3 }]);
        let a = data_attr(&b, "").unwrap();
        assert!(!has_compressed_size(&b, &a), "unnamed, mapping pairs at 64");
        b[a.off + 32] = 72;
        assert!(has_compressed_size(&b, &a), "unnamed, mapping pairs at 72");
        // Named, its name at 72: a compressed or sparse named stream.
        b[a.off + 9] = 1;
        b[a.off + 10] = 72;
        assert!(has_compressed_size(&b, &a));
        b[a.off + 10] = 64;
        assert!(!has_compressed_size(&b, &a), "named, its name at 64");
    }

    #[test]
    fn a_damaging_rewrite_is_caught() {
        let b = badclus();
        let s = shape(&b).unwrap();
        check_record(8, &b, Some(&s), 490_479).unwrap();
        // The name wiped, as the bug did.
        let mut d = b.clone();
        let a = data_attr(&d, "$Bad").unwrap();
        d[a.off + 64..a.off + 72].fill(0);
        assert!(check_record(8, &d, Some(&s), 490_479).is_err());
        // Clusters left past the new end.
        let r = record_with_data(&[Run { vcn: 0, lcn: Some(1000), len: 10 }]);
        assert!(check_record(30, &r, shape(&r).as_ref(), 1005).is_err());
        check_record(30, &r, shape(&r).as_ref(), 1010).unwrap();
    }

    #[test]
    fn finds_directory_paths() {
        let mut dirs = HashMap::new();
        dirs.insert(40, (ROOT, "Users".to_string()));
        dirs.insert(41, (40, "me".to_string()));
        dirs.insert(42, (99, "orphan".to_string()));
        assert_eq!(dir_path(&dirs, ROOT).as_deref(), Some(""));
        assert_eq!(dir_path(&dirs, 41).as_deref(), Some("Users/me"));
        assert_eq!(dir_path(&dirs, 42), None);
        dirs.insert(50, (51, "a".to_string()));
        dirs.insert(51, (50, "b".to_string()));
        assert_eq!(dir_path(&dirs, 50), None, "a loop ends");
    }

    #[test]
    fn moving_all_of_a_file_uses_fewer_pieces() {
        // 1000 clusters, new end at 600. A file: 10 pieces of 10 below
        // the end, every other cluster stretch, and 100 clusters past it.
        let n = 600u64;
        let mut runs = Vec::new();
        for k in 0..10u64 {
            runs.push(Run { vcn: k * 10, lcn: Some(k * 20), len: 10 });
        }
        runs.push(Run { vcn: 100, lcn: Some(800), len: 100 });
        // Free below the end: the 10-cluster gaps between its pieces, and 200..600.
        let mut bm = vec![0u8; 1000 / 8];
        for r in &runs {
            set_bits(&mut bm, r.lcn.unwrap(), r.len, true);
        }
        set_bits(&mut bm, 200, 50, true);
        for k in 0..20u64 {
            set_bits(&mut bm, 260 + k * 17, 3, true);
        }
        let (mut b1, mut m1) = (bm.clone(), Vec::new());
        let past = move_past(&runs, n, &mut free_extents(&bm, n), &mut b1, &mut m1).unwrap();
        // All of it: free its own clusters first.
        let mut b2 = bm.clone();
        for r in &runs {
            let l = r.lcn.unwrap();
            set_bits(&mut b2, l, (l + r.len).min(n).saturating_sub(l), false);
        }
        let mut m2 = Vec::new();
        let all = merge(move_all(&runs, &mut free_extents(&b2, n), &mut b2, &mut m2).unwrap());
        assert!(all.len() < merge(past).len(), "{all:?}");
        // Same length, every cluster below the end, each old cluster read once.
        assert_eq!(all.iter().map(|r| r.len).sum::<u64>(), 200);
        assert!(all.iter().all(|r| r.lcn.unwrap() + r.len <= n));
        let mut olds: Vec<u64> = Vec::new();
        for r in &all {
            for i in 0..r.len {
                let new = r.lcn.unwrap() + i;
                let old = m2.iter().find(|m| new >= m.0 && new < m.0 + m.2).map_or(new, |m| m.1 + (new - m.0));
                let want = runs.iter().find(|x| r.vcn + i >= x.vcn && r.vcn + i < x.vcn + x.len).unwrap();
                assert_eq!(old, want.lcn.unwrap() + (r.vcn + i - want.vcn));
                olds.push(old);
            }
        }
        olds.sort_unstable();
        olds.dedup();
        assert_eq!(olds.len(), 200);
    }
}
