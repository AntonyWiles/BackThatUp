//! Files a shadow copy does not freeze, found on an NTFS volume so a
//! partition backup can leave them out whatever its rules say.
//!
//! Windows keeps no frozen copy of the hibernation file, the paging files
//! or its own shadow copy storage. Read through a shadow copy, their
//! clusters come back as whatever the read buffer held before (the block
//! read last) or as live data that changes while the backup runs. Their
//! contents are useless anyway: Windows recreates the paging files, ignores
//! a hibernation file without a valid header, and drops shadow copies it
//! can't use.
//!
//! The paging files can't be opened, not even for their attributes, so the
//! volume's file table is read directly instead.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};

use crate::error::{Error, Result};
use crate::ntfsresize::{
    DATA, FILE_NAME, ROOT, Run, VSS_STORE, attrs, boot, le16, le64, mft_layout, runs_of, unfix,
};

/// Root files Windows never puts in a shadow copy.
const ROOT_FILES: &[&str] = &["pagefile.sys", "hiberfil.sys", "swapfile.sys"];
const REF_MASK: u64 = 0xFFFF_FFFF_FFFF;

/// What [`find`] found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Unpreserved {
    /// Volume byte ranges `[start, end)`, sorted, not merged.
    pub ranges: Vec<(u64, u64)>,
    /// Their files, from the volume root (`hiberfil.sys`,
    /// `System Volume Information/{...}{3808876b-...}`).
    pub paths: Vec<String>,
}

/// Is the file `name` in folder record `parent` one Windows doesn't
/// freeze? Its path if so.
fn unpreserved_path(parent: u64, name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if parent == ROOT && ROOT_FILES.contains(&lower.as_str()) {
        return Some(name.to_string());
    }
    lower.ends_with(VSS_STORE).then(|| format!("System Volume Information/{name}"))
}

/// The files in `vol` (a volume read from its first byte) that a shadow
/// copy doesn't freeze. `None` when it isn't NTFS.
pub(crate) fn find<R: Read + Seek>(vol: &mut R) -> Result<Option<Unpreserved>> {
    find_with(vol, &unpreserved_path)
}

fn plain(e: Error) -> Error {
    let text = e.to_string();
    let why = text.split_once("can't be shrunk: ").map_or(text.as_str(), |(_, w)| w);
    Error::Invalid(why.to_string())
}

fn find_files<R: Read + Seek>(vol: &mut R, wanted: &dyn Fn(u64, &str) -> Option<String>) -> Result<Option<Files>> {
    let mut head = [0u8; 512];
    vol.seek(SeekFrom::Start(0))
        .and_then(|_| vol.read_exact(&mut head))
        .map_err(|e| Error::Invalid(format!("reading the boot sector: {e}")))?;
    if &head[3..11] != b"NTFS    " {
        return Ok(None);
    }
    let bt = boot(vol).map_err(plain)?;
    let (mft_runs, _, mft_size) = mft_layout(vol, &bt).map_err(plain)?;
    let (cs, rs) = (bt.cs, bt.rs as usize);
    let nrec = mft_size / bt.rs;

    // Wanted base records and their paths; the data runs of the wanted
    // ones and of every extension record (few), by base record.
    let mut found: BTreeMap<u64, String> = BTreeMap::new();
    let mut runs: HashMap<u64, Vec<Run>> = HashMap::new();
    let mut ext_runs: HashMap<u64, Vec<Run>> = HashMap::new();
    let mut rec_no = 0u64;
    let mut pending: Vec<u8> = Vec::new();
    'runs: for run in &mft_runs {
        let Some(lcn) = run.lcn else { break };
        let (mut pos, mut left) = (lcn * cs, run.len * cs);
        while left > 0 {
            let k = left.min(8 << 20);
            let mut chunk = vec![0u8; k as usize];
            vol.seek(SeekFrom::Start(pos))
                .and_then(|_| vol.read_exact(&mut chunk))
                .map_err(|e| Error::Invalid(format!("reading the file table at {pos:#x}: {e}")))?;
            pending.extend(chunk);
            pos += k;
            left -= k;
            let mut at = 0usize;
            while pending.len() - at >= rs {
                if rec_no >= nrec {
                    break 'runs;
                }
                let no = rec_no;
                rec_no += 1;
                let b = &mut pending[at..at + rs];
                at += rs;
                // In use, and readable (a damaged record is passed over).
                if &b[..4] != b"FILE" || le16(b, 0x16) & 1 == 0 || !unfix(b) {
                    continue;
                }
                let Some(list) = attrs(b) else { continue };
                let base = le64(b, 0x20) & REF_MASK;
                let data = || {
                    list.iter()
                        .filter(|a| a.ty == DATA && a.nonres && a.name.is_empty())
                        .filter_map(|a| runs_of(b, a).ok())
                        .flatten()
                        .collect::<Vec<Run>>()
                };
                if base != 0 {
                    let d = data();
                    if !d.is_empty() {
                        ext_runs.entry(base).or_default().extend(d);
                    }
                    continue;
                }
                let path = list.iter().filter(|a| a.ty == FILE_NAME && !a.nonres).find_map(|a| {
                    let v = b.get(a.off + usize::from(le16(b, a.off + 20))..a.off + a.len)?;
                    let nl = usize::from(*v.get(64)?);
                    // Not a DOS 8.3 alias.
                    if v[65] == 2 || 66 + 2 * nl > v.len() {
                        return None;
                    }
                    let units: Vec<u16> = (0..nl).map(|i| le16(v, 66 + 2 * i)).collect();
                    wanted(le64(v, 0) & REF_MASK, &String::from_utf16_lossy(&units))
                });
                if let Some(p) = path {
                    runs.insert(no, data());
                    found.insert(no, p);
                }
            }
            pending.drain(..at);
        }
    }

    let files = found
        .into_iter()
        .map(|(rec, path)| {
            let all = runs.remove(&rec).into_iter().chain(ext_runs.remove(&rec)).flatten();
            (path, all.filter_map(|r| r.lcn.map(|l| (l * cs, (l + r.len) * cs))).collect())
        })
        .collect();
    Ok(Some(files))
}

/// Files found by [`find_files`]: each path with its byte ranges.
type Files = Vec<(String, Vec<(u64, u64)>)>;

fn find_with<R: Read + Seek>(vol: &mut R, wanted: &dyn Fn(u64, &str) -> Option<String>) -> Result<Option<Unpreserved>> {
    Ok(find_files(vol, wanted)?.map(|files| {
        let mut out = Unpreserved::default();
        for (path, ranges) in files {
            if !ranges.is_empty() {
                out.ranges.extend(ranges);
                out.paths.push(path);
            }
        }
        out.ranges.sort_unstable();
        out
    }))
}

/// Reads a volume device, which takes only sector-aligned reads, at any
/// offset and length.
pub(crate) struct Aligned<R> {
    inner: R,
    pos: u64,
    start: u64,
    win: Vec<u8>,
}

const ALIGN: u64 = 4096;
const WINDOW: usize = 1 << 20;

impl<R: Read + Seek> Aligned<R> {
    pub fn new(inner: R) -> Self {
        Aligned { inner, pos: 0, start: 0, win: Vec::new() }
    }
}

impl<R: Read + Seek> Read for Aligned<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !(self.start..self.start + self.win.len() as u64).contains(&self.pos) {
            self.start = self.pos & !(ALIGN - 1);
            self.inner.seek(SeekFrom::Start(self.start))?;
            self.win.resize(WINDOW, 0);
            let mut got = 0;
            while got < WINDOW {
                match self.inner.read(&mut self.win[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    // Past the end of the device: keep what was read.
                    Err(_) if got > 0 => break,
                    Err(e) => return Err(e),
                }
            }
            self.win.truncate(got);
            if !(self.start..self.start + got as u64).contains(&self.pos) {
                return Ok(0);
            }
        }
        let from = (self.pos - self.start) as usize;
        let n = buf.len().min(self.win.len() - from);
        buf[..n].copy_from_slice(&self.win[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for Aligned<R> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.pos = match to {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(d) => self.pos.checked_add_signed(d).ok_or(std::io::ErrorKind::InvalidInput)?,
            SeekFrom::End(_) => return Err(std::io::ErrorKind::Unsupported.into()),
        };
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn image() -> Vec<u8> {
        std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ntfs-testfs1.img")).unwrap()
    }

    /// Reads only whole, aligned 512-byte sectors, like a volume device.
    struct Sectors(Cursor<Vec<u8>>);
    impl Read for Sectors {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.0.position().is_multiple_of(512) || !buf.len().is_multiple_of(512) {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            self.0.read(buf)
        }
    }
    impl Seek for Sectors {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(to)
        }
    }

    #[test]
    fn names_what_windows_does_not_freeze() {
        let store = format!("{{11111111-2222-3333-4444-555555555555}}{VSS_STORE}");
        assert_eq!(unpreserved_path(ROOT, "hiberfil.sys").as_deref(), Some("hiberfil.sys"));
        assert_eq!(unpreserved_path(ROOT, "PAGEFILE.SYS").as_deref(), Some("PAGEFILE.SYS"));
        assert_eq!(unpreserved_path(ROOT, "swapfile.sys").as_deref(), Some("swapfile.sys"));
        assert_eq!(unpreserved_path(40, "hiberfil.sys"), None, "only at the root");
        assert_eq!(unpreserved_path(ROOT, "hiberfil.sys.txt"), None);
        assert_eq!(unpreserved_path(77, &store), Some(format!("System Volume Information/{store}")));
        assert!(unpreserved_path(77, &store.to_uppercase()).is_some());
        assert_eq!(unpreserved_path(77, "tracking.log"), None);
    }

    #[test]
    fn finds_a_files_clusters_in_the_file_table() {
        let img = image();
        // Nothing to find on this volume.
        let none = find(&mut Aligned::new(Sectors(Cursor::new(img.clone())))).unwrap().unwrap();
        assert_eq!(none, Unpreserved::default());
        // Look for a file that is there: its clusters hold its data.
        let want = |parent: u64, name: &str| (parent == ROOT && name == "sparse-file").then(|| name.to_string());
        let got = find_with(&mut Aligned::new(Sectors(Cursor::new(img.clone()))), &want).unwrap().unwrap();
        assert_eq!(got.paths, ["sparse-file"]);
        assert!(!got.ranges.is_empty());
        let first = &img[got.ranges[0].0 as usize..];
        assert_eq!(&first[..5], b"12345");
        let (s, e) = *got.ranges.last().unwrap();
        assert!(e as usize <= img.len());
        assert!(img[s as usize..e as usize].windows(5).any(|w| w == b"11111"));
        // A resident file has no clusters and is not listed.
        let want = |parent: u64, name: &str| (parent == ROOT && name == "file-with-12345").then(|| name.to_string());
        let got = find_with(&mut Aligned::new(Sectors(Cursor::new(img))), &want).unwrap().unwrap();
        assert_eq!(got, Unpreserved::default());
    }

    #[test]
    fn not_ntfs_is_none() {
        let v = vec![0u8; 64 << 10];
        assert_eq!(find(&mut Aligned::new(Cursor::new(v))).unwrap(), None);
    }

    #[test]
    fn aligned_reads_any_offset() {
        let data: Vec<u8> = (0..3 * WINDOW + 777).map(|i| (i * 7 % 251) as u8).collect();
        let mut r = Aligned::new(Sectors(Cursor::new(data.clone())));
        for (at, len) in [(0usize, 10usize), (513, 4000), (WINDOW - 3, 9), (2 * WINDOW + 5, WINDOW), (3 * WINDOW + 700, 77)] {
            r.seek(SeekFrom::Start(at as u64)).unwrap();
            let mut b = vec![0u8; len];
            r.read_exact(&mut b).unwrap();
            assert_eq!(b, data[at..at + len], "{at}+{len}");
        }
        r.seek(SeekFrom::Start(data.len() as u64)).unwrap();
        assert_eq!(r.read(&mut [0u8; 8]).unwrap(), 0);
    }
}
