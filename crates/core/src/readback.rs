//! Verify a restore: after writing, read the target back and check it holds
//! exactly what was written, which is what the backup holds (every block
//! was checked against its hash on the way in).
//!
//! While writing, a [`WriteLog`] keeps a short hash of every piece written
//! (zero-filled stretches just as ranges); [`WriteLog::check`] then reads
//! each piece back and compares. Files are checked whole by
//! [`check_files`]. Reads skip the Windows file cache, so they come off the
//! disk.

use std::path::{Path, PathBuf};

use crate::archive::Uncached;
use crate::error::{Error, Result};

/// Most problems listed in a report; the rest are only counted.
const SHOWN: usize = 20;
/// Largest stretch of zeroes read back at once.
const ZERO_STEP: u64 = 8 << 20;

enum Expect {
    /// First 16 bytes of the BLAKE3 hash of the data.
    Hash([u8; 16]),
    Zero,
}

struct Piece {
    pos: u64,
    len: u64,
    expect: Expect,
}

/// What was written where, to be read back.
#[derive(Default)]
pub struct WriteLog {
    pieces: Vec<Piece>,
    bytes: u64,
}

fn short_hash(data: &[u8]) -> [u8; 16] {
    blake3::hash(data).as_bytes()[..16].try_into().expect("16 bytes")
}

impl WriteLog {
    pub fn new() -> WriteLog {
        WriteLog::default()
    }

    /// `data` was written at `pos`.
    pub fn data(&mut self, pos: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.pieces.push(Piece { pos, len: data.len() as u64, expect: Expect::Hash(short_hash(data)) });
        self.bytes += data.len() as u64;
    }

    /// `len` zero bytes were written at `pos`.
    pub fn zero(&mut self, pos: u64, len: u64) {
        if len == 0 {
            return;
        }
        self.bytes += len;
        if let Some(p) = self.pieces.last_mut()
            && matches!(p.expect, Expect::Zero)
            && p.pos + p.len == pos
        {
            p.len += len;
            return;
        }
        self.pieces.push(Piece { pos, len, expect: Expect::Zero });
    }

    /// Bytes written, all of which [`check`](Self::check) reads back.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Read every piece back with `read(pos, len)` (never more than
    /// `max_read` bytes at once for zeroes; data pieces are read as they
    /// were written) and compare. `name` starts each problem; `progress`
    /// gets bytes checked and the total.
    pub fn check(
        &self,
        name: &str,
        max_read: u64,
        read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>>,
        progress: &mut dyn FnMut(u64, u64),
    ) -> ReadBack {
        let step = max_read.clamp(4096, ZERO_STEP);
        let mut r = ReadBack::default();
        for p in &self.pieces {
            match p.expect {
                Expect::Hash(h) => {
                    let ok = match read(p.pos, p.len as usize) {
                        Ok(got) => got.len() as u64 == p.len && short_hash(&got) == h,
                        Err(e) => {
                            r.note(format!("{name} at {:#x}: could not read it back ({e})", p.pos));
                            r.bytes += p.len;
                            progress(r.bytes, self.bytes);
                            continue;
                        }
                    };
                    if !ok {
                        r.note(format!("{name} at {:#x}: reads back different from the backup", p.pos));
                    }
                    r.bytes += p.len;
                }
                Expect::Zero => {
                    let mut at = p.pos;
                    let end = p.pos + p.len;
                    while at < end {
                        let n = (end - at).min(step);
                        match read(at, n as usize) {
                            Ok(got) if got.len() as u64 == n && got.iter().all(|&b| b == 0) => {}
                            Ok(_) => r.note(format!("{name} at {at:#x}: should read back as zeroes")),
                            Err(e) => r.note(format!("{name} at {at:#x}: could not read it back ({e})")),
                        }
                        at += n;
                        r.bytes += n;
                        progress(r.bytes, self.bytes);
                    }
                    continue;
                }
            }
            progress(r.bytes, self.bytes);
        }
        r
    }
}

/// What reading a restore back found.
#[derive(Debug, Default, Clone)]
pub struct ReadBack {
    /// Bytes read back.
    pub bytes: u64,
    /// Pieces (or files) that differ or could not be read.
    pub different: u64,
    /// The first of those, described.
    pub problems: Vec<String>,
}

impl ReadBack {
    pub fn ok(&self) -> bool {
        self.different == 0
    }

    fn note(&mut self, what: String) {
        self.different += 1;
        if self.problems.len() < SHOWN {
            self.problems.push(what);
        }
    }

    /// `Ok(bytes checked)`, or an error listing what differs.
    pub fn into_result(self) -> Result<u64> {
        if self.ok() {
            return Ok(self.bytes);
        }
        let more = self.different.saturating_sub(self.problems.len() as u64);
        let mut msg = format!(
            "written, but reading it back found {} {} that differ from the backup:\n{}",
            self.different,
            if self.different == 1 { "place" } else { "places" },
            self.problems.join("\n")
        );
        if more > 0 {
            msg.push_str(&format!("\nand {more} more"));
        }
        Err(Error::Corrupt(msg))
    }
}

/// `len` bytes of the file behind `u` from `pos` (any alignment).
pub(crate) fn read_uncached(u: &mut Uncached, pos: u64, len: usize) -> Result<Vec<u8>> {
    let a = pos & !(crate::archive::SECTOR - 1);
    let skip = (pos - a) as usize;
    let got = u.read(a, skip as u64 + len as u64)?;
    Ok(got.get(skip..).map(|g| g[..len.min(g.len())].to_vec()).unwrap_or_default())
}

/// A file just restored, to be read back.
pub struct FileCheck {
    pub path: PathBuf,
    /// How it is named in problems.
    pub shown: String,
    pub size: u64,
    pub hash: [u8; 32],
}

/// Hashes data as it is written to a file, for a [`FileCheck`].
#[derive(Default)]
pub struct FileHasher {
    h: blake3::Hasher,
    size: u64,
}

impl FileHasher {
    pub fn update(&mut self, data: &[u8]) {
        self.h.update(data);
        self.size += data.len() as u64;
    }

    pub fn finish(self, path: &Path, shown: &str) -> FileCheck {
        FileCheck {
            path: path.to_path_buf(),
            shown: shown.to_string(),
            size: self.size,
            hash: *self.h.finalize().as_bytes(),
        }
    }
}

/// Read every file in `files` back off the disk and compare it with what
/// was written. `progress` gets the files done, the total and the file.
pub fn check_files(files: &[FileCheck], progress: &mut dyn FnMut(usize, usize, &str)) -> ReadBack {
    let mut r = ReadBack::default();
    for (i, f) in files.iter().enumerate() {
        progress(i, files.len(), &f.shown);
        match read_file_hash(&f.path) {
            Ok((size, hash)) if size == f.size && hash == f.hash => {}
            Ok(_) => r.note(format!("{}: reads back different from the backup", f.shown)),
            Err(e) => r.note(format!("{}: could not read it back ({e})", f.shown)),
        }
        r.bytes += f.size;
    }
    progress(files.len(), files.len(), "");
    r
}

fn read_file_hash(path: &Path) -> Result<(u64, [u8; 32])> {
    let mut u = Uncached::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut pos = 0u64;
    loop {
        let got = u.read(pos, ZERO_STEP)?;
        if got.is_empty() {
            break;
        }
        h.update(got);
        pos += got.len() as u64;
        if (got.len() as u64) < ZERO_STEP {
            break;
        }
    }
    Ok((pos, *h.finalize().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_differs() {
        let mut disk = vec![0u8; 64 * 1024];
        let mut log = WriteLog::new();
        disk[..4096].fill(7);
        log.data(0, &disk[..4096]);
        log.zero(4096, 8192);
        log.zero(12288, 4096);
        disk[16384..20480].fill(9);
        log.data(16384, &disk[16384..20480]);
        assert_eq!(log.bytes(), 20480);

        let check = |disk: &Vec<u8>| {
            log.check("t", 4096, &mut |p, n| Ok(disk[p as usize..p as usize + n].to_vec()), &mut |_, _| {})
        };
        let r = check(&disk);
        assert!(r.ok(), "{:?}", r.problems);
        assert_eq!(r.bytes, 20480);

        let mut bad = disk.clone();
        bad[100] = 0;
        bad[5000] = 1;
        bad[20000] ^= 1;
        let r = check(&bad);
        assert_eq!(r.different, 3, "{:?}", r.problems);
        assert!(r.into_result().is_err());
    }

    #[test]
    fn files_read_back() {
        let dir = std::env::temp_dir().join(format!("btu-readback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.bin");
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 31) as u8).collect();
        std::fs::write(&p, &data).unwrap();
        let mut h = FileHasher::default();
        h.update(&data);
        let good = h.finish(&p, "f.bin");
        assert!(check_files(std::slice::from_ref(&good), &mut |_, _, _| {}).ok());
        std::fs::write(&p, &data[..9_999]).unwrap();
        assert_eq!(check_files(&[good], &mut |_, _, _| {}).different, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
