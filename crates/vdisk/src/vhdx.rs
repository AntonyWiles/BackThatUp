//! VHDX (Hyper-V generation 2 format, MS-VHDX 1.0).
//!
//! Layout: a file type identifier, two headers (the valid one with the
//! higher sequence number is current), two copies of a region table
//! pointing to the block allocation table (BAT) and the metadata region,
//! and a log.
//!
//! The log matters here: Hyper-V writes metadata changes (BAT entries,
//! say) to the log first and applies them to their place later, so a file
//! read from a shadow copy while its VM runs usually has entries still to
//! apply. They are applied in memory, as an overlay on the file, before
//! anything else is read (see [`replay_log`]); the file is never written.
//!
//! The BAT has one entry per payload block (1 MiB to 256 MiB, usually
//! 32 MiB) and, after every `chunk_ratio` of them, one for a sector bitmap
//! block. Only differencing disks use sector bitmaps: a block that is
//! partly in the child has one bit per logical sector, set when the
//! sector is in the child and clear when it comes from the parent.

use std::collections::HashMap;
use std::io;
use std::sync::Mutex;

use crate::Error;
use crate::crc::crc32c_skip;
use crate::file::{HostFile, PAGE, guid_str, le16, le32, le64, utf16le};
use crate::layer::{Layer, ParentRef, Piece};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

const BAT_GUID: &str = "2DC27766-F623-4200-9D64-115E9BFD4A08";
const METADATA_GUID: &str = "8B7CA206-4790-4B9A-B8FE-575F050F886E";
const FILE_PARAMETERS: &str = "CAA16737-FA36-4D43-B3B6-33F0AA44E76B";
const VIRTUAL_DISK_SIZE: &str = "2FA54224-CD1B-4876-B211-5DBED83BF4B8";
const LOGICAL_SECTOR_SIZE: &str = "8141BF1D-A96F-4709-BA47-F233A8FAAB5F";
const PHYSICAL_SECTOR_SIZE: &str = "CDA348C7-445D-4471-9CC9-E9885251C556";
const VIRTUAL_DISK_ID: &str = "BECA12AB-B2E6-4523-93EF-C309E000C746";
const PARENT_LOCATOR: &str = "A8D35F2D-B30B-454D-ABF7-D3D84834AB0C";

// Payload block states.
const NOT_PRESENT: u64 = 0;
const UNDEFINED: u64 = 1;
const ZERO: u64 = 2;
const UNMAPPED: u64 = 3;
const FULLY_PRESENT: u64 = 6;
const PARTIALLY_PRESENT: u64 = 7;

/// Largest disk the format allows (64 TiB).
const MAX_SIZE: u64 = 64 << 40;

pub struct Vhdx {
    file: HostFile,
    size: u64,
    block_size: u64,
    logical_sector: u32,
    pub physical_sector: u32,
    chunk_ratio: u64,
    bat: Vec<u64>,
    parent: Option<ParentRef>,
    data_write_guid: String,
    pub disk_id: String,
    /// Log entries applied in memory when the file was opened.
    pub replayed: u32,
    bitmaps: Mutex<HashMap<u64, std::sync::Arc<Vec<u8>>>>,
}

/// Does the file start with the VHDX identifier?
pub fn is_vhdx(file: &HostFile) -> bool {
    file.read_vec(0, 8).is_ok_and(|b| b == b"vhdxfile")
}

struct Header {
    seq: u64,
    data_write_guid: String,
    log_guid: [u8; 16],
    log_length: u64,
    log_offset: u64,
}

fn header(b: &[u8]) -> Option<Header> {
    if &b[..4] != b"head" || crc32c_skip(b, Some(4)) != le32(b, 4) {
        return None;
    }
    Some(Header {
        seq: le64(b, 8),
        data_write_guid: guid_str(&b[32..48]),
        log_guid: b[48..64].try_into().expect("16 bytes"),
        log_length: u64::from(le32(b, 68)),
        log_offset: le64(b, 72),
    })
}

/// An entry of the log, checked.
struct Entry {
    pos: u64,
    len: u64,
    tail: u64,
    seq: u64,
}

/// Read `len` bytes of the circular log from `pos` (relative to its start).
fn log_read(file: &HostFile, h: &Header, pos: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; len as usize];
    let mut done = 0u64;
    let mut p = pos % h.log_length;
    while done < len {
        let n = (len - done).min(h.log_length - p);
        file.read_at(h.log_offset + p, &mut out[done as usize..(done + n) as usize])?;
        done += n;
        p = (p + n) % h.log_length;
    }
    Ok(out)
}

/// The entry at `pos`, if a valid one for this log starts there.
fn log_entry(file: &HostFile, h: &Header, pos: u64) -> io::Result<Option<(Entry, Vec<u8>)>> {
    let head = log_read(file, h, pos, PAGE)?;
    if &head[..4] != b"loge" || head[32..48] != h.log_guid {
        return Ok(None);
    }
    let len = u64::from(le32(&head, 8));
    let tail = u64::from(le32(&head, 12));
    let count = u64::from(le32(&head, 24));
    if len < PAGE || !len.is_multiple_of(PAGE) || len > h.log_length || !tail.is_multiple_of(PAGE) || tail >= h.log_length {
        return Ok(None);
    }
    let desc_bytes = (64 + 32 * count).div_ceil(PAGE) * PAGE;
    if desc_bytes > len {
        return Ok(None);
    }
    let all = log_read(file, h, pos, len)?;
    if crc32c_skip(&all, Some(4)) != le32(&all, 4) {
        return Ok(None);
    }
    let seq = le64(&all, 16);
    Ok(Some((Entry { pos, len, tail, seq }, all)))
}

/// Apply the log's active sequence to `file`'s overlay. Returns how many
/// entries were applied.
///
/// Every 4 KiB step of the log is tried as an entry start. The active
/// sequence is the one ending in the entry with the highest sequence
/// number whose tail leads, entry by entry with consecutive sequence
/// numbers, back to it. Its entries are applied oldest first: zero
/// descriptors clear file ranges, data descriptors replace 4 KiB pages.
fn replay_log(file: &mut HostFile, h: &Header) -> Result<u32, Error> {
    if h.log_guid == [0; 16] {
        return Ok(0);
    }
    if h.log_length == 0 || !h.log_length.is_multiple_of(MIB) || !h.log_offset.is_multiple_of(MIB) {
        return Err(Error::Format("the log's position is not valid".into()));
    }
    let mut found: Vec<(Entry, Vec<u8>)> = Vec::new();
    let mut pos = 0;
    while pos < h.log_length {
        if let Some(e) = log_entry(file, h, pos)? {
            found.push(e);
        }
        pos += PAGE;
    }
    if found.is_empty() {
        return Ok(0);
    }
    let by_pos: HashMap<u64, usize> = found.iter().enumerate().map(|(i, (e, _))| (e.pos, i)).collect();
    let mut heads: Vec<usize> = (0..found.len()).collect();
    heads.sort_by_key(|&i| std::cmp::Reverse(found[i].0.seq));
    let mut chain: Vec<usize> = Vec::new();
    for &hd in &heads {
        let last = &found[hd].0;
        let Some(&first) = by_pos.get(&last.tail) else { continue };
        let mut c = vec![first];
        let mut ok = false;
        while c.len() <= found.len() {
            let cur = &found[*c.last().expect("not empty")].0;
            if cur.pos == last.pos {
                ok = cur.seq == last.seq;
                break;
            }
            let next = (cur.pos + cur.len) % h.log_length;
            match by_pos.get(&next) {
                Some(&n) if found[n].0.seq == cur.seq + 1 => c.push(n),
                _ => break,
            }
        }
        if ok {
            chain = c;
            break;
        }
    }
    let mut applied = 0;
    for i in chain {
        let (e, all) = &found[i];
        let count = le32(all, 24) as usize;
        let mut data_at = ((64 + 32 * count as u64).div_ceil(PAGE) * PAGE) as usize;
        for d in 0..count {
            let desc = &all[64 + 32 * d..96 + 32 * d];
            let off = le64(desc, 16);
            if le64(desc, 24) != e.seq || !off.is_multiple_of(PAGE) {
                return Err(Error::Format("a log descriptor doesn't match its entry".into()));
            }
            match &desc[..4] {
                b"zero" => {
                    let n = le64(desc, 8);
                    if !n.is_multiple_of(PAGE) || n > 1 << 40 {
                        return Err(Error::Format("a log zero descriptor has a bad length".into()));
                    }
                    let mut p = off;
                    while p < off + n {
                        file.set_page(p, None);
                        p += PAGE;
                    }
                }
                b"desc" => {
                    let Some(s) = all.get(data_at..data_at + PAGE as usize) else {
                        return Err(Error::Format("a log entry is missing a data sector".into()));
                    };
                    if &s[..4] != b"data"
                        || (u64::from(le32(s, 4)) << 32 | u64::from(le32(s, 4092))) != e.seq
                    {
                        return Err(Error::Format("a log data sector doesn't match its entry".into()));
                    }
                    let mut page = vec![0u8; PAGE as usize];
                    page[..8].copy_from_slice(&desc[8..16]);
                    page[8..4092].copy_from_slice(&s[8..4092]);
                    page[4092..].copy_from_slice(&desc[4..8]);
                    file.set_page(off, Some(page.into_boxed_slice()));
                    data_at += PAGE as usize;
                }
                _ => return Err(Error::Format("a log descriptor has an unknown type".into())),
            }
        }
        applied += 1;
    }
    Ok(applied)
}

impl Vhdx {
    pub fn open(mut file: HostFile) -> Result<Vhdx, Error> {
        let shown = file.path.display().to_string();
        let bad = |why: &str| Error::Format(format!("{shown}: {why}"));
        if !is_vhdx(&file) {
            return Err(bad("not a VHDX file"));
        }
        let h1 = header(&file.read_vec(64 * KIB, 4096)?);
        let h2 = header(&file.read_vec(128 * KIB, 4096)?);
        let h = match (h1, h2) {
            (Some(a), Some(b)) => {
                if a.seq >= b.seq {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => return Err(bad("neither VHDX header is valid")),
        };
        let replayed = replay_log(&mut file, &h).map_err(|e| bad(&format!("replaying the log: {e}")))?;

        let mut regions = None;
        for at in [192 * KIB, 256 * KIB] {
            let r = file.read_vec(at, 64 * KIB as usize)?;
            if &r[..4] == b"regi" && crc32c_skip(&r, Some(4)) == le32(&r, 4) {
                regions = Some(r);
                break;
            }
        }
        let r = regions.ok_or_else(|| bad("neither region table is valid"))?;
        let count = (le32(&r, 8) as usize).min(2047);
        let (mut bat_at, mut meta_at) = (None, None);
        for i in 0..count {
            let e = &r[16 + i * 32..48 + i * 32];
            let id = guid_str(&e[..16]);
            let (off, len, required) = (le64(e, 16), u64::from(le32(e, 24)), le32(e, 28) & 1 != 0);
            match id.as_str() {
                BAT_GUID => bat_at = Some((off, len)),
                METADATA_GUID => meta_at = Some((off, len)),
                _ if required => return Err(bad(&format!("it needs a feature this reader doesn't know ({id})"))),
                _ => {}
            }
        }
        let (bat_off, bat_len) = bat_at.ok_or_else(|| bad("no block table"))?;
        let (meta_off, meta_len) = meta_at.ok_or_else(|| bad("no metadata region"))?;
        if !(64 * KIB..=64 * MIB).contains(&meta_len) {
            return Err(bad("the metadata region has a bad size"));
        }
        let meta = file.read_vec(meta_off, meta_len as usize)?;
        if &meta[..8] != b"metadata" {
            return Err(bad("the metadata table is missing"));
        }
        let mut items: HashMap<String, &[u8]> = HashMap::new();
        for i in 0..(le16(&meta, 10) as usize).min(2047) {
            let e = &meta[32 + i * 32..64 + i * 32];
            let id = guid_str(&e[..16]);
            let (off, len) = (le32(e, 16) as usize, le32(e, 20) as usize);
            let required = le32(e, 24) & 4 != 0;
            let Some(v) = meta.get(off..off.saturating_add(len)) else {
                return Err(bad("a metadata item is outside its region"));
            };
            if required
                && ![FILE_PARAMETERS, VIRTUAL_DISK_SIZE, LOGICAL_SECTOR_SIZE, PHYSICAL_SECTOR_SIZE, VIRTUAL_DISK_ID, PARENT_LOCATOR]
                    .contains(&id.as_str())
            {
                return Err(bad(&format!("it needs a feature this reader doesn't know ({id})")));
            }
            items.insert(id, v);
        }
        let item = |id: &str, n: usize| -> Result<&[u8], Error> {
            items.get(id).copied().filter(|v| v.len() >= n).ok_or_else(|| bad(&format!("metadata item {id} is missing")))
        };
        let params = item(FILE_PARAMETERS, 8)?;
        let block_size = u64::from(le32(params, 0));
        let has_parent = le32(params, 4) & 2 != 0;
        let size = le64(item(VIRTUAL_DISK_SIZE, 8)?, 0);
        let logical_sector = le32(item(LOGICAL_SECTOR_SIZE, 4)?, 0);
        let physical_sector = items.get(PHYSICAL_SECTOR_SIZE).filter(|v| v.len() >= 4).map_or(4096, |v| le32(v, 0));
        let disk_id = items.get(VIRTUAL_DISK_ID).filter(|v| v.len() >= 16).map(|v| guid_str(v)).unwrap_or_default();
        if !(MIB..=256 * MIB).contains(&block_size) || !block_size.is_power_of_two() {
            return Err(bad(&format!("unlikely block size {block_size}")));
        }
        if logical_sector != 512 && logical_sector != 4096 {
            return Err(bad(&format!("unlikely sector size {logical_sector}")));
        }
        if size == 0 || size > MAX_SIZE || !size.is_multiple_of(u64::from(logical_sector)) {
            return Err(bad(&format!("unlikely disk size {size}")));
        }
        let chunk_ratio = (1u64 << 23) * u64::from(logical_sector) / block_size;
        let blocks = size.div_ceil(block_size);
        let entries = if has_parent {
            blocks.div_ceil(chunk_ratio) * (chunk_ratio + 1)
        } else {
            blocks + (blocks - 1) / chunk_ratio
        };
        if entries * 8 > bat_len {
            return Err(bad("the block table is smaller than the disk"));
        }
        let raw = file.read_vec(bat_off, (entries * 8) as usize)?;
        let bat: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();

        let parent = if has_parent {
            let loc = item(PARENT_LOCATOR, 20)?;
            let n = le16(loc, 18) as usize;
            let mut kv: HashMap<String, String> = HashMap::new();
            for i in 0..n.min(256) {
                let Some(e) = loc.get(20 + i * 12..32 + i * 12) else { break };
                let (ko, vo) = (le32(e, 0) as usize, le32(e, 4) as usize);
                let (kl, vl) = (le16(e, 8) as usize, le16(e, 10) as usize);
                let (Some(k), Some(v)) = (loc.get(ko..ko + kl), loc.get(vo..vo + vl)) else { continue };
                kv.insert(utf16le(k), utf16le(v));
            }
            let linkage = kv
                .get("parent_linkage")
                .map(|s| s.trim_matches(['{', '}']).to_uppercase())
                .ok_or_else(|| bad("the parent locator has no parent_linkage"))?;
            let paths: Vec<String> = ["relative_path", "absolute_win32_path", "volume_path"]
                .iter()
                .filter_map(|k| kv.get(*k).cloned())
                .collect();
            Some(ParentRef { linkage, name: String::new(), paths })
        } else {
            None
        };
        Ok(Vhdx {
            file,
            size,
            block_size,
            logical_sector,
            physical_sector,
            chunk_ratio,
            bat,
            parent,
            data_write_guid: h.data_write_guid,
            disk_id,
            replayed,
            bitmaps: Mutex::new(HashMap::new()),
        })
    }

    fn bitmap(&self, chunk: u64) -> io::Result<Option<std::sync::Arc<Vec<u8>>>> {
        if let Some(b) = self.bitmaps.lock().expect("bitmaps lock").get(&chunk) {
            return Ok(Some(b.clone()));
        }
        let idx = (chunk * (self.chunk_ratio + 1) + self.chunk_ratio) as usize;
        let Some(&e) = self.bat.get(idx) else { return Ok(None) };
        if e & 7 != FULLY_PRESENT {
            return Ok(None);
        }
        let b = std::sync::Arc::new(self.file.read_vec((e >> 20) * MIB, MIB as usize)?);
        let mut cache = self.bitmaps.lock().expect("bitmaps lock");
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(chunk, b.clone());
        Ok(Some(b))
    }
}

impl Layer for Vhdx {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        self.logical_sector
    }
    fn file(&self) -> &HostFile {
        &self.file
    }
    fn parent(&self) -> Option<&ParentRef> {
        self.parent.as_ref()
    }
    fn kind(&self) -> &'static str {
        if self.parent.is_some() { "differencing VHDX" } else { "VHDX" }
    }
    fn identity(&self) -> String {
        self.data_write_guid.clone()
    }

    fn map(&self, offset: u64, len: u64) -> io::Result<(Piece, u64)> {
        let block = offset / self.block_size;
        let within = offset % self.block_size;
        let run = len.min(self.block_size - within);
        let idx = (block + block / self.chunk_ratio) as usize;
        let e = self.bat.get(idx).copied().unwrap_or(0);
        let diff = self.parent.is_some();
        let data = (e >> 20) * MIB + within;
        Ok(match e & 7 {
            FULLY_PRESENT => (Piece::Data(data), run),
            PARTIALLY_PRESENT if diff => {
                let chunk = block / self.chunk_ratio;
                let Some(bm) = self.bitmap(chunk)? else {
                    return Ok((Piece::Parent, run));
                };
                let ss = u64::from(self.logical_sector);
                // Sector index within the chunk.
                let base = (block % self.chunk_ratio) * (self.block_size / ss);
                let bit = |s: u64| bm.get((s / 8) as usize).is_some_and(|b| b & (1 << (s % 8)) != 0);
                let first = within / ss;
                let here = bit(base + first);
                let last = (within + run).div_ceil(ss);
                let mut s = first + 1;
                while s < last && bit(base + s) == here {
                    s += 1;
                }
                let n = (s * ss - within).min(run);
                (if here { Piece::Data(data) } else { Piece::Parent }, n)
            }
            NOT_PRESENT | UNDEFINED if diff => (Piece::Parent, run),
            NOT_PRESENT | UNDEFINED | ZERO | UNMAPPED | PARTIALLY_PRESENT => (Piece::Zero, run),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("block {block} has an unknown state {}", e & 7),
                ));
            }
        })
    }
}
