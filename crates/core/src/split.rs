//! Split layout: one file per backup, written once and never changed.
//!
//! A job's backups sit next to each other in its folder, named after the
//! job (its *stem*), the backup's number, when it was made and whether it
//! is full:
//!
//! ```text
//! C-drive-00003-20261205-125301-full.btu        a backup, in one piece
//! C-drive-00004-20261206-125301-incr.btu        a backup in pieces: the
//! C-drive-00004-20261206-125301-incr.btu.002    first one is named like the
//! C-drive-00004-20261206-125301-incr.btu.003    others, the rest numbered
//! ```
//!
//! A backup's pieces, joined, are one file:
//!
//! ```text
//! offset   size   field
//! 0        4096   header: magic "BTUSPLIT", backup number u32, stem
//!                 (u16 length + UTF-8), first 16 bytes of BLAKE3 of those
//! 4096     ...    block envelopes, then each part's block map
//! ...      ...    the version (JSON object, see `object`)
//! end-64   64     footer: magic "BTUSEND1", backup number u32, 4 zero
//!                 bytes, version position u64, version length u64, file
//!                 length u64, first 16 bytes of BLAKE3 of those, 8 zero bytes
//! ```
//!
//! Positions in block maps are *virtual*: backup `n`'s bytes are at
//! `n << 44` plus their offset in its file, so an incremental backup's map
//! can point into the files of the backups before it. A single-file
//! archive's positions are all below `1 << 44`.
//!
//! A backup is written under `.partial` names and renamed when complete,
//! the first piece last: a file with its final name is a finished backup.
//! Whatever a stopped backup left (`.partial` files, pieces without their
//! first one) is deleted by the next backup, or right after it stops.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::archive::Version;
use crate::error::{Error, IoCtx, Result};
use crate::object::{self, Compression};

pub(crate) const MAGIC: &[u8; 8] = b"BTUSPLIT";
const END_MAGIC: &[u8; 8] = b"BTUSEND1";
/// Size of the header; data starts after it.
pub(crate) const HEAD: u64 = 4096;
const FOOT: u64 = 64;
/// Virtual positions: backup number in the bits above these.
const ID_SHIFT: u32 = 44;
/// The smallest piece size allowed, so a backup isn't thousands of files.
pub const MIN_PIECE: u64 = 64 << 20;
const PARTIAL: &str = ".partial";
const SHARE_ALL: u32 = 1 | 2 | 4;

/// Where backup `id`'s file starts in virtual positions.
pub(crate) fn base(id: u32) -> u64 {
    u64::from(id) << ID_SHIFT
}

/// The backup whose file a virtual position is in (0: a single file).
pub(crate) fn id_of(pos: u64) -> u32 {
    (pos >> ID_SHIFT) as u32
}

/// Largest file one backup may have.
pub(crate) const MAX_FILE: u64 = 1 << ID_SHIFT;

fn hash16(b: &[u8]) -> [u8; 16] {
    blake3::hash(b).as_bytes()[..16].try_into().expect("16 bytes")
}

fn encode_head(id: u32, stem: &str) -> Vec<u8> {
    let s = stem.as_bytes();
    let mut b = Vec::with_capacity(HEAD as usize);
    b.extend_from_slice(MAGIC);
    b.extend_from_slice(&id.to_le_bytes());
    b.extend_from_slice(&(s.len() as u16).to_le_bytes());
    b.extend_from_slice(s);
    let h = hash16(&b);
    b.extend_from_slice(&h);
    b.resize(HEAD as usize, 0);
    b
}

/// The backup number and stem in a first piece's header.
fn decode_head(b: &[u8]) -> Option<(u32, String)> {
    if b.len() < 14 || &b[..8] != MAGIC {
        return None;
    }
    let id = u32::from_le_bytes(b[8..12].try_into().ok()?);
    let n = u16::from_le_bytes(b[12..14].try_into().ok()?) as usize;
    let end = 14 + n;
    if b.len() < end + 16 || hash16(&b[..end]) != b[end..end + 16] {
        return None;
    }
    let stem = String::from_utf8(b[14..end].to_vec()).ok()?;
    Some((id, stem))
}

struct Foot {
    id: u32,
    json_pos: u64,
    json_len: u64,
    len: u64,
}

impl Foot {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(FOOT as usize);
        b.extend_from_slice(END_MAGIC);
        b.extend_from_slice(&self.id.to_le_bytes());
        b.extend_from_slice(&[0u8; 4]);
        for n in [self.json_pos, self.json_len, self.len] {
            b.extend_from_slice(&n.to_le_bytes());
        }
        let h = hash16(&b);
        b.extend_from_slice(&h);
        b.resize(FOOT as usize, 0);
        b
    }

    fn decode(b: &[u8]) -> Option<Foot> {
        if b.len() < 56 || &b[..8] != END_MAGIC || hash16(&b[..40]) != b[40..56] {
            return None;
        }
        let u = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        Some(Foot {
            id: u32::from_le_bytes(b[8..12].try_into().ok()?),
            json_pos: u(16),
            json_len: u(24),
            len: u(32),
        })
    }
}

/// Is `path` the first piece of a split backup? Its stem if so.
pub(crate) fn stem_of(path: &Path) -> Option<String> {
    let mut b = vec![0u8; 4096];
    let f = OpenOptions::new().read(true).share_mode(SHARE_ALL).open(path).ok()?;
    let n = f.seek_read(&mut b, 0).ok()?;
    decode_head(&b[..n]).map(|(_, s)| s)
}

/// What a file name in a job's folder is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Name {
    pub id: u32,
    /// 1 for the first piece.
    pub piece: u32,
    pub partial: bool,
    /// The first piece's final name.
    pub first: String,
}

/// Parse `<stem>-NNNNN-YYYYMMDD-HHMMSS-<full|incr>.btu[.NNN][.partial]`.
pub(crate) fn parse_name(name: &str, stem: &str) -> Option<Name> {
    let lower = name.to_ascii_lowercase();
    let prefix = format!("{}-", stem.to_ascii_lowercase());
    if !lower.starts_with(&prefix) || name.len() < prefix.len() {
        return None;
    }
    let (body, partial) = match name.strip_suffix(PARTIAL) {
        Some(b) => (b, true),
        None => (name, false),
    };
    let rest = &body[prefix.len()..];
    // NNNNN-YYYYMMDD-HHMMSS-full.btu[.NNN]
    let (first_rest, piece) = match rest.rsplit_once('.') {
        Some((a, d)) if d.len() >= 3 && d.bytes().all(|c| c.is_ascii_digit()) => {
            (a, d.parse::<u32>().ok().filter(|&n| n >= 2)?)
        }
        _ => (rest, 1),
    };
    let fields: Vec<&str> = first_rest.splitn(4, '-').collect();
    if fields.len() != 4 {
        return None;
    }
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|c| c.is_ascii_digit());
    if !digits(fields[0], 5) || !digits(fields[1], 8) || !digits(fields[2], 6) {
        return None;
    }
    let kind = fields[3].to_ascii_lowercase();
    if kind != "full.btu" && kind != "incr.btu" {
        return None;
    }
    Some(Name {
        id: fields[0].parse().ok()?,
        piece,
        partial,
        first: format!("{}{first_rest}", &body[..prefix.len()]),
    })
}

fn file_name(stem: &str, id: u32, time: u64, full: bool) -> String {
    let stamp = match crate::time::Local::of(time) {
        Some(l) => format!("{:04}{:02}{:02}-{:02}{:02}{:02}", l.year, l.month, l.day, l.hour, l.minute, l.second),
        None => "00000000-000000".into(),
    };
    format!("{stem}-{id:05}-{stamp}-{}.btu", if full { "full" } else { "incr" })
}

fn piece_name(first: &str, piece: u32) -> String {
    if piece <= 1 { first.to_string() } else { format!("{first}.{piece:03}") }
}

/// One stretch of virtual positions and the file holding it.
#[derive(Debug, Clone)]
pub(crate) struct Seg {
    pub path: PathBuf,
    /// Virtual position of its first byte.
    pub base: u64,
    pub len: u64,
}

/// A finished backup in the split layout.
#[derive(Debug, Clone)]
pub(crate) struct Backup {
    pub id: u32,
    /// Its pieces, in order.
    pub segs: Vec<Seg>,
    pub version: Version,
}

impl Backup {
    pub fn len(&self) -> u64 {
        self.segs.iter().map(|s| s.len).sum()
    }
}

/// The finished backups of `stem` in `dir`, by number, and what is wrong
/// with any that can't be read.
pub(crate) fn list(dir: &Path, stem: &str) -> (Vec<Backup>, Vec<String>) {
    let mut out = Vec::new();
    let mut problems = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return (out, problems) };
    let mut firsts: Vec<(u32, String)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(n) = parse_name(&name, stem)
            && n.piece == 1
            && !n.partial
        {
            firsts.push((n.id, name));
        }
    }
    firsts.sort();
    for (id, name) in firsts {
        match read_backup(dir, &name, stem) {
            Ok(b) if b.id == id => out.push(b),
            Ok(b) => problems.push(format!("{name}: says it is backup {}", b.id)),
            Err(e) => problems.push(e),
        }
    }
    (out, problems)
}

fn read_backup(dir: &Path, first: &str, stem: &str) -> std::result::Result<Backup, String> {
    let path = dir.join(first);
    let mut segs = Vec::new();
    let mut piece = 1;
    loop {
        let p = dir.join(piece_name(first, piece));
        let Ok(m) = fs::metadata(&p) else { break };
        segs.push(Seg { path: p, base: 0, len: m.len() });
        piece += 1;
    }
    let mut at = 0u64;
    let head = {
        let mut b = vec![0u8; HEAD as usize];
        let f = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let n = f.seek_read(&mut b, 0).map_err(|e| format!("{}: {e}", path.display()))?;
        b.truncate(n);
        b
    };
    let (id, own_stem) = decode_head(&head).ok_or_else(|| format!("{first}: not a BackThatUp backup file"))?;
    if !own_stem.eq_ignore_ascii_case(stem) {
        return Err(format!("{first}: belongs to {own_stem}"));
    }
    for s in &mut segs {
        s.base = base(id) + at;
        at += s.len;
    }
    let mut files = Files::new(segs.clone());
    let total = at;
    let missing = |what: &str| format!("{first}: {what} (a piece may be missing)");
    if total < HEAD + FOOT {
        return Err(missing("too short"));
    }
    let foot = files.read_at(base(id) + total - FOOT, FOOT).map_err(|e| e.to_string())?;
    let foot = Foot::decode(&foot).ok_or_else(|| missing("has no end"))?;
    if foot.id != id || foot.len != total || foot.json_pos + foot.json_len > total - FOOT {
        return Err(missing("does not end where it says"));
    }
    let obj = files.read_at(base(id) + foot.json_pos, foot.json_len).map_err(|e| e.to_string())?;
    let json = object::decode(&obj).map_err(|e| format!("{first}: {e}"))?;
    let mut version: Version = serde_json::from_slice(&json).map_err(|e| format!("{first}: {e}"))?;
    version.upgrade_parts();
    if version.id != id {
        return Err(format!("{first}: holds backup {}", version.id));
    }
    Ok(Backup { id, segs, version })
}

/// Bytes a stopped backup of `stem` left in `dir`: `.partial` files and
/// pieces whose first piece is gone. With `delete`, delete them.
pub(crate) fn leftovers(dir: &Path, stem: &str, delete: bool) -> Result<u64> {
    let Ok(rd) = fs::read_dir(dir) else { return Ok(0) };
    let mut bytes = 0u64;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(n) = parse_name(&name, stem) else { continue };
        let stray = n.partial || (n.piece > 1 && !dir.join(&n.first).exists());
        if !stray {
            continue;
        }
        let p = e.path();
        bytes += e.metadata().map_or(0, |m| m.len());
        if delete {
            fs::remove_file(&p).ctx(&p)?;
        }
    }
    Ok(bytes)
}

/// Delete a finished backup: its first piece first, so what is left of it
/// is never taken for a backup.
pub(crate) fn delete(b: &Backup) -> Result<()> {
    for s in &b.segs {
        match fs::remove_file(&s.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&s.path, e)),
        }
    }
    Ok(())
}

/// Held while a backup is written to `stem` in `dir`: a lock file that
/// goes away by itself when the handle closes, even if the process is
/// killed.
pub(crate) fn lock(dir: &Path, stem: &str) -> Result<File> {
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    fs::create_dir_all(dir).ctx(dir)?;
    let p = dir.join(format!("{stem}.btu.lock"));
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .attributes(FILE_ATTRIBUTE_HIDDEN)
        .open(&p)
    {
        Ok(f) => Ok(f),
        Err(e) if matches!(e.raw_os_error(), Some(32 | 33 | 5)) => {
            Err(Error::Invalid(format!("{} is in use by another backup", dir.join(format!("{stem}.btu")).display())))
        }
        Err(e) => Err(Error::io(&p, e)),
    }
}

/// Reads virtual positions from a list of files, opening each when first
/// needed.
pub(crate) struct Files {
    pub segs: Vec<Seg>,
    open: Vec<Option<File>>,
}

impl Files {
    /// `segs` sorted by `base`.
    pub fn new(segs: Vec<Seg>) -> Files {
        let n = segs.len();
        Files { segs, open: (0..n).map(|_| None).collect() }
    }

    /// With the first file already open.
    pub fn with_open(segs: Vec<Seg>, first: File) -> Files {
        let mut f = Files::new(segs);
        if let Some(o) = f.open.first_mut() {
            *o = Some(first);
        }
        f
    }

    /// The file holding `pos`.
    pub fn find(&self, pos: u64) -> Option<usize> {
        let i = self.segs.partition_point(|s| s.base + s.len <= pos);
        self.segs.get(i).filter(|s| s.base <= pos).map(|_| i)
    }

    fn handle(&mut self, i: usize) -> Result<&File> {
        if self.open[i].is_none() {
            let p = &self.segs[i].path;
            let f = OpenOptions::new().read(true).share_mode(SHARE_ALL).open(p).ctx(p)?;
            self.open[i] = Some(f);
        }
        Ok(self.open[i].as_ref().expect("just opened"))
    }

    /// `len` bytes from virtual position `pos`, across files if need be.
    pub fn read_at(&mut self, pos: u64, len: u64) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len as usize];
        let mut done = 0usize;
        while done < out.len() {
            let at = pos + done as u64;
            let i = self.find(at).ok_or_else(|| missing_at(at))?;
            let (seg_base, seg_len) = (self.segs[i].base, self.segs[i].len);
            let path = self.segs[i].path.clone();
            let local = at - seg_base;
            let take = ((seg_len - local) as usize).min(out.len() - done);
            let f = self.handle(i)?;
            let mut got = 0usize;
            while got < take {
                let n = f.seek_read(&mut out[done + got..done + take], local + got as u64).ctx(&path)?;
                if n == 0 {
                    return Err(Error::Corrupt(format!("{}: the file ends early", path.display())));
                }
                got += n;
            }
            done += take;
        }
        Ok(out)
    }
}

/// [`Files`] for several threads at once: each read takes a set of open
/// files nobody is using (or opens another), so reads don't wait on each
/// other.
pub(crate) struct SharedFiles {
    segs: Vec<Seg>,
    pool: std::sync::Mutex<Vec<Files>>,
}

impl SharedFiles {
    pub fn new(segs: Vec<Seg>) -> SharedFiles {
        SharedFiles { segs, pool: std::sync::Mutex::new(Vec::new()) }
    }
}

impl crate::pipeline::Load for SharedFiles {
    fn load(&self, pos: u64, len: u32) -> Result<Vec<u8>> {
        let taken = self.pool.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let mut f = taken.unwrap_or_else(|| Files::new(self.segs.clone()));
        let r = f.read_at(pos, u64::from(len));
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).push(f);
        r
    }
}

/// The error for a position no file holds.
pub(crate) fn missing_at(pos: u64) -> Error {
    match id_of(pos) {
        0 => Error::Corrupt(format!("data at {pos:#x} is outside the backup file")),
        id => Error::Corrupt(format!("the file of backup {id}, which this backup needs, is missing")),
    }
}

/// Writes one backup's file, in pieces of at most `max` bytes (0: one
/// piece), under `.partial` names until [`Pieces::commit`]. Dropped
/// before that, it deletes what it wrote.
pub(crate) struct Pieces {
    dir: PathBuf,
    first: String,
    max: u64,
    /// Partial paths written so far; the last is open.
    paths: Vec<PathBuf>,
    cur: Option<File>,
    cur_len: u64,
    total: u64,
    done: bool,
}

impl Pieces {
    /// Start backup `id`'s file and write its header.
    pub fn create(dir: &Path, stem: &str, id: u32, time: u64, full: bool, max: u64) -> Result<Pieces> {
        fs::create_dir_all(dir).ctx(dir)?;
        let mut p = Pieces {
            dir: dir.to_path_buf(),
            first: file_name(stem, id, time, full),
            max,
            paths: Vec::new(),
            cur: None,
            cur_len: 0,
            total: 0,
            done: false,
        };
        p.write_all(&encode_head(id, stem)).ctx(dir)?;
        Ok(p)
    }

    /// Bytes written so far: the next write's offset in the file.
    pub fn len(&self) -> u64 {
        self.total
    }

    fn open_next(&mut self) -> std::io::Result<()> {
        if let Some(f) = self.cur.take() {
            f.sync_all()?;
        }
        let n = self.paths.len() as u32 + 1;
        let p = self.dir.join(format!("{}{PARTIAL}", piece_name(&self.first, n)));
        let f = OpenOptions::new().write(true).create_new(true).share_mode(1).open(&p)?;
        self.paths.push(p);
        self.cur = Some(f);
        self.cur_len = 0;
        Ok(())
    }

    /// Write the footer naming `json` (already written at `json_pos`),
    /// flush every piece and give them their final names.
    pub fn commit(mut self, id: u32, json_pos: u64, json_len: u64) -> Result<(String, Vec<Seg>)> {
        let len = self.total + FOOT;
        if len > MAX_FILE {
            return Err(Error::Invalid("the backup is too large for one file".into()));
        }
        let foot = Foot { id, json_pos, json_len, len }.encode();
        self.write_all(&foot).ctx(&self.dir)?;
        if let Some(f) = self.cur.take() {
            f.sync_all().ctx(&self.dir)?;
        }
        // The first piece last: until it has its name, there is no backup.
        let finals: Vec<PathBuf> = (1..=self.paths.len() as u32).map(|n| self.dir.join(piece_name(&self.first, n))).collect();
        for i in (0..self.paths.len()).rev() {
            fs::rename(&self.paths[i], &finals[i]).ctx(&finals[i])?;
        }
        self.done = true;
        let mut segs = Vec::new();
        let mut at = base(id);
        for p in &finals {
            let l = fs::metadata(p).ctx(p)?.len();
            segs.push(Seg { path: p.clone(), base: at, len: l });
            at += l;
        }
        Ok((self.first.clone(), segs))
    }
}

impl Write for Pieces {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cur.is_none() || (self.max > 0 && self.cur_len >= self.max) {
            self.open_next()?;
        }
        let room = if self.max > 0 { (self.max - self.cur_len) as usize } else { usize::MAX };
        let n = buf.len().min(room);
        let f = self.cur.as_mut().expect("open");
        let n = f.write(&buf[..n])?;
        self.cur_len += n as u64;
        self.total += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.cur.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

impl Drop for Pieces {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.cur = None;
        for p in &self.paths {
            let _ = fs::remove_file(p);
            // A failed commit may have renamed some already.
            if let Some(s) = p.to_str().and_then(|s| s.strip_suffix(PARTIAL)) {
                let _ = fs::remove_file(s);
            }
        }
    }
}

/// Encode the version for the end of its file.
pub(crate) fn version_object(v: &Version) -> Vec<u8> {
    let json = serde_json::to_vec(v).expect("version serializes");
    object::encode(&json, Compression::Fast)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_parse_and_reject_strangers() {
        let n = parse_name("C-drive-00012-20261205-125301-full.btu", "C-drive").unwrap();
        assert_eq!((n.id, n.piece, n.partial), (12, 1, false));
        assert_eq!(n.first, "C-drive-00012-20261205-125301-full.btu");
        let n = parse_name("c-DRIVE-00012-20261205-125301-incr.btu.003.partial", "C-drive").unwrap();
        assert_eq!((n.id, n.piece, n.partial), (12, 3, true));
        assert_eq!(n.first, "c-DRIVE-00012-20261205-125301-incr.btu");
        for bad in [
            "C-drive.btu",
            "C-drive-00012-20261205-125301-full.txt",
            "C-drive-0012-20261205-125301-full.btu",
            "C-drive-00012-20261205-125301-full.btu.001",
            "C-drive-00012-20261205-125301-full.btu.02",
            "C-drive-x-00012-20261205-125301-full.btu",
            "Other-00012-20261205-125301-full.btu",
            "C-drive-00012-20261205-125301-full.btu.lock",
        ] {
            assert_eq!(parse_name(bad, "C-drive"), None, "{bad}");
        }
        assert_eq!(file_name("X", 7, 0, true).len(), "X-00007-".len() + 15 + "-full.btu".len());
    }

    #[test]
    fn head_and_foot_round_trip() {
        assert_eq!(decode_head(&encode_head(9, "My job")), Some((9, "My job".into())));
        let mut h = encode_head(9, "My job");
        h[20] ^= 1;
        assert_eq!(decode_head(&h), None);
        let f = Foot { id: 3, json_pos: 10, json_len: 20, len: 30 }.encode();
        let g = Foot::decode(&f).unwrap();
        assert_eq!((g.id, g.json_pos, g.json_len, g.len), (3, 10, 20, 30));
    }
}
