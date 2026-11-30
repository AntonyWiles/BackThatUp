//! The files inside a partition backup: list folders and copy files and
//! folders out, read straight from the backup's NTFS.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ntfs::indexes::NtfsFileNameIndex;
use ntfs::structured_values::{NtfsFileAttributeFlags, NtfsFileNamespace};
use ntfs::{Ntfs, NtfsAttributeFlags, NtfsFile, NtfsReadSeek};

use crate::archive::Archive;
use crate::error::{Error, IoCtx, Result};
use crate::readback::{FileCheck, FileHasher};

/// NTFS metadata files ($MFT, $Bitmap, $Extend...) have the first records.
const FIRST_USER_RECORD: u64 = 16;
const ROOT_RECORD: u64 = 5;

/// A file or folder in a backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    /// Bytes in the file (0 for folders).
    pub size: u64,
    /// Last modified, Unix seconds.
    pub modified: i64,
    pub hidden: bool,
    pub system: bool,
}

/// What copying out did.
#[derive(Debug, Default, Clone)]
pub struct CopyStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// Files that could not be copied, with why.
    pub errors: Vec<String>,
    /// Verify: files read back and found the same as the backup.
    pub verified: u64,
}

struct Child {
    record: u64,
    entry: Entry,
}

/// A version of a backup, opened to browse its files.
pub struct Browser {
    fs: Box<dyn ReadSeek>,
    ntfs: Ntfs,
}

/// What a [`Browser`] reads the NTFS from.
pub trait ReadSeek: std::io::Read + std::io::Seek + Send {}
impl<T: std::io::Read + std::io::Seek + Send> ReadSeek for T {}

fn ntfs_err(what: &str, e: ntfs::NtfsError) -> Error {
    Error::Corrupt(format!("{what}: {e}"))
}

fn nt_time(nt: u64) -> i64 {
    // 100 ns ticks since 1601-01-01.
    (nt / 10_000_000) as i64 - 11_644_473_600
}

fn system_time(nt: u64) -> SystemTime {
    let unix_100ns = nt.saturating_sub(116_444_736_000_000_000);
    SystemTime::UNIX_EPOCH + Duration::from_nanos(unix_100ns.saturating_mul(100))
}

/// Split `a\b/c` into parts, dropping empty ones.
fn parts(path: &str) -> Vec<&str> {
    path.split(['\\', '/']).filter(|p| !p.is_empty()).collect()
}

impl Browser {
    /// Open version `id` of `archive` (its first volume). Only NTFS
    /// partitions can be browsed.
    pub fn open(archive: &Archive, id: u32) -> Result<Browser> {
        let part = archive.version(id)?.primary();
        Self::open_part(archive, id, part)
    }

    /// Open part `part` of version `id`.
    pub fn open_part(archive: &Archive, id: u32, part: usize) -> Result<Browser> {
        let mut fs = archive.part_reader(id, part)?;
        if fs.part.kind != crate::archive::PartKind::Volume {
            return Err(Error::Invalid(format!("{} has no files to browse", fs.part.name())));
        }
        let fs_name = fs.part.partition.filesystem.clone();
        let mut ntfs = Ntfs::new(&mut fs).map_err(|e| {
            if !fs_name.is_empty() && !fs_name.eq_ignore_ascii_case("NTFS") {
                Error::Invalid(format!("{fs_name} partitions can't be browsed yet; restore the whole partition instead"))
            } else {
                ntfs_err("not a readable NTFS partition", e)
            }
        })?;
        ntfs.read_upcase_table(&mut fs)
            .map_err(|e| ntfs_err("reading the partition's name table", e))?;
        Ok(Browser { fs: Box::new(fs), ntfs })
    }

    /// Browse the NTFS in `fs`: a partition read some other way (inside a
    /// virtual disk, say).
    pub fn open_reader(mut fs: Box<dyn ReadSeek>) -> Result<Browser> {
        let mut ntfs = Ntfs::new(&mut fs).map_err(|e| ntfs_err("not a readable NTFS partition", e))?;
        ntfs.read_upcase_table(&mut fs)
            .map_err(|e| ntfs_err("reading the partition's name table", e))?;
        Ok(Browser { fs, ntfs })
    }

    /// The file record of `path` ("" is the root).
    fn find(&mut self, path: &str) -> Result<u64> {
        let mut rec = ROOT_RECORD;
        for name in parts(path) {
            let dir = self
                .ntfs
                .file(&mut self.fs, rec)
                .map_err(|e| ntfs_err(path, e))?;
            let index = dir
                .directory_index(&mut self.fs)
                .map_err(|e| ntfs_err(&format!("{path}: not a folder"), e))?;
            let mut finder = index.finder();
            let entry = NtfsFileNameIndex::find(&mut finder, &self.ntfs, &mut self.fs, name)
                .ok_or_else(|| Error::Invalid(format!("{path} is not in this backup")))?
                .map_err(|e| ntfs_err(path, e))?;
            rec = entry.file_reference().file_record_number();
        }
        Ok(rec)
    }

    /// Is `path` a folder?
    pub fn is_dir(&mut self, path: &str) -> Result<bool> {
        let rec = self.find(path)?;
        let f = self.ntfs.file(&mut self.fs, rec).map_err(|e| ntfs_err(path, e))?;
        Ok(f.is_directory())
    }

    /// The folder `path`'s contents: folders first, then files, by name.
    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
        let rec = self.find(path)?;
        let kids = self.children(rec, path)?;
        let mut out = Vec::with_capacity(kids.len());
        for k in kids {
            out.push(match self.ntfs.file(&mut self.fs, k.record) {
                Ok(f) => describe(&mut self.fs, &f, k.entry.name.clone()),
                // A damaged file record: what the folder's index says.
                Err(_) => k.entry,
            });
        }
        out.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        Ok(out)
    }

    /// The entries of folder `rec`, as its index has them.
    fn children(&mut self, rec: u64, shown: &str) -> Result<Vec<Child>> {
        let dir = self.ntfs.file(&mut self.fs, rec).map_err(|e| ntfs_err(shown, e))?;
        let index = dir
            .directory_index(&mut self.fs)
            .map_err(|e| ntfs_err(&format!("{shown}: not a folder"), e))?;
        let mut it = index.entries();
        let mut out = Vec::new();
        while let Some(e) = it.next(&mut self.fs) {
            let e = e.map_err(|e| ntfs_err(shown, e))?;
            let Some(key) = e.key() else { continue };
            let key = key.map_err(|e| ntfs_err(shown, e))?;
            let record = e.file_reference().file_record_number();
            if key.namespace() == NtfsFileNamespace::Dos || record < FIRST_USER_RECORD {
                continue;
            }
            let attrs = key.file_attributes();
            out.push(Child {
                record,
                entry: Entry {
                    name: key.name().to_string_lossy(),
                    dir: key.is_directory(),
                    size: if key.is_directory() { 0 } else { key.data_size() },
                    modified: nt_time(key.modification_time().nt_timestamp()),
                    hidden: attrs.contains(NtfsFileAttributeFlags::HIDDEN),
                    system: attrs.contains(NtfsFileAttributeFlags::SYSTEM),
                },
            });
        }
        Ok(out)
    }

    /// Copy the file or folder at `path` (all of it for "") into the folder
    /// `target`. Files that can't be copied are listed, not fatal. With
    /// `verify`, every file is read back afterwards and compared with what
    /// was copied; files that differ are listed as errors.
    pub fn copy_out(
        &mut self,
        path: &str,
        target: &Path,
        verify: bool,
        progress: &mut dyn FnMut(&CopyStats, &str),
    ) -> Result<CopyStats> {
        let rec = self.find(path)?;
        let name = parts(path).last().map(|s| s.to_string());
        let mut st = CopyStats::default();
        fs::create_dir_all(target).ctx(target)?;
        let dest = match &name {
            Some(n) => target.join(n),
            None => target.to_path_buf(),
        };
        if dest != target && dest.exists() {
            return Err(Error::Invalid(format!("{} already exists", dest.display())));
        }
        let mut checks = verify.then(Vec::new);
        self.copy_rec(rec, path, &dest, &mut st, &mut checks, progress)?;
        if let Some(c) = checks {
            let r = crate::readback::check_files(&c, &mut |_, _, cur| progress(&st, cur));
            st.verified = c.len() as u64 - r.different;
            let more = r.different - r.problems.len() as u64;
            st.errors.extend(r.problems);
            if more > 0 {
                st.errors.push(format!("{more} more files read back different"));
            }
        }
        Ok(st)
    }

    fn copy_rec(
        &mut self,
        rec: u64,
        shown: &str,
        dest: &Path,
        st: &mut CopyStats,
        checks: &mut Option<Vec<FileCheck>>,
        progress: &mut dyn FnMut(&CopyStats, &str),
    ) -> Result<()> {
        let is_dir = match self.ntfs.file(&mut self.fs, rec) {
            Ok(f) => f.is_directory(),
            Err(e) => {
                st.errors.push(format!("{shown}: damaged in the backup ({e})"));
                progress(st, shown);
                return Ok(());
            }
        };
        if !is_dir {
            let mut h = checks.is_some().then(FileHasher::default);
            match self.copy_file(rec, dest, st, &mut h) {
                Ok(()) => {
                    st.files += 1;
                    if let (Some(c), Some(h)) = (checks.as_mut(), h) {
                        c.push(h.finish(dest, shown));
                    }
                }
                Err(e) => st.errors.push(format!("{shown}: {e}")),
            }
            progress(st, shown);
            return Ok(());
        }
        fs::create_dir_all(dest).ctx(dest)?;
        st.dirs += 1;
        let kids = match self.children(rec, shown) {
            Ok(k) => k,
            Err(e) => {
                st.errors.push(format!("{shown}: {e}"));
                return Ok(());
            }
        };
        for k in kids {
            let name = k.entry.name;
            let child = if shown.is_empty() { name.clone() } else { format!("{shown}\\{name}") };
            self.copy_rec(k.record, &child, &dest.join(&name), st, checks, progress)?;
        }
        Ok(())
    }

    fn copy_file(&mut self, rec: u64, dest: &Path, st: &mut CopyStats, hash: &mut Option<FileHasher>) -> Result<()> {
        let f = self.ntfs.file(&mut self.fs, rec).map_err(|e| ntfs_err("file", e))?;
        let modified = f.info().ok().map(|i| i.modification_time().nt_timestamp());
        let mut out = File::create(dest).ctx(dest)?;
        if let Some(item) = f.data(&mut self.fs, "") {
            let item = item.map_err(|e| ntfs_err("file data", e))?;
            let attr = item.to_attribute().map_err(|e| ntfs_err("file data", e))?;
            let flags = attr.flags();
            if flags.contains(NtfsAttributeFlags::COMPRESSED) {
                drop(out);
                let _ = fs::remove_file(dest);
                return Err(Error::Invalid("NTFS-compressed files can't be copied out yet".into()));
            }
            if flags.contains(NtfsAttributeFlags::ENCRYPTED) {
                drop(out);
                let _ = fs::remove_file(dest);
                return Err(Error::Invalid("encrypted (EFS) files can't be copied out".into()));
            }
            let mut value = attr.value(&mut self.fs).map_err(|e| ntfs_err("file data", e))?;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = value
                    .read(&mut self.fs, &mut buf)
                    .map_err(|e| ntfs_err("file data", e))?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).ctx(dest)?;
                if let Some(h) = hash.as_mut() {
                    h.update(&buf[..n]);
                }
                st.bytes += n as u64;
            }
        }
        if let Some(t) = modified {
            let _ = out.set_modified(system_time(t));
        }
        Ok(())
    }
}

/// Where a restored item goes when restoring "to a folder": `target`
/// itself, created if needed.
pub fn restore_target(target: &str) -> Result<PathBuf> {
    let t = PathBuf::from(target.trim());
    if t.as_os_str().is_empty() {
        return Err(Error::Invalid("choose a folder to restore to".into()));
    }
    Ok(t)
}

fn describe(fs: &mut Box<dyn ReadSeek>, f: &NtfsFile, name: String) -> Entry {
    let (modified, attrs) = match f.info() {
        Ok(i) => (nt_time(i.modification_time().nt_timestamp()), i.file_attributes()),
        Err(_) => (0, NtfsFileAttributeFlags::empty()),
    };
    let dir = f.is_directory();
    let size = if dir {
        0
    } else {
        match f.data(fs, "") {
            Some(Ok(item)) => item.to_attribute().map(|a| a.value_length()).unwrap_or(0),
            _ => 0,
        }
    };
    Entry {
        name,
        dir,
        size,
        modified,
        hidden: attrs.contains(NtfsFileAttributeFlags::HIDDEN),
        system: attrs.contains(NtfsFileAttributeFlags::SYSTEM),
    }
}
