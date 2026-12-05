//! Partition backup archive: one `.btu` file holds every backup of a
//! partition, full and incremental.
//!
//! A backup streams straight into the file as it runs. Each backup keeps a
//! complete block map of the partition, so any version restores on its own
//! and any version can be dropped; an incremental backup only adds the
//! blocks that changed since the version before it.
//!
//! ```text
//! offset   size   field
//! 0        4096   header slot A ┐ magic "BTUARCH1", sequence u64, catalog
//! 4096     4096   header slot B ┘ position u64, catalog length u64, end u64,
//!                                 first 16 bytes of BLAKE3 of the above
//! 8192     ...    data: block envelopes (see `object`), block maps, catalogs
//! ```
//!
//! A version holds one or more *parts*, each with its own block map: a
//! volume, a raw partition (no filesystem to read), or a gap (disk space
//! outside the partitions: partition tables, boot code, EBRs). With every
//! partition of a disk and its gaps, a version can put the whole disk
//! back (see [`crate::disk`]).
//!
//! The slot with the higher sequence number and a valid hash is current. It
//! names the catalog (the list of versions) and where the committed data
//! ends. A backup appends blocks, then its block map, then a new catalog,
//! flushes, and only then writes the other header slot. A backup cut off
//! part way leaves the previous header in charge; its leftovers past the
//! committed end are cut off by the next backup.
//!
//! An archive can also keep each backup in its own file next to the single
//! one, written once and never changed (see [`crate::split`]); both read as
//! one list of versions. Block positions below `1 << 44` are in the single
//! file, the rest in a split backup's file.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::error::{Error, IoCtx, Result};
use crate::ignore::Ignore;
use crate::object::{self, Compression};
use crate::partition::{
    BlockSource, ClusterBitmap, ImageOptions, ImageProgress, ImageStats, merge_ranges, scan_blocks,
};
use crate::repo::{now_ns, now_secs};
use crate::snapshot::PartitionInfo;

pub const EXTENSION: &str = "btu";

const MAGIC: &[u8; 8] = b"BTUARCH1";
const SLOT: u64 = 4096;
const DATA_START: u64 = 2 * SLOT;
const ENTRY: usize = 56;
const IO_BUF: usize = 8 << 20;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const FILE_SHARE_DELETE: u32 = 4;

/// One stored block of a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    /// Byte offset within the partition.
    pub offset: u64,
    /// Raw length.
    pub length: u32,
    /// Bytes it takes in the file.
    pub stored: u32,
    /// Position of its envelope in the file.
    pub pos: u64,
    /// BLAKE3 of the raw block.
    pub hash: [u8; 32],
}

impl Block {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.length.to_le_bytes());
        out.extend_from_slice(&self.stored.to_le_bytes());
        out.extend_from_slice(&self.pos.to_le_bytes());
        out.extend_from_slice(&self.hash);
    }

    fn decode(b: &[u8]) -> Block {
        let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().expect("4 bytes"));
        Block {
            offset: u64_at(0),
            length: u32_at(8),
            stored: u32_at(12),
            pos: u64_at(16),
            hash: b[24..56].try_into().expect("32 bytes"),
        }
    }
}

/// What a part of a version is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartKind {
    /// A partition with a filesystem: browse, mount and restore it alone.
    #[default]
    Volume,
    /// A partition read sector by sector (no filesystem to read, e.g. MSR).
    Raw,
    /// Disk space outside the partitions: MBR, GPT, EBRs, boot code.
    Gap,
}

/// One part of a version: a partition or a stretch of disk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub kind: PartKind,
    /// [`DiskInfo::id`] of the disk it is on; empty when not on one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub disk: String,
    /// `offset` is where it starts on the disk; for a gap only the disk
    /// fields, `offset` and `size` are set.
    pub partition: PartitionInfo,
    #[serde(default)]
    pub vss: bool,
    pub total_bytes: u64,
    #[serde(default)]
    pub used_clusters_only: bool,
    #[serde(default)]
    pub unallocated_bytes: u64,
    #[serde(default)]
    pub excluded_bytes: u64,
    #[serde(default)]
    pub zero_bytes: u64,
    #[serde(default)]
    pub excluded_files: u64,
    pub blocks: u64,
    pub data_bytes: u64,
    #[serde(default)]
    pub new_blocks: u64,
    /// Sorted ranges, not stored, that held data and read as zeroes (or
    /// were excluded). A restore that skips free space must zero these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zeros: Vec<(u64, u64)>,
    /// The rules this volume was backed up with.
    #[serde(default, skip_serializing_if = "Ignore::is_empty")]
    pub ignore: Ignore,
    /// Excluded files whose data was stored as zeroes (`/` between names):
    /// deleted from the volume after a restore. Empty in backups made
    /// before this was kept; nothing is deleted then.
    /// Shared: a big volume can list a hundred thousand of them, and
    /// versions and parts are cloned (one per reader, the GUI's copies).
    #[serde(default, skip_serializing_if = "<[String]>::is_empty")]
    pub zeroed_files: std::sync::Arc<Vec<String>>,
    #[serde(default)]
    map_pos: u64,
    #[serde(default)]
    map_len: u64,
}

impl Part {
    /// Short name: the drive or role, or where on the disk it is.
    pub fn name(&self) -> String {
        let p = &self.partition;
        match self.kind {
            PartKind::Gap => format!("Disk area at {:#x}", p.offset),
            _ if !p.mount.is_empty() && !p.mount.starts_with(r"\") => p.mount.clone(),
            _ if !p.label.is_empty() => p.label.clone(),
            _ => match p.partition_number {
                Some(n) => format!("Partition {n}"),
                None => "Volume".into(),
            },
        }
    }

    /// Matches the same part in another version.
    fn same_as(&self, o: &Part) -> bool {
        let id = |p: &Part| {
            if p.partition.volume_guid.is_empty() {
                p.partition.mount.to_ascii_lowercase()
            } else {
                p.partition.volume_guid.to_ascii_lowercase()
            }
        };
        self.kind == o.kind
            && self.disk.eq_ignore_ascii_case(&o.disk)
            && self.partition.offset == o.partition.offset
            && self.total_bytes == o.total_bytes
            && (self.kind == PartKind::Gap || id(self) == id(o))
    }
}

/// A disk a version holds the layout of.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInfo {
    /// GPT disk GUID, or `mbr-XXXXXXXX`.
    pub id: String,
    /// Disk number when backed up.
    pub number: u32,
    /// `GPT` or `MBR`.
    pub style: String,
    pub size: u64,
    pub sector_size: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bus: String,
    /// Every partition on it and its tables are in the version: it can be
    /// restored as a whole disk.
    pub complete: bool,
    /// End of the last partition: a disk to restore onto needs this much
    /// (and, for GPT, room for the table's backup copy after it).
    pub used_end: u64,
}

/// One backup in the archive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Version {
    /// Numbered from 1 in the order they were made.
    pub id: u32,
    /// Every block was written by this backup (no earlier version needed
    /// to read it back, though it may still share none).
    pub full: bool,
    /// Unix seconds when the backup started.
    pub time: u64,
    pub time_ns: u64,
    pub host: String,
    pub vss: bool,
    pub partition: PartitionInfo,
    pub block_size: u32,
    pub total_bytes: u64,
    pub used_clusters_only: bool,
    pub unallocated_bytes: u64,
    pub excluded_bytes: u64,
    pub zero_bytes: u64,
    pub excluded_files: u64,
    /// Blocks in this version's map.
    pub blocks: u64,
    /// Raw bytes in those blocks.
    pub data_bytes: u64,
    /// Blocks this backup wrote (the rest it shares with earlier versions).
    pub new_blocks: u64,
    /// File bytes this backup added.
    pub added_bytes: u64,
    #[serde(default, skip_serializing_if = "Ignore::is_empty")]
    pub ignore: Ignore,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    /// Everything it holds (one volume for backups made before parts).
    /// The fields above sum them up; `partition` is the first volume's.
    #[serde(default)]
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<DiskInfo>,
    /// Split layout: the backups whose files this one reads blocks from
    /// (they must be kept while it is).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<u32>,
    #[serde(default)]
    map_pos: u64,
    #[serde(default)]
    map_len: u64,
}

impl Version {
    /// A placeholder version, for tests elsewhere.
    #[doc(hidden)]
    pub fn test_value(full: bool) -> Version {
        Version {
            id: 1,
            full,
            time: 0,
            time_ns: 0,
            host: String::new(),
            vss: false,
            partition: PartitionInfo::default(),
            block_size: 0,
            total_bytes: 0,
            used_clusters_only: false,
            unallocated_bytes: 0,
            excluded_bytes: 0,
            zero_bytes: 0,
            excluded_files: 0,
            blocks: 0,
            data_bytes: 0,
            new_blocks: 0,
            added_bytes: 0,
            ignore: Ignore::new(),
            errors: Vec::new(),
            parts: vec![Part::default()],
            disks: Vec::new(),
            needs: Vec::new(),
            map_pos: 0,
            map_len: 0,
        }
    }

    /// The part opened when none is named: the Windows partition, else the
    /// first volume with a drive letter, else the first volume.
    pub fn primary(&self) -> usize {
        let vol = |p: &&Part| p.kind == PartKind::Volume;
        let lettered = |p: &Part| p.partition.mount.len() <= 3 && p.partition.mount.ends_with(":\\");
        let at = |f: &dyn Fn(&Part) -> bool| self.parts.iter().filter(vol).position(f);
        let n = at(&|p| p.partition.is_system).or_else(|| at(&lettered)).unwrap_or(0);
        self.volumes().get(n).copied().unwrap_or(0)
    }

    /// Indexes of the parts with a filesystem.
    pub fn volumes(&self) -> Vec<usize> {
        (0..self.parts.len()).filter(|&i| self.parts[i].kind == PartKind::Volume).collect()
    }

    /// The disks it can restore whole.
    pub fn whole_disks(&self) -> impl Iterator<Item = &DiskInfo> {
        self.disks.iter().filter(|d| d.complete)
    }

    /// Backups made before parts: the one volume, from the old fields.
    pub(crate) fn upgrade_parts(&mut self) {
        if !self.parts.is_empty() {
            return;
        }
        self.parts.push(Part {
            kind: PartKind::Volume,
            disk: String::new(),
            partition: self.partition.clone(),
            vss: self.vss,
            total_bytes: self.total_bytes,
            used_clusters_only: self.used_clusters_only,
            unallocated_bytes: self.unallocated_bytes,
            excluded_bytes: self.excluded_bytes,
            zero_bytes: self.zero_bytes,
            excluded_files: self.excluded_files,
            blocks: self.blocks,
            data_bytes: self.data_bytes,
            new_blocks: self.new_blocks,
            zeros: Vec::new(),
            ignore: self.ignore.clone(),
            zeroed_files: Default::default(),
            map_pos: self.map_pos,
            map_len: self.map_len,
        });
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Catalog {
    created: u64,
    next_id: u32,
    versions: Vec<Version>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Header {
    seq: u64,
    catalog_pos: u64,
    catalog_len: u64,
    end: u64,
}

impl Header {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(SLOT as usize);
        b.extend_from_slice(MAGIC);
        for n in [self.seq, self.catalog_pos, self.catalog_len, self.end] {
            b.extend_from_slice(&n.to_le_bytes());
        }
        let h = blake3::hash(&b);
        b.extend_from_slice(&h.as_bytes()[..16]);
        b.resize(SLOT as usize, 0);
        b
    }

    fn decode(b: &[u8]) -> Option<Header> {
        if &b[..8] != MAGIC || blake3::hash(&b[..40]).as_bytes()[..16] != b[40..56] {
            return None;
        }
        let u = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        Some(Header {
            seq: u(8),
            catalog_pos: u(16),
            catalog_len: u(24),
            end: u(32),
        })
    }
}

/// Where new backups go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Opened to read.
    Read,
    /// Into the single file.
    Single,
    /// One file per backup, in pieces of at most this many bytes (0: one).
    Split(u64),
}

/// An archive: a partition's backups. They are in one file (`<stem>.btu`,
/// the single layout), one file per backup next to it (the split layout,
/// see [`crate::split`]), or both, when a job changed layout; either way
/// they read as one list of versions.
///
/// Opened for backup ([`Archive::open_for_backup`],
/// [`Archive::open_for_split_backup`]) it keeps others from writing;
/// opened to read ([`Archive::open`]) it sees the versions as they were
/// when opened.
pub struct Archive {
    /// `<dir>\<stem>.btu`, whether or not that file is there.
    path: PathBuf,
    stem: String,
    /// The single file, if there is one.
    file: Option<File>,
    header: Header,
    /// The single file's versions.
    catalog: Catalog,
    mode: Mode,
    /// Opened from the older header slot because the newer one's catalog
    /// was unreadable: keep what lies past `header.end` (it may still be
    /// recovered by hand) and append after it instead of cutting it off.
    fell_back: bool,
    /// The split layout's backups, by number.
    split: Vec<crate::split::Backup>,
    /// Split files that could not be read.
    split_problems: Vec<String>,
    /// Every version, oldest first.
    versions: Vec<Version>,
    /// A single file that holds no backup (one that never finished), to
    /// delete before a split backup.
    stale_single: bool,
    /// Held while writing in the split layout.
    lock: Option<File>,
}

fn bad(path: &Path, why: impl std::fmt::Display) -> Error {
    Error::Corrupt(format!("{}: {why}", path.display()))
}

fn read_at(f: &File, path: &Path, pos: u64, len: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len as usize];
    let mut done = 0usize;
    while done < buf.len() {
        let n = f.seek_read(&mut buf[done..], pos + done as u64).ctx(path)?;
        if n == 0 {
            return Err(bad(path, "the file ends early"));
        }
        done += n;
    }
    Ok(buf)
}

fn write_at(f: &File, path: &Path, pos: u64, data: &[u8]) -> Result<()> {
    let mut done = 0usize;
    while done < data.len() {
        done += f.seek_write(&data[done..], pos + done as u64).ctx(path)?;
    }
    Ok(())
}

/// The archive a path names: `(<dir>\<stem>.btu, stem)`. A split backup's
/// file names the archive it is part of.
fn resolve(path: &Path) -> (PathBuf, String) {
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    if let Some(stem) = crate::split::stem_of(path) {
        return (dir.join(format!("{stem}.{EXTENSION}")), stem);
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    (path.to_path_buf(), stem)
}

impl Archive {
    fn dir(&self) -> PathBuf {
        self.path.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    /// An archive with no single file.
    fn without_single(path: PathBuf, stem: String, mode: Mode) -> Archive {
        Archive {
            path,
            stem,
            file: None,
            header: Header { seq: 0, catalog_pos: 0, catalog_len: 0, end: DATA_START },
            catalog: Catalog { created: now_secs(), next_id: 1, versions: Vec::new() },
            mode,
            fell_back: false,
            split: Vec::new(),
            split_problems: Vec::new(),
            versions: Vec::new(),
            stale_single: false,
            lock: None,
        }
    }

    /// Read the split layout's backups and list every version.
    fn attach_split(mut self) -> Archive {
        let (backups, problems) = crate::split::list(&self.dir(), &self.stem);
        self.split = backups;
        self.split_problems = problems;
        self.relist();
        self
    }

    fn relist(&mut self) {
        let mut all: Vec<Version> = self.catalog.versions.clone();
        all.extend(self.split.iter().map(|b| b.version.clone()));
        all.sort_by_key(|v| v.id);
        self.versions = all;
    }

    /// Open an existing archive to read it. Backups may run meanwhile.
    /// `path` is the single file, or any file of a split backup, or where
    /// the single file would be.
    pub fn open(path: &Path) -> Result<Archive> {
        let (nominal, stem) = resolve(path);
        let single = match OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&nominal)
        {
            Ok(f) => Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io(&nominal, e)),
        };
        let err = match single.map(|f| Self::load(&nominal, f, Mode::Read)) {
            Some(Ok(mut a)) => {
                a.stem = stem;
                return Ok(a.attach_split());
            }
            Some(Err(e)) => Some(e),
            None => None,
        };
        let mut a = Self::without_single(nominal.clone(), stem, Mode::Read).attach_split();
        if !a.split.is_empty() {
            if let Some(e) = err {
                a.split_problems.insert(0, e.to_string());
            }
            return Ok(a);
        }
        Err(match err {
            Some(e) => e,
            None if !a.split_problems.is_empty() => Error::Corrupt(a.split_problems.join("; ")),
            None => Error::io(&nominal, std::io::Error::new(std::io::ErrorKind::NotFound, "no backup is there")),
        })
    }

    /// Open (or create) the single file to add backups to it. Fails if
    /// another backup is writing it.
    pub fn open_for_backup(path: &Path) -> Result<Archive> {
        let (path, stem) = resolve(path);
        let path = path.as_path();
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir).ctx(dir)?;
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => {
                return Err(Error::Invalid(format!(
                    "{} is in use by another backup",
                    path.display()
                )));
            }
            Err(e) => return Err(Error::io(path, e)),
        };
        if file.metadata().ctx(path)?.len() == 0 {
            let header = Header {
                seq: 1,
                catalog_pos: 0,
                catalog_len: 0,
                end: DATA_START,
            };
            let mut head = header.encode();
            head.extend_from_slice(&[0u8; SLOT as usize]);
            write_at(&file, path, 0, &head)?;
            file.sync_all().ctx(path)?;
            let mut a = Self::without_single(path.to_path_buf(), stem, Mode::Single);
            a.file = Some(file);
            a.header = header;
            return Ok(a.attach_split());
        }
        let mut a = Self::load(path, file, Mode::Single)?;
        a.stem = stem;
        Ok(a.attach_split())
    }

    /// Open an archive to add backups to it in the split layout: one new
    /// file per backup, in pieces of at most `piece_bytes` (0: one piece).
    /// A single file already there stays readable, and its backups are
    /// dropped by retention like the others. Fails if another backup is
    /// writing it.
    pub fn open_for_split_backup(path: &Path, piece_bytes: u64) -> Result<Archive> {
        let (nominal, stem) = resolve(path);
        let mode = Mode::Split(piece_bytes);
        let dir = nominal.parent().map(Path::to_path_buf).unwrap_or_default();
        let lock = crate::split::lock(&dir, &stem)?;
        let single = match OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(&nominal)
        {
            Ok(f) => Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => {
                return Err(Error::Invalid(format!("{} is in use by another backup", nominal.display())));
            }
            Err(e) => return Err(Error::io(&nominal, e)),
        };
        let mut a = match single {
            None => Self::without_single(nominal, stem, mode),
            Some(f) => {
                let empty = f.metadata().ctx(&nominal)?.len() == 0;
                match Self::load(&nominal, f, mode) {
                    Ok(mut a) => {
                        a.stem = stem.clone();
                        a.stale_single = a.catalog.versions.is_empty() && !a.fell_back;
                        a
                    }
                    // Made by a single-file backup stopped before its header.
                    Err(_) if empty => {
                        let mut a = Self::without_single(nominal, stem, mode);
                        a.stale_single = true;
                        a
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        a.lock = Some(lock);
        Ok(a.attach_split())
    }

    /// Put an archive back as it was before a backup that didn't finish
    /// (stopped, failed or killed): delete what a split backup left, and
    /// the single file if it holds no backups, else cut off what lies
    /// past its last one. Returns the bytes freed and whether the single
    /// file was deleted. A single file whose newest header couldn't be
    /// read (what lies past may still be recovered by hand) is left alone.
    pub fn discard_unfinished(path: &Path) -> Result<(u64, bool)> {
        let (path, stem) = resolve(path);
        let path = path.as_path();
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut freed = 0u64;
        if crate::split::leftovers(&dir, &stem, false)? > 0 {
            let _lock = crate::split::lock(&dir, &stem)?;
            freed += crate::split::leftovers(&dir, &stem, true)?;
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((freed, false)),
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => {
                return Err(Error::Invalid(format!("{} is in use by another backup", path.display())));
            }
            Err(e) => return Err(Error::io(path, e)),
        };
        let len = file.metadata().ctx(path)?.len();
        // Length 0: made by a backup that stopped before writing its header.
        if len > 0 {
            let a = Self::load(path, file, Mode::Single)?;
            if a.fell_back {
                return Ok((freed, false));
            }
            if !a.catalog.versions.is_empty() {
                let cut = len.saturating_sub(a.header.end);
                if cut > 0 {
                    let f = a.file.as_ref().expect("loaded from a file");
                    f.set_len(a.header.end).ctx(path)?;
                    f.sync_all().ctx(path)?;
                }
                return Ok((freed + cut, false));
            }
        } else {
            drop(file);
        }
        fs::remove_file(path).ctx(path)?;
        Ok((freed + len, true))
    }

    /// Bytes an interrupted backup left, which the next backup removes.
    pub fn leftover_bytes(&self) -> u64 {
        let mut n = 0;
        if let Some(f) = &self.file
            && !self.fell_back
        {
            let len = f.metadata().map_or(0, |m| m.len());
            n += if self.stale_single { len } else { len.saturating_sub(self.header.end) };
        }
        if let Mode::Split(_) = self.mode {
            if self.stale_single && self.file.is_none() {
                n += fs::metadata(&self.path).map_or(0, |m| m.len());
            }
            n += crate::split::leftovers(&self.dir(), &self.stem, false).unwrap_or(0);
        }
        n
    }

    /// Before a split backup: remove what interrupted ones left.
    fn clear_leftovers(&mut self) -> Result<()> {
        crate::split::leftovers(&self.dir(), &self.stem, true)?;
        if self.stale_single {
            self.file = None;
            match fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(&self.path, e)),
            }
            self.stale_single = false;
            self.catalog.versions.clear();
        } else if let Some(f) = &self.file
            && !self.fell_back
            && f.metadata().ctx(&self.path)?.len() > self.header.end
        {
            f.set_len(self.header.end).ctx(&self.path)?;
        }
        Ok(())
    }

    fn load(path: &Path, file: File, mode: Mode) -> Result<Archive> {
        let len = file.metadata().ctx(path)?.len();
        if len < DATA_START {
            return Err(bad(path, "not a BackThatUp backup file"));
        }
        let head = read_at(&file, path, 0, DATA_START)?;
        let mut headers: Vec<Header> = [&head[..SLOT as usize], &head[SLOT as usize..]]
            .into_iter()
            .filter_map(Header::decode)
            .collect();
        if headers.is_empty() {
            return Err(bad(path, "not a BackThatUp backup file"));
        }
        // Newest first. If the newest one's catalog can't be read (a drive
        // that lost writes it said were saved), the older slot still names
        // the catalog before it. The next commit overwrites the bad slot.
        headers.sort_by_key(|h| std::cmp::Reverse(h.seq));
        let mut first_err = None;
        for (i, header) in headers.into_iter().enumerate() {
            match Self::read_catalog(path, &file, len, &header) {
                Ok(catalog) => {
                    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    let mut a = Self::without_single(path.to_path_buf(), stem, mode);
                    a.file = Some(file);
                    a.header = header;
                    a.catalog = catalog;
                    a.fell_back = i > 0;
                    a.relist();
                    return Ok(a);
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err.expect("at least one header"))
    }

    fn read_catalog(path: &Path, file: &File, len: u64, header: &Header) -> Result<Catalog> {
        if header.end > len || header.catalog_pos + header.catalog_len > header.end {
            return Err(bad(path, "the file is shorter than its header says"));
        }
        if header.catalog_len == 0 {
            return Ok(Catalog {
                created: now_secs(),
                next_id: 1,
                versions: Vec::new(),
            });
        }
        let obj = read_at(file, path, header.catalog_pos, header.catalog_len)?;
        let json = object::decode(&obj).map_err(|e| bad(path, format!("catalog: {e}")))?;
        let mut c: Catalog = serde_json::from_slice(&json).map_err(|e| bad(path, format!("catalog: {e}")))?;
        c.versions.iter_mut().for_each(Version::upgrade_parts);
        Ok(c)
    }

    /// Where the single file is or would be: `<dir>\<stem>.btu`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Versions, oldest first.
    pub fn versions(&self) -> &[Version] {
        &self.versions
    }

    pub fn version(&self, id: u32) -> Result<&Version> {
        self.versions
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| Error::Invalid(format!("{} has no version {id}", self.path.display())))
    }

    pub fn latest(&self) -> Option<&Version> {
        self.versions.last()
    }

    /// Whether `id` is in its own file (the split layout).
    pub fn is_split(&self, id: u32) -> bool {
        self.split.iter().any(|b| b.id == id)
    }

    /// The files of version `id`: the single file, or its own pieces.
    pub fn files_of(&self, id: u32) -> Vec<PathBuf> {
        match self.split.iter().find(|b| b.id == id) {
            Some(b) => b.segs.iter().map(|s| s.path.clone()).collect(),
            None => vec![self.path.clone()],
        }
    }

    /// The backups `v` needs whose files are gone.
    pub fn missing_needs(&self, v: &Version) -> Vec<u32> {
        v.needs.iter().copied().filter(|n| !self.split.iter().any(|b| b.id == *n)).collect()
    }

    /// Whether the next backup in this layout can be incremental: the
    /// latest version is in it and has everything it needs.
    pub fn can_add_incremental(&self) -> bool {
        match (self.mode, self.latest()) {
            (_, None) | (Mode::Read, _) => false,
            (Mode::Single, Some(v)) => self.catalog.versions.last().is_some_and(|c| c.id == v.id),
            (Mode::Split(_), Some(v)) => self.is_split(v.id) && self.missing_needs(v).is_empty(),
        }
    }

    /// Size of the committed files.
    pub fn file_bytes(&self) -> u64 {
        let single = if self.file.is_some() && !self.stale_single { self.header.end } else { 0 };
        single + self.split.iter().map(crate::split::Backup::len).sum::<u64>()
    }

    /// Every stretch of positions and the file holding it.
    fn segs(&self) -> Vec<crate::split::Seg> {
        let mut v = Vec::new();
        if self.file.is_some() {
            v.push(crate::split::Seg { path: self.path.clone(), base: 0, len: self.header.end });
        }
        for b in &self.split {
            v.extend(b.segs.iter().cloned());
        }
        v
    }

    /// Whether `len` stored bytes at `pos` are inside a committed file.
    fn holds(&self, pos: u64, len: u64) -> std::result::Result<(), String> {
        let id = crate::split::id_of(pos);
        let (start, end) = if id == 0 {
            if self.file.is_none() {
                return Err("points into a backup file that is not there".into());
            }
            (DATA_START, self.header.end)
        } else {
            match self.split.iter().find(|b| b.id == id) {
                Some(b) => (crate::split::base(id) + crate::split::HEAD, crate::split::base(id) + b.len()),
                None => return Err(crate::split::missing_at(pos).to_string()),
            }
        };
        if pos < start || pos + len > end {
            return Err("points outside the file".into());
        }
        Ok(())
    }

    fn read(&self, pos: u64, len: u64) -> Result<Vec<u8>> {
        let id = crate::split::id_of(pos);
        if id == 0 {
            let f = self.file.as_ref().ok_or_else(|| crate::split::missing_at(pos))?;
            return read_at(f, &self.path, pos, len);
        }
        let b = self.split.iter().find(|b| b.id == id).ok_or_else(|| crate::split::missing_at(pos))?;
        crate::split::Files::new(b.segs.clone()).read_at(pos, len)
    }

    /// The block map of the primary part of version `id`, sorted by offset.
    pub fn blocks(&self, id: u32) -> Result<Vec<Block>> {
        let v = self.version(id)?;
        self.part_blocks(id, v.primary())
    }

    /// The block map of part `part` of version `id`, sorted by offset.
    pub fn part_blocks(&self, id: u32, part: usize) -> Result<Vec<Block>> {
        let v = self.version(id)?;
        let p = v
            .parts
            .get(part)
            .ok_or_else(|| Error::Invalid(format!("version {id} has no part {}", part + 1)))?;
        self.map(p).map_err(|e| bad(&self.path, format!("version {id}: {e}")))
    }

    fn map(&self, p: &Part) -> std::result::Result<Vec<Block>, String> {
        if p.blocks == 0 && p.map_len == 0 {
            return Ok(Vec::new());
        }
        let obj = self.read(p.map_pos, p.map_len).map_err(|e| e.to_string())?;
        let raw = object::decode(&obj).map_err(|e| format!("{} map: {e}", p.name()))?;
        if raw.len() % ENTRY != 0 || (raw.len() / ENTRY) as u64 != p.blocks {
            return Err(format!("{} map has the wrong size", p.name()));
        }
        let blocks: Vec<Block> = raw.as_chunks::<ENTRY>().0.iter().map(|c| Block::decode(c)).collect();
        for b in &blocks {
            self.holds(b.pos, u64::from(b.stored)).map_err(|e| format!("{} map {e}", p.name()))?;
        }
        Ok(blocks)
    }

    /// Read version `id`'s primary part (its first volume) as a partition.
    pub fn reader(&self, id: u32) -> Result<VersionReader> {
        let v = self.version(id)?;
        self.part_reader(id, v.primary())
    }

    /// Read part `part` of version `id` like a disk.
    pub fn part_reader(&self, id: u32, part: usize) -> Result<VersionReader> {
        let v = self.version(id)?.clone();
        let blocks = self.part_blocks(id, part)?;
        let files = match &self.file {
            Some(_) => {
                let f = OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                    .open(&self.path)
                    .ctx(&self.path)?;
                crate::split::Files::with_open(self.segs(), f)
            }
            None => crate::split::Files::new(self.segs()),
        };
        Ok(VersionReader {
            path: self.path.clone(),
            blocks,
            files,
            part: v.parts[part].clone(),
            index: part,
            version: v,
            pos: 0,
            cached: VecDeque::new(),
            stored: VecDeque::new(),
        })
    }

    fn need_writable(&self) -> Result<()> {
        if self.mode == Mode::Read {
            Err(Error::Invalid(format!("{} was opened read-only", self.path.display())))
        } else {
            Ok(())
        }
    }

    fn single_file(&self) -> Result<&File> {
        self.file
            .as_ref()
            .ok_or_else(|| Error::Invalid(format!("{} is not there", self.path.display())))
    }

    /// The number the next version gets.
    fn next_id(&self) -> u32 {
        let after = self.versions.iter().map(|v| v.id + 1).max().unwrap_or(1);
        after.max(self.catalog.next_id).max(1)
    }

    /// Back up a partition read from `reader` as a new version. With
    /// `full` false, blocks unchanged since the latest version are shared
    /// with it instead of written again.
    #[allow(clippy::too_many_arguments)]
    pub fn backup<R: Read + Seek>(
        &mut self,
        reader: &mut R,
        bitmap: Option<&ClusterBitmap>,
        excluded: &[(u64, u64)],
        opts: &ImageOptions,
        compression: Compression,
        full: bool,
        progress: &mut dyn FnMut(&ImageProgress),
    ) -> Result<(Version, ImageStats)> {
        let mut b = self.begin(compression, full, opts.taken_ns)?;
        let stats = b.add(PartKind::Volume, "", reader, bitmap, excluded, opts, progress)?;
        let v = b.finish(Vec::new())?;
        Ok((v, stats))
    }

    /// Start a backup of several parts, committed as one version by
    /// [`NewVersion::finish`]. With `full` false, each part shares the
    /// blocks unchanged since the same part in the latest version.
    pub fn begin(&mut self, compression: Compression, full: bool, taken_ns: Option<u64>) -> Result<NewVersion<'_>> {
        self.need_writable()?;
        let (time, time_ns) = match taken_ns {
            Some(ns) => (ns / 1_000_000_000, ns),
            None => (now_secs(), now_ns()),
        };
        let id = self.next_id();
        let base = if full || !self.can_add_incremental() { None } else { self.latest().cloned() };
        let (start, out) = match self.mode {
            Mode::Split(max) => {
                self.clear_leftovers()?;
                let p = crate::split::Pieces::create(&self.dir(), &self.stem, id, time, base.is_none(), max)?;
                debug_assert_eq!(p.len(), crate::split::HEAD);
                let out = BufWriter::with_capacity(IO_BUF, Sink::Pieces(p));
                (crate::split::base(id) + crate::split::HEAD, Some(out))
            }
            _ => (self.append_start()?, None),
        };
        Ok(NewVersion {
            archive: self,
            id,
            compression,
            base,
            time,
            time_ns,
            start,
            pos: start,
            parts: Vec::new(),
            any_shared: false,
            first: None,
            out,
            needs: std::collections::BTreeSet::new(),
        })
    }

    /// Write `extra` (a block map, or nothing) and `catalog` at `end`, flush,
    /// then switch the header to them.
    fn commit(&mut self, end: u64, extra: &[u8], catalog: Catalog) -> Result<()> {
        let json = serde_json::to_vec(&catalog).expect("catalog serializes");
        let cat = object::encode(&json, Compression::Fast);
        let mut tail = Vec::with_capacity(extra.len() + cat.len());
        tail.extend_from_slice(extra);
        tail.extend_from_slice(&cat);
        let file = self.single_file()?;
        write_at(file, &self.path, end, &tail)?;
        file.sync_all().ctx(&self.path)?;
        let header = Header {
            seq: self.header.seq + 1,
            catalog_pos: end + extra.len() as u64,
            catalog_len: cat.len() as u64,
            end: end + tail.len() as u64,
        };
        let slot = (header.seq % 2) * SLOT;
        write_at(file, &self.path, slot, &header.encode())?;
        file.sync_all().ctx(&self.path)?;
        self.header = header;
        self.catalog = catalog;
        self.fell_back = false;
        self.relist();
        Ok(())
    }

    /// Where the next write goes. Normally the committed end, dropping
    /// whatever an interrupted backup left past it; after a fallback to the
    /// older header, the end of the file, so nothing is cut off.
    fn append_start(&mut self) -> Result<u64> {
        let file = self.single_file()?;
        if self.fell_back {
            return file.metadata().ctx(&self.path).map(|m| m.len());
        }
        let end = self.header.end;
        file.set_len(end).ctx(&self.path)?;
        Ok(end)
    }

    fn commit_catalog(&mut self, catalog: Catalog) -> Result<()> {
        let end = self.append_start()?;
        self.commit(end, &[], catalog)
    }

    /// Drop versions. In the single file their space is reused only after
    /// [`Archive::compact`]; a split backup's files are deleted. A split
    /// backup that a version not dropped needs can't be dropped.
    pub fn forget(&mut self, ids: &[u32]) -> Result<usize> {
        self.need_writable()?;
        for b in self.split.iter().filter(|b| ids.contains(&b.id)) {
            if let Some(v) = self.versions.iter().find(|v| !ids.contains(&v.id) && v.needs.contains(&b.id)) {
                return Err(Error::Invalid(format!(
                    "backup {} is needed by backup {}: delete that one too",
                    b.id, v.id
                )));
            }
        }
        let before = self.versions.len();
        let mut catalog = self.catalog.clone();
        catalog.versions.retain(|v| !ids.contains(&v.id));
        if catalog.versions.len() != self.catalog.versions.len() {
            self.commit_catalog(catalog)?;
        }
        // Newest first: none of these is needed by a version kept.
        let mut gone: Vec<crate::split::Backup> = Vec::new();
        for b in self.split.iter().filter(|b| ids.contains(&b.id)).rev() {
            crate::split::delete(b)?;
            gone.push(b.clone());
        }
        self.split.retain(|b| !gone.iter().any(|g| g.id == b.id));
        self.relist();
        // A single file left with nothing in it, next to split backups.
        if matches!(self.mode, Mode::Split(_)) && self.file.is_some() && self.catalog.versions.is_empty() && !self.fell_back {
            self.file = None;
            fs::remove_file(&self.path).ctx(&self.path)?;
        }
        Ok(before - self.versions.len())
    }

    /// Drop the versions `policy` doesn't keep, and none a kept one needs.
    /// Returns how many went.
    pub fn apply_retention(&mut self, policy: &crate::forget::Policy) -> Result<usize> {
        if policy.is_empty() {
            return Ok(0);
        }
        let as_snaps: Vec<(String, crate::snapshot::Snapshot)> = self
            .versions
            .iter()
            .map(|v| {
                (
                    v.id.to_string(),
                    crate::snapshot::Snapshot {
                        time: v.time,
                        time_ns: v.time_ns,
                        host: String::new(),
                        source: String::new(),
                        vss: v.vss,
                        partition: None,
                        image: None,
                        files: 0,
                        dirs: 0,
                        bytes: 0,
                        excluded: 0,
                        ignore: Ignore::new(),
                        errors: Vec::new(),
                        restored: Vec::new(),
                        entries: Vec::new(),
                    },
                )
            })
            .collect();
        let mut drop: Vec<u32> = crate::forget::plan(&as_snaps, policy)
            .into_iter()
            .filter(|d| !d.keep())
            .filter_map(|d| d.id.parse().ok())
            .collect();
        // Keep what the kept ones need, and what those need.
        let mut need: Vec<u32> = self
            .versions
            .iter()
            .filter(|v| !drop.contains(&v.id))
            .flat_map(|v| v.needs.iter().copied())
            .collect();
        while let Some(n) = need.pop() {
            if let Some(i) = drop.iter().position(|d| *d == n) {
                drop.remove(i);
                if let Some(v) = self.versions.iter().find(|v| v.id == n) {
                    need.extend(v.needs.iter().copied());
                }
            }
        }
        self.forget(&drop)
    }

    /// Bytes in the single file that no version uses any more.
    pub fn unused_bytes(&self) -> Result<u64> {
        if self.file.is_none() {
            return Ok(0);
        }
        let mut used: HashSet<u64> = HashSet::new();
        let mut live = 0u64;
        for v in &self.catalog.versions {
            for (i, p) in v.parts.iter().enumerate() {
                live += p.map_len;
                for b in self.part_blocks(v.id, i)? {
                    if used.insert(b.pos) {
                        live += u64::from(b.stored);
                    }
                }
            }
        }
        live += self.header.catalog_len;
        Ok((self.header.end - DATA_START).saturating_sub(live))
    }

    /// Open again the way it was opened.
    fn reopen(&mut self) -> Result<Archive> {
        self.file = None;
        self.lock = None;
        match self.mode {
            Mode::Split(max) => Archive::open_for_split_backup(&self.path, max),
            Mode::Single => Archive::open_for_backup(&self.path),
            Mode::Read => Archive::open(&self.path),
        }
    }

    /// Rewrite the single file without the space dropped versions left.
    /// Writes a new file next to it, then swaps them. Returns the bytes
    /// freed.
    pub fn compact(&mut self, progress: &mut dyn FnMut(u64, u64)) -> Result<u64> {
        self.need_writable()?;
        if self.file.is_none() {
            return Ok(0);
        }
        let old_size = self.header.end;
        let tmp = self.path.with_extension("btu-compacting");
        let _ = fs::remove_file(&tmp);
        let out_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .open(&tmp)
            .ctx(&tmp)?;
        let maps: Vec<Vec<Vec<Block>>> = self
            .catalog
            .versions
            .iter()
            .map(|v| (0..v.parts.len()).map(|i| self.part_blocks(v.id, i)).collect::<Result<Vec<_>>>())
            .collect::<Result<_>>()?;
        let total: u64 = maps.iter().flatten().map(|m| m.len() as u64).sum();
        let res = (|| -> Result<Catalog> {
            let mut w = BufWriter::with_capacity(IO_BUF, &out_file);
            w.write_all(&[0u8; DATA_START as usize]).ctx(&tmp)?;
            let mut pos = DATA_START;
            let mut moved: HashMap<u64, u64> = HashMap::new();
            let mut catalog = self.catalog.clone();
            let mut done = 0u64;
            for (v, vmaps) in catalog.versions.iter_mut().zip(&maps) {
                for (part, map) in v.parts.iter_mut().zip(vmaps) {
                    let mut new_map = Vec::with_capacity(map.len() * ENTRY);
                    for b in map {
                        let at = match moved.get(&b.pos) {
                            Some(&p) => p,
                            None => {
                                let obj = self.read(b.pos, u64::from(b.stored))?;
                                w.write_all(&obj).ctx(&tmp)?;
                                moved.insert(b.pos, pos);
                                pos += obj.len() as u64;
                                pos - obj.len() as u64
                            }
                        };
                        Block { pos: at, ..*b }.encode(&mut new_map);
                        done += 1;
                        progress(done, total);
                    }
                    if map.is_empty() {
                        part.map_pos = 0;
                        part.map_len = 0;
                        continue;
                    }
                    let enc = object::encode(&new_map, Compression::Fast);
                    w.write_all(&enc).ctx(&tmp)?;
                    part.map_pos = pos;
                    part.map_len = enc.len() as u64;
                    pos += enc.len() as u64;
                }
                // Older programs read a one-part version from these.
                (v.map_pos, v.map_len) = if v.parts.len() == 1 {
                    (v.parts[0].map_pos, v.parts[0].map_len)
                } else {
                    (0, 0)
                };
            }
            let json = serde_json::to_vec(&catalog).expect("catalog serializes");
            let cat = object::encode(&json, Compression::Fast);
            w.write_all(&cat).ctx(&tmp)?;
            w.flush().ctx(&tmp)?;
            drop(w);
            let header = Header {
                seq: 1,
                catalog_pos: pos,
                catalog_len: cat.len() as u64,
                end: pos + cat.len() as u64,
            };
            write_at(&out_file, &tmp, 0, &header.encode())?;
            out_file.sync_all().ctx(&tmp)?;
            Ok(catalog)
        })();
        drop(out_file);
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // Swap: the open handle must go first.
        let lock = self.lock.take();
        self.file = None;
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let e = Error::io(&self.path, e);
            let _ = fs::remove_file(&tmp);
            drop(lock);
            *self = self.reopen()?;
            return Err(e);
        }
        drop(lock);
        *self = self.reopen()?;
        Ok(old_size.saturating_sub(self.header.end))
    }

    /// Check the archive. Quick: every version's map reads and points
    /// inside the files, and every split backup a version needs is there.
    /// Full: also read and re-hash every block.
    pub fn verify(&self, full: bool, progress: &mut dyn FnMut(u64, u64)) -> Result<VerifyReport> {
        let mut r = VerifyReport {
            versions: self.versions.len(),
            full,
            ..Default::default()
        };
        r.problems.extend(self.split_problems.iter().cloned());
        let mut unique: HashMap<u64, Block> = HashMap::new();
        for v in &self.versions {
            let gone = self.missing_needs(v);
            if !gone.is_empty() {
                let list: Vec<String> = gone.iter().map(u32::to_string).collect();
                r.problems.push(format!(
                    "version {}: the files of backup {} it needs are missing",
                    v.id,
                    list.join(", ")
                ));
                continue;
            }
            for i in 0..v.parts.len() {
                match self.part_blocks(v.id, i) {
                    Ok(m) => {
                        for b in m {
                            unique.entry(b.pos).or_insert(b);
                        }
                    }
                    Err(e) => r.problems.push(format!("version {}: {e}", v.id)),
                }
            }
        }
        r.blocks = unique.len() as u64;
        if full {
            let mut list: Vec<Block> = unique.into_values().collect();
            list.sort_by_key(|b| b.pos);
            let bad = check_stored(&self.segs(), &list, progress)?;
            r.damaged = bad.len() as u64;
            for (b, e) in bad.iter().take(20) {
                r.problems.push(format!("block at partition offset {:#x}: {e}", b.offset));
            }
        }
        Ok(r)
    }

    /// Read part `part` of version `id` again from `reader`, the source it
    /// was backed up from (the same shadow copy), the same way the backup
    /// read it, and check that every block matches what the version
    /// stored. `progress` gets bytes done and the total.
    #[allow(clippy::too_many_arguments)]
    pub fn compare_part<R: Read + Seek>(
        &self,
        id: u32,
        part: usize,
        reader: &mut R,
        bitmap: Option<&ClusterBitmap>,
        excluded: &[(u64, u64)],
        opts: &ImageOptions,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<CompareReport> {
        let v = self.version(id)?;
        let name = v.parts.get(part).map(Part::name).unwrap_or_default();
        let map: HashMap<u64, Block> = self.part_blocks(id, part)?.into_iter().map(|b| (b.offset, b)).collect();
        let mut opts = opts.clone();
        opts.block_size = v.block_size;
        let excluded = merge_ranges(excluded.to_vec());
        let mut r = CompareReport::default();
        let mut seen: HashSet<u64> = HashSet::with_capacity(map.len());
        let mut stats = ImageStats::default();
        // This thread reads the source; workers hash what it read.
        let n = workers();
        let (tx, rx) = sync_channel::<(u64, Vec<u8>)>(n * 2);
        let rx = Mutex::new(rx);
        let differs: Mutex<Vec<u64>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..n {
                s.spawn(|| {
                    loop {
                        let Ok((offset, data)) = rx.lock().expect("compare queue").recv() else { break };
                        let ok = map.get(&offset).is_some_and(|b| {
                            b.length as usize == data.len() && blake3::hash(&data).as_bytes() == &b.hash
                        });
                        if !ok {
                            differs.lock().expect("compare results").push(offset);
                        }
                    }
                });
            }
            let scanned = scan_blocks(
                reader,
                bitmap,
                &excluded,
                &opts,
                &mut stats,
                &mut |p| progress(p.done, p.data_total),
                &mut |offset, data| {
                    seen.insert(offset);
                    tx.send((offset, data.to_vec()))
                        .map_err(|_| Error::Invalid("the compare workers stopped".into()))?;
                    Ok(0)
                },
            );
            drop(tx);
            scanned
        })?;
        let mut differs = differs.into_inner().expect("compare results");
        differs.sort_unstable();
        let mut bad = differs.len() as u64;
        let mut problems: Vec<String> = differs
            .iter()
            .take(20)
            .map(|o| format!("{name}: data at {o:#x} differs from the source"))
            .collect();
        let mut empty: Vec<u64> = map.values().filter(|b| !seen.contains(&b.offset)).map(|b| b.offset).collect();
        empty.sort_unstable();
        for o in empty {
            bad += 1;
            if problems.len() < 20 {
                problems.push(format!("{name}: data at {o:#x} is empty on the source"));
            }
        }
        r.blocks = seen.len() as u64;
        r.bytes = stats.bytes_read;
        r.different = bad;
        r.problems = problems;
        Ok(r)
    }

    /// Read the blocks of version `id` from the disk, bypassing the
    /// Windows file cache, and check each against its hash. With
    /// `only_new`, just the blocks it wrote, not the ones it shares with
    /// the version before it (checked when that one was written).
    /// `progress` gets blocks done and the total.
    pub fn reread_version(
        &self,
        id: u32,
        only_new: bool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<CompareReport> {
        let v = self.version(id)?;
        let mut unique: HashMap<u64, Block> = HashMap::new();
        for i in 0..v.parts.len() {
            for b in self.part_blocks(id, i)? {
                unique.entry(b.pos).or_insert(b);
            }
        }
        // A version shares blocks only with the one that was latest when
        // it began: the one before it.
        let before = self.versions.iter().take_while(|p| p.id != id).last();
        if let Some(p) = before.filter(|_| only_new && !v.full) {
            for i in 0..p.parts.len() {
                for b in self.part_blocks(p.id, i)? {
                    unique.remove(&b.pos);
                }
            }
        }
        let mut list: Vec<Block> = unique.into_values().collect();
        list.sort_by_key(|b| b.pos);
        let bad = check_stored(&self.segs(), &list, progress)?;
        Ok(CompareReport {
            blocks: list.len() as u64,
            bytes: list.iter().map(|b| u64::from(b.stored)).sum(),
            different: bad.len() as u64,
            problems: bad
                .iter()
                .take(20)
                .map(|(b, e)| format!("stored block for {:#x}: {e}", b.offset))
                .collect(),
            ..Default::default()
        })
    }
}

/// Compression and hashing threads: every core but one, which reads.
fn workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .saturating_sub(1)
        .clamp(1, 16)
}

/// Read `list` (sorted by position) off the disk in large uncached reads
/// on this thread, while workers decompress and re-hash each block.
/// Returns the blocks that failed, by partition offset. `progress` gets
/// blocks checked and the total.
fn check_stored(
    segs: &[crate::split::Seg],
    list: &[Block],
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Vec<(Block, String)>> {
    let mut files = crate::split::Files::new(segs.to_vec());
    let mut src: Option<(usize, Uncached)> = None;
    let total = list.len() as u64;
    let n = workers();
    let (tx, rx) = sync_channel::<(Block, Option<Vec<u8>>)>(n * 8);
    let rx = Mutex::new(rx);
    let bad: Mutex<Vec<(Block, String)>> = Mutex::new(Vec::new());
    let done = AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..n {
            s.spawn(|| {
                loop {
                    let Ok((b, obj)) = rx.lock().expect("check queue").recv() else { break };
                    if let Err(e) = check_block(obj.is_some(), obj.as_deref().unwrap_or(&[]), &b) {
                        bad.lock().expect("check results").push((b, e));
                    }
                    done.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let mut i = 0;
        'read: while i < list.len() {
            let b = list[i];
            let end_of = |b: &Block| b.pos + u64::from(b.stored);
            let Some(si) = files.find(b.pos) else {
                if tx.send((b, None)).is_err() {
                    break 'read;
                }
                i += 1;
                continue;
            };
            let seg = &segs[si];
            let seg_end = seg.base + seg.len;
            // Across two pieces: read it the plain way.
            if end_of(&b) > seg_end {
                if tx.send((b, files.read_at(b.pos, u64::from(b.stored)).ok())).is_err() {
                    break 'read;
                }
                i += 1;
                continue;
            }
            let start = (b.pos - seg.base) & !(SECTOR - 1);
            // Take in the following blocks while they fit in one read.
            let mut j = i + 1;
            while j < list.len() && end_of(&list[j]) <= seg_end && end_of(&list[j]) - seg.base - start <= WINDOW as u64 {
                j += 1;
            }
            let end = end_of(&list[j - 1]) - seg.base;
            if src.as_ref().is_none_or(|(k, _)| *k != si) {
                src = Uncached::open(&seg.path).ok().map(|u| (si, u));
            }
            let got = match src.as_mut() {
                Some((_, u)) => u.read(start, end - start).map(<[u8]>::to_vec).ok(),
                None => None,
            };
            for b in &list[i..j] {
                let obj = got.as_ref().and_then(|buf| {
                    let at = (b.pos - seg.base - start) as usize;
                    buf.get(at..at + b.stored as usize).map(<[u8]>::to_vec)
                });
                if tx.send((*b, obj)).is_err() {
                    break 'read;
                }
            }
            i = j;
            progress(done.load(Ordering::Relaxed), total);
        }
        drop(tx);
    });
    progress(total, total);
    let mut bad = bad.into_inner().expect("check results");
    bad.sort_by_key(|(b, _)| b.offset);
    Ok(bad)
}

pub(crate) const SECTOR: u64 = 4096;
const WINDOW: usize = 8 << 20;

/// Reads a file with `FILE_FLAG_NO_BUFFERING`, so the data comes off the
/// disk and not from memory. Falls back to cached reads where the volume
/// refuses (sectors larger than 4 KiB).
pub(crate) struct Uncached {
    path: PathBuf,
    file: File,
    direct: bool,
    buf: Vec<u8>,
}

impl Uncached {
    pub(crate) fn open(path: &Path) -> Result<Uncached> {
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let direct = OpenOptions::new()
            .read(true)
            .share_mode(share)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path);
        let (file, direct) = match direct {
            Ok(f) => (f, true),
            Err(_) => (OpenOptions::new().read(true).share_mode(share).open(path).ctx(path)?, false),
        };
        Ok(Uncached { path: path.to_path_buf(), file, direct, buf: Vec::new() })
    }

    /// `len` bytes from `pos` (a multiple of 4 KiB); short at the end of
    /// the file.
    pub(crate) fn read(&mut self, pos: u64, len: u64) -> Result<&[u8]> {
        let want = len.div_ceil(SECTOR) * SECTOR;
        let need = want as usize + SECTOR as usize;
        if self.buf.len() < need {
            self.buf = vec![0u8; need];
        }
        loop {
            let skew = self.buf.as_ptr().align_offset(SECTOR as usize);
            let out = &mut self.buf[skew..skew + want as usize];
            let mut done = 0usize;
            let mut failed = None;
            while done < out.len() {
                match self.file.seek_read(&mut out[done..], pos + done as u64) {
                    Ok(0) => break,
                    Ok(n) => done += n,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
                // Unbuffered reads past the end come back short.
                if self.direct && !done.is_multiple_of(SECTOR as usize) {
                    break;
                }
            }
            match failed {
                // ERROR_INVALID_PARAMETER: the volume wants bigger sectors.
                Some(e) if self.direct && e.raw_os_error() == Some(87) => {
                    self.file = OpenOptions::new()
                        .read(true)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                        .open(&self.path)
                        .ctx(&self.path)?;
                    self.direct = false;
                }
                Some(e) => return Err(Error::io(&self.path, e)),
                None => return Ok(&self.buf[skew..skew + done.min(len as usize)]),
            }
        }
    }
}

/// What [`Archive::compare_part`] and [`Archive::reread_version`] found.
#[derive(Debug, Default, Clone)]
pub struct CompareReport {
    pub blocks: u64,
    pub bytes: u64,
    /// Blocks that differ or could not be read.
    pub different: u64,
    pub problems: Vec<String>,
    /// Blocks that differ on a part read live (no shadow copy): the
    /// source moved after it was read, so they are not failures.
    pub changed: u64,
    /// The parts those blocks are on.
    pub changed_parts: Vec<String>,
}

impl CompareReport {
    pub fn ok(&self) -> bool {
        self.different == 0 && self.problems.is_empty()
    }

    /// Count this part's differences as source changes, not failures:
    /// it was read live and may have been written to since.
    pub fn as_live(mut self, name: &str) -> CompareReport {
        if self.different > 0 {
            self.changed += self.different;
            self.changed_parts.push(name.to_string());
        }
        self.different = 0;
        self.problems.clear();
        self
    }

    pub fn add(&mut self, o: CompareReport) {
        self.blocks += o.blocks;
        self.bytes += o.bytes;
        self.different += o.different;
        self.changed += o.changed;
        for p in o.changed_parts {
            if !self.changed_parts.contains(&p) {
                self.changed_parts.push(p);
            }
        }
        for p in o.problems {
            if self.problems.len() < 20 {
                self.problems.push(p);
            }
        }
    }

    /// "1 block changed on Partition 1 while live", or empty.
    pub fn changed_note(&self) -> String {
        if self.changed == 0 {
            return String::new();
        }
        format!(
            "{} {} changed on {} (read live, no shadow copy)",
            self.changed,
            if self.changed == 1 { "block" } else { "blocks" },
            self.changed_parts.join(", ")
        )
    }
}

fn check_block(read_ok: bool, obj: &[u8], b: &Block) -> std::result::Result<Vec<u8>, String> {
    if !read_ok {
        return Err("could not be read".into());
    }
    let data = object::decode(obj).map_err(|e| e.to_string())?;
    if data.len() != b.length as usize {
        return Err(format!("{} bytes, expected {}", data.len(), b.length));
    }
    if blake3::hash(&data).as_bytes() != &b.hash {
        return Err("content does not match its hash".into());
    }
    Ok(data)
}

/// What [`Archive::verify`] found.
#[derive(Debug, Default, Clone)]
pub struct VerifyReport {
    pub versions: usize,
    /// Distinct stored blocks.
    pub blocks: u64,
    pub damaged: u64,
    pub full: bool,
    pub problems: Vec<String>,
}

impl VerifyReport {
    pub fn ok(&self) -> bool {
        self.damaged == 0 && self.problems.is_empty()
    }
}

/// A part of a version, readable like a disk: unstored ranges read as
/// zeroes.
pub struct VersionReader {
    path: PathBuf,
    files: crate::split::Files,
    pub version: Version,
    /// The part being read, and its index in `version.parts`.
    pub part: Part,
    pub index: usize,
    blocks: Vec<Block>,
    pos: u64,
    /// The last few blocks decoded, newest first: a filesystem reader
    /// (shrink planning, browsing) goes back and forth between a few.
    cached: VecDeque<(usize, Vec<u8>)>,
    /// The last few blocks read as stored, newest first, for
    /// [`Pieces`](crate::pipeline::Pieces): a shrunk volume's moved data
    /// comes a few clusters at a time from the same blocks.
    stored: VecDeque<(usize, Arc<crate::pipeline::Stored>)>,
}

/// Blocks [`VersionReader`] keeps decoded, and as stored.
const READER_CACHE: usize = 4;

impl VersionReader {
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    fn load(&mut self, i: usize) -> Result<&[u8]> {
        match self.cached.iter().position(|c| c.0 == i) {
            Some(0) => {}
            Some(k) => {
                let c = self.cached.remove(k).expect("found");
                self.cached.push_front(c);
            }
            None => {
                let b = self.blocks[i];
                let obj = self.files.read_at(b.pos, u64::from(b.stored))?;
                let data = check_block(true, &obj, &b).map_err(|e| {
                    bad(&self.path, format!("block at partition offset {:#x}: {e}", b.offset))
                })?;
                self.cached.push_front((i, data));
                self.cached.truncate(READER_CACHE);
            }
        }
        Ok(&self.cached[0].1)
    }

    /// Block `i` as stored, not yet decoded.
    fn stored(&mut self, i: usize) -> Result<crate::pipeline::Stored> {
        let b = self.blocks[i];
        let obj = self.files.read_at(b.pos, u64::from(b.stored))?;
        Ok(crate::pipeline::Stored {
            key: b.pos,
            obj,
            length: b.length,
            hash: b.hash,
            what: format!("{}: block at partition offset {:#x}", self.path.display(), b.offset),
        })
    }

    fn stored_cached(&mut self, i: usize) -> Result<Arc<crate::pipeline::Stored>> {
        if let Some(k) = self.stored.iter().position(|c| c.0 == i) {
            let c = self.stored.remove(k).expect("found");
            let s = c.1.clone();
            self.stored.push_front(c);
            return Ok(s);
        }
        let s = Arc::new(self.stored(i)?);
        self.stored.push_front((i, s.clone()));
        self.stored.truncate(READER_CACHE);
        Ok(s)
    }
}

impl crate::pipeline::Pieces for VersionReader {
    fn pieces(&mut self, pos: u64, len: usize, at: usize, out: &mut Vec<crate::pipeline::Piece>) -> Result<()> {
        let end = pos + len as u64;
        if end > self.part.total_bytes {
            return Err(bad(&self.path, format!("{pos:#x}+{len:#x} is past the end of the partition")));
        }
        let mut i = self.blocks.partition_point(|b| b.offset + u64::from(b.length) <= pos);
        while i < self.blocks.len() && self.blocks[i].offset < end {
            let b = self.blocks[i];
            let from = pos.max(b.offset);
            let to = end.min(b.offset + u64::from(b.length));
            let s = self.stored_cached(i)?;
            out.push(crate::pipeline::Piece {
                at: at + (from - pos) as usize,
                from: crate::pipeline::PieceSrc::Stored(s),
                skip: (from - b.offset) as usize,
                n: (to - from) as usize,
            });
            i += 1;
        }
        Ok(())
    }
}

impl VersionReader {
    /// Read from `pos` up to the end of the block or gap it is in.
    fn read_some(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let total = self.part.total_bytes;
        if self.pos >= total || out.is_empty() {
            return Ok(0);
        }
        let want = (out.len() as u64).min(total - self.pos) as usize;
        // First block that ends after pos.
        let i = self
            .blocks
            .partition_point(|b| b.offset + u64::from(b.length) <= self.pos);
        let n = match self.blocks.get(i) {
            Some(b) if b.offset <= self.pos => {
                let skip = (self.pos - b.offset) as usize;
                let pos = self.pos;
                let data = self
                    .load(i)
                    .map_err(|e| std::io::Error::other(format!("{e} (at {pos:#x})")))?;
                let n = want.min(data.len() - skip);
                out[..n].copy_from_slice(&data[skip..skip + n]);
                n
            }
            next => {
                let gap_end = next.map_or(total, |b| b.offset);
                let n = want.min((gap_end - self.pos) as usize);
                out[..n].fill(0);
                n
            }
        };
        self.pos += n as u64;
        Ok(n)
    }
}

/// Fills `out` completely unless the partition ends first: filesystem
/// readers (the `ntfs` crate) expect reads not to stop at block edges.
impl Read for VersionReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut done = 0;
        while done < out.len() {
            let n = self.read_some(&mut out[done..])?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }
}

impl Seek for VersionReader {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let total = self.part.total_bytes as i128;
        let p = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => total + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if p < 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

impl BlockSource for VersionReader {
    fn total_bytes(&self) -> u64 {
        self.part.total_bytes
    }
    fn block_size(&self) -> u32 {
        self.version.block_size
    }
    fn len(&self) -> usize {
        self.blocks.len()
    }
    fn block(&self, i: usize) -> (u64, u32) {
        (self.blocks[i].offset, self.blocks[i].length)
    }
    fn read(&mut self, i: usize) -> Result<Vec<u8>> {
        self.load(i).map(<[u8]>::to_vec)
    }
    fn fetch(&mut self, i: usize) -> Result<crate::pipeline::Fetched> {
        self.stored(i).map(crate::pipeline::Fetched::stored)
    }
    fn zeros(&self) -> Option<Vec<(u64, u64)>> {
        Some(self.part.zeros.clone())
    }
}

/// A backup being written: add its parts, then [`finish`](Self::finish).
/// Dropped unfinished, it leaves the archive as it was.
pub struct NewVersion<'a> {
    archive: &'a mut Archive,
    id: u32,
    compression: Compression,
    base: Option<Version>,
    time: u64,
    time_ns: u64,
    start: u64,
    pos: u64,
    parts: Vec<Part>,
    any_shared: bool,
    /// The first part's options (block size, ignore rules); errors of all.
    first: Option<ImageOptions>,
    /// Split layout: the new backup's file, being written.
    out: Option<BufWriter<Sink>>,
    /// Split layout: backups whose files the blocks so far are in.
    needs: std::collections::BTreeSet<u32>,
}

/// Where a backup's blocks go: the single file, or a split backup's pieces.
enum Sink {
    File(File),
    Pieces(crate::split::Pieces),
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Sink::File(f) => f.write(buf),
            Sink::Pieces(p) => p.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Sink::File(f) => f.flush(),
            Sink::Pieces(p) => p.flush(),
        }
    }
}

impl NewVersion<'_> {
    /// Read one part from `reader` (offsets 0 to `opts.total_bytes`) and
    /// add it. `disk` is the id of the disk it is on, or empty.
    #[allow(clippy::too_many_arguments)]
    pub fn add<R: Read + Seek>(
        &mut self,
        kind: PartKind,
        disk: &str,
        reader: &mut R,
        bitmap: Option<&ClusterBitmap>,
        excluded: &[(u64, u64)],
        opts: &ImageOptions,
        progress: &mut dyn FnMut(&ImageProgress),
    ) -> Result<ImageStats> {
        let a = &mut *self.archive;
        let block_size = self.first.as_ref().map_or(opts.block_size.max(4096), |f| f.block_size);
        let mut part = Part {
            kind,
            disk: disk.to_string(),
            partition: opts.partition.clone(),
            vss: opts.vss,
            total_bytes: opts.total_bytes,
            ignore: if kind == PartKind::Volume { opts.ignore.clone() } else { Ignore::new() },
            zeroed_files: if kind == PartKind::Volume { std::sync::Arc::new(opts.excluded_paths.clone()) } else { Default::default() },
            ..Default::default()
        };
        let base = self.base.as_ref().filter(|v| v.block_size == block_size).and_then(|v| {
            v.parts.iter().position(|p| p.same_as(&part)).map(|i| (v.id, i))
        });
        let prev: HashMap<u64, Block> = match base {
            Some((id, i)) => {
                self.any_shared = true;
                a.part_blocks(id, i)?.into_iter().map(|b| (b.offset, b)).collect()
            }
            None => HashMap::new(),
        };
        let mut stats = ImageStats {
            total_bytes: opts.total_bytes,
            excluded_files: opts.excluded_files,
            errors: opts.errors.len() as u64,
            ..Default::default()
        };
        let excluded = merge_ranges(excluded.to_vec());
        let start = self.pos;
        let mut opts = opts.clone();
        opts.block_size = block_size;
        let out = match self.out.take() {
            Some(o) => o,
            None => {
                let mut own = a.single_file()?.try_clone().ctx(&a.path)?;
                own.seek(SeekFrom::Start(start)).ctx(&a.path)?;
                BufWriter::with_capacity(IO_BUF, Sink::File(own))
            }
        };
        let split = matches!(out.get_ref(), Sink::Pieces(_));
        let mut w = Writer::start(out, &a.path, start, self.compression, prev)?;
        scan_blocks(reader, bitmap, &excluded, &opts, &mut stats, progress, &mut |offset, data| {
            w.push(offset, data.to_vec())?;
            Ok(w.written())
        })?;
        let (blocks, new_blocks, mut end, mut out) = w.finish()?;
        for b in &blocks {
            let id = crate::split::id_of(b.pos);
            if id != self.id && id != 0 {
                self.needs.insert(id);
            }
        }
        if !blocks.is_empty() {
            let mut map = Vec::with_capacity(blocks.len() * ENTRY);
            for b in &blocks {
                b.encode(&mut map);
            }
            let map = object::encode(&map, Compression::Fast);
            if split {
                out.write_all(&map).ctx(&a.path)?;
            } else {
                write_at(a.single_file()?, &a.path, end, &map)?;
            }
            part.map_pos = end;
            part.map_len = map.len() as u64;
            end += map.len() as u64;
        }
        part.used_clusters_only = opts.used_clusters_only && bitmap.is_some();
        part.unallocated_bytes = stats.unallocated_bytes;
        part.excluded_bytes = stats.excluded_bytes;
        part.zero_bytes = stats.zero_bytes;
        part.excluded_files = stats.excluded_files;
        part.blocks = blocks.len() as u64;
        part.data_bytes = blocks.iter().map(|b| u64::from(b.length)).sum();
        part.new_blocks = new_blocks;
        part.zeros = std::mem::take(&mut stats.zeros);
        if split {
            self.out = Some(out);
        }
        self.pos = end;
        stats.bytes_stored = end - start;
        self.parts.push(part);
        match self.first.as_mut() {
            None => self.first = Some(opts),
            Some(f) => f.errors.extend(opts.errors),
        }
        Ok(stats)
    }

    /// Bytes this backup has written so far.
    pub fn written(&self) -> u64 {
        self.pos - self.start
    }

    /// Commit the parts added as a new version, with the layouts of
    /// `disks`.
    pub fn finish(self, disks: Vec<DiskInfo>) -> Result<Version> {
        let first = self.first.ok_or_else(|| Error::Invalid("the backup has nothing in it".into()))?;
        let parts = self.parts;
        let sum = |f: fn(&Part) -> u64| parts.iter().map(f).sum::<u64>();
        let primary = parts.iter().position(|p| p.kind == PartKind::Volume).unwrap_or(0);
        let (map_pos, map_len) = if parts.len() == 1 { (parts[0].map_pos, parts[0].map_len) } else { (0, 0) };
        let a = self.archive;
        let mut version = Version {
            id: self.id,
            full: !self.any_shared,
            time: self.time,
            time_ns: self.time_ns,
            host: std::env::var("COMPUTERNAME").unwrap_or_default(),
            vss: parts.iter().filter(|p| p.kind == PartKind::Volume).all(|p| p.vss),
            partition: parts[primary].partition.clone(),
            block_size: first.block_size,
            total_bytes: sum(|p| p.total_bytes),
            used_clusters_only: parts.iter().any(|p| p.used_clusters_only),
            unallocated_bytes: sum(|p| p.unallocated_bytes),
            excluded_bytes: sum(|p| p.excluded_bytes),
            zero_bytes: sum(|p| p.zero_bytes),
            excluded_files: sum(|p| p.excluded_files),
            blocks: sum(|p| p.blocks),
            data_bytes: sum(|p| p.data_bytes),
            new_blocks: sum(|p| p.new_blocks),
            added_bytes: 0,
            // A whole disk starts with its partition table: the rules are
            // the main volume's.
            ignore: if parts[primary].ignore.is_empty() { first.ignore.clone() } else { parts[primary].ignore.clone() },
            errors: first.errors.clone(),
            parts,
            disks,
            needs: self.needs.iter().copied().collect(),
            map_pos,
            map_len,
        };
        version.added_bytes = self.pos - self.start;
        if let Some(mut out) = self.out {
            // Split layout: the version goes at the end of its own file.
            let obj = crate::split::version_object(&version);
            let json_pos = self.pos - crate::split::base(self.id);
            out.write_all(&obj).ctx(&a.path)?;
            let Sink::Pieces(pieces) = out.into_inner().map_err(|e| Error::io(&a.path, e.into_error()))? else {
                unreachable!("a split backup writes pieces")
            };
            debug_assert_eq!(pieces.len(), json_pos + obj.len() as u64);
            let (_, segs) = pieces.commit(self.id, json_pos, obj.len() as u64)?;
            a.split.push(crate::split::Backup { id: self.id, segs, version: version.clone() });
            a.relist();
            return Ok(version);
        }
        let mut catalog = a.catalog.clone();
        catalog.next_id = self.id + 1;
        catalog.versions.push(version.clone());
        a.commit(self.pos, &[], catalog)?;
        Ok(version)
    }
}

struct Work {
    seq: u64,
    offset: u64,
    data: Vec<u8>,
}

enum Packed {
    New { seq: u64, offset: u64, length: u32, hash: [u8; 32], obj: Vec<u8> },
    Same { seq: u64, block: Block },
}

impl Packed {
    fn seq(&self) -> u64 {
        match self {
            Packed::New { seq, .. } | Packed::Same { seq, .. } => *seq,
        }
    }
}

type Written = Result<(Vec<Block>, u64, u64, BufWriter<Sink>)>;

/// Hashes blocks on every core, compresses the ones that changed, and
/// appends them in order.
struct Writer {
    tx: Option<SyncSender<Work>>,
    workers: Vec<std::thread::JoinHandle<()>>,
    io: Option<std::thread::JoinHandle<Written>>,
    written: Arc<AtomicU64>,
    seq: u64,
}

impl Writer {
    fn start(
        out: BufWriter<Sink>,
        path: &Path,
        start: u64,
        compression: Compression,
        prev: HashMap<u64, Block>,
    ) -> Result<Writer> {
        let n = workers();
        let (tx, rx) = sync_channel::<Work>(n * 2);
        let (done_tx, done_rx) = sync_channel::<Packed>(n * 4);
        let rx = Arc::new(Mutex::new(rx));
        let prev = Arc::new(prev);
        let workers = (0..n)
            .map(|_| {
                let rx = Arc::clone(&rx);
                let done_tx = done_tx.clone();
                let prev = Arc::clone(&prev);
                std::thread::spawn(move || pack(&rx, &done_tx, &prev, compression))
            })
            .collect();
        drop(done_tx);
        let written = Arc::new(AtomicU64::new(0));
        let io = {
            let written = Arc::clone(&written);
            let path = path.to_path_buf();
            std::thread::spawn(move || write_in_order(out, &path, start, done_rx, &written))
        };
        Ok(Writer {
            tx: Some(tx),
            workers,
            io: Some(io),
            written,
            seq: 0,
        })
    }

    fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    fn push(&mut self, offset: u64, data: Vec<u8>) -> Result<()> {
        let work = Work { seq: self.seq, offset, data };
        self.seq += 1;
        if self.tx.as_ref().expect("open").send(work).is_err() {
            return Err(match self.stop() {
                Err(e) => e,
                Ok(_) => Error::Invalid("the backup writer stopped".into()),
            });
        }
        Ok(())
    }

    /// Wait for every block: the block map, how many blocks were new, and
    /// where the written data ends. Everything is flushed to the file.
    fn stop(&mut self) -> Written {
        self.tx = None;
        let mut crashed = false;
        for t in self.workers.drain(..) {
            crashed |= t.join().is_err();
        }
        let r = self
            .io
            .take()
            .ok_or_else(|| Error::Invalid("the backup writer already stopped".into()))?
            .join()
            .map_err(|_| Error::Invalid("the backup writer crashed".into()))??;
        if crashed {
            return Err(Error::Invalid("a compression thread crashed".into()));
        }
        Ok(r)
    }

    fn finish(mut self) -> Written {
        self.stop()
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if self.io.is_some() {
            let _ = self.stop();
        }
    }
}

fn pack(rx: &Mutex<Receiver<Work>>, done: &SyncSender<Packed>, prev: &HashMap<u64, Block>, c: Compression) {
    loop {
        let work = rx.lock().expect("backup queue").recv();
        let Ok(w) = work else { break };
        let hash = *blake3::hash(&w.data).as_bytes();
        let packed = match prev.get(&w.offset) {
            Some(b) if b.hash == hash && b.length as usize == w.data.len() => Packed::Same {
                seq: w.seq,
                block: *b,
            },
            _ => Packed::New {
                seq: w.seq,
                offset: w.offset,
                length: w.data.len() as u32,
                hash,
                obj: object::encode(&w.data, c),
            },
        };
        if done.send(packed).is_err() {
            break;
        }
    }
}

fn write_in_order(
    mut out: BufWriter<Sink>,
    path: &Path,
    start: u64,
    rx: Receiver<Packed>,
    written: &AtomicU64,
) -> Written {
    let mut pending: std::collections::BTreeMap<u64, Packed> = Default::default();
    let mut next = 0u64;
    let mut pos = start;
    let mut blocks = Vec::new();
    let mut new_blocks = 0u64;
    for p in rx {
        pending.insert(p.seq(), p);
        while let Some(p) = pending.remove(&next) {
            match p {
                Packed::Same { block, .. } => blocks.push(block),
                Packed::New { offset, length, hash, obj, .. } => {
                    out.write_all(&obj).ctx(path)?;
                    blocks.push(Block {
                        offset,
                        length,
                        stored: obj.len() as u32,
                        pos,
                        hash,
                    });
                    pos += obj.len() as u64;
                    new_blocks += 1;
                    written.store(pos - start, Ordering::Relaxed);
                }
            }
            next += 1;
        }
    }
    if !pending.is_empty() {
        return Err(Error::Invalid("blocks went missing while writing the backup".into()));
    }
    out.flush().ctx(path)?;
    Ok((blocks, new_blocks, pos, out))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn live_differences_are_changes_not_failures() {
        let bad = || CompareReport {
            blocks: 4,
            different: 1,
            problems: vec!["x".into()],
            ..Default::default()
        };
        let mut r = CompareReport::default();
        r.add(bad().as_live("Partition 1"));
        r.add(CompareReport { blocks: 2, ..Default::default() }.as_live("Partition 4"));
        assert!(r.ok());
        assert_eq!((r.blocks, r.changed), (6, 1));
        assert_eq!(r.changed_note(), "1 block changed on Partition 1 (read live, no shadow copy)");
        r.add(bad());
        assert!(!r.ok());
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let d = std::env::temp_dir().join(format!("btu-archive-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            TempDir(d)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const BS: u32 = 64 * 1024;

    fn disk(blocks: u64) -> Vec<u8> {
        let mut d = vec![0u8; (blocks * u64::from(BS)) as usize];
        for (i, b) in d.iter_mut().enumerate() {
            // Every other block stays zero.
            if (i / BS as usize).is_multiple_of(2) {
                *b = (i % 251) as u8;
            }
        }
        d
    }

    fn opts(total: u64) -> ImageOptions {
        ImageOptions {
            partition: PartitionInfo {
                mount: "X:\\".into(),
                size: total,
                ..Default::default()
            },
            total_bytes: total,
            block_size: BS,
            used_clusters_only: false,
            vss: true,
            taken_ns: None,
            ignore: Ignore::new(),
            excluded_files: 0,
            excluded_paths: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn backup(a: &mut Archive, d: &[u8], full: bool) -> (Version, ImageStats) {
        let o = opts(d.len() as u64);
        a.backup(&mut Cursor::new(d), None, &[], &o, Compression::Fast, full, &mut |_| {})
            .unwrap()
    }

    fn read_all(a: &Archive, id: u32) -> Vec<u8> {
        let mut out = Vec::new();
        a.reader(id).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn full_then_incremental_shares_unchanged_blocks() {
        let t = TempDir::new("inc");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d1 = disk(8);
        let (v1, s1) = backup(&mut a, &d1, false);
        assert!(v1.full && v1.id == 1);
        assert_eq!((v1.blocks, v1.new_blocks), (4, 4));
        assert_eq!(s1.blocks_stored, 4);

        let mut d2 = d1.clone();
        d2[10] ^= 0xFF; // block 0 changes
        d2[3 * BS as usize] = 7; // a zero block gains data
        let (v2, _) = backup(&mut a, &d2, false);
        assert!(!v2.full);
        assert_eq!((v2.blocks, v2.new_blocks), (5, 2));
        assert!(v2.added_bytes < v1.added_bytes);

        // Both versions read back exactly, also after reopening.
        drop(a);
        let a = Archive::open(&p).unwrap();
        assert_eq!(a.versions().len(), 2);
        assert_eq!(read_all(&a, 1), d1);
        assert_eq!(read_all(&a, 2), d2);
        assert!(a.verify(true, &mut |_, _| {}).unwrap().ok());
    }

    #[test]
    fn full_writes_every_block_again() {
        let t = TempDir::new("full");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d = disk(6);
        backup(&mut a, &d, false);
        let (v2, _) = backup(&mut a, &d, true);
        assert!(v2.full);
        assert_eq!(v2.new_blocks, v2.blocks);
        let (v3, _) = backup(&mut a, &d, false);
        assert_eq!(v3.new_blocks, 0);
        assert_eq!(read_all(&a, 3), d);
    }

    #[test]
    fn each_volume_keeps_its_rules_and_zeroed_files() {
        let t = TempDir::new("rules");
        let mut a = Archive::open_for_backup(&t.0.join("D.btu")).unwrap();
        let d = disk(2);
        let mut b = a.begin(Compression::Fast, false, None).unwrap();
        // A whole disk: its table area first, then the volumes.
        let mut gap = opts(d.len() as u64);
        gap.ignore.add("ignored-for-gaps").unwrap();
        gap.excluded_paths = vec!["not-a-file".into()];
        b.add(PartKind::Gap, "disk-1", &mut Cursor::new(&d), None, &[], &gap, &mut |_| {}).unwrap();
        let mut c = opts(d.len() as u64);
        c.partition.offset = 1 << 20;
        c.ignore.add("pagefile.sys").unwrap();
        c.excluded_paths = vec!["pagefile.sys".into()];
        b.add(PartKind::Volume, "disk-1", &mut Cursor::new(&d), None, &[], &c, &mut |_| {}).unwrap();
        let mut e = opts(d.len() as u64);
        e.partition.mount = "E:\\".into();
        e.partition.offset = 2 << 20;
        b.add(PartKind::Volume, "disk-1", &mut Cursor::new(&d), None, &[], &e, &mut |_| {}).unwrap();
        let v = b.finish(Vec::new()).unwrap();
        assert!(v.parts[0].ignore.is_empty());
        assert!(v.parts[1].ignore.excluded("pagefile.sys", false, 1));
        assert!(v.parts[2].ignore.is_empty());
        assert_eq!(v.ignore, c.ignore);
        assert!(v.parts[0].zeroed_files.is_empty(), "gaps have no files");
        assert_eq!(*v.parts[1].zeroed_files, ["pagefile.sys"]);
        assert!(v.parts[2].zeroed_files.is_empty());
        drop(a);
        let a = Archive::open(&t.0.join("D.btu")).unwrap();
        assert_eq!(*a.version(v.id).unwrap().parts[1].zeroed_files, ["pagefile.sys"]);
    }

    struct Failing(Cursor<Vec<u8>>, u64);

    impl Read for Failing {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            if self.0.position() >= self.1 {
                return Err(std::io::Error::other("disk went away"));
            }
            self.0.read(b)
        }
    }

    impl Seek for Failing {
        fn seek(&mut self, p: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(p)
        }
    }

    #[test]
    fn interrupted_backup_leaves_earlier_versions_and_is_cut_off() {
        let t = TempDir::new("crash");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d1 = disk(8);
        backup(&mut a, &d1, false);
        let committed = a.file_bytes();

        let mut d2 = d1.clone();
        for b in d2.iter_mut().step_by(97) {
            *b ^= 0x55;
        }
        let o = opts(d2.len() as u64);
        let mut r = Failing(Cursor::new(d2.clone()), 5 * u64::from(BS));
        assert!(a.backup(&mut r, None, &[], &o, Compression::Fast, false, &mut |_| {}).is_err());
        assert!(fs::metadata(&p).unwrap().len() > committed, "data was streamed in");
        drop(a);

        let mut a = Archive::open_for_backup(&p).unwrap();
        assert_eq!(a.versions().len(), 1);
        assert_eq!(read_all(&a, 1), d1);
        let (v, _) = backup(&mut a, &d2, false);
        assert_eq!(v.id, 2);
        assert_eq!(read_all(&a, 2), d2);
        assert_eq!(fs::metadata(&p).unwrap().len(), a.file_bytes());
    }

    #[test]
    fn discard_unfinished_cuts_back_to_the_last_backup() {
        let t = TempDir::new("discard");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d1 = disk(8);
        backup(&mut a, &d1, false);
        let committed = a.file_bytes();
        let mut d2 = d1.clone();
        d2.iter_mut().step_by(97).for_each(|b| *b ^= 0x55);
        let o = opts(d2.len() as u64);
        let mut r = Failing(Cursor::new(d2), 5 * u64::from(BS));
        assert!(a.backup(&mut r, None, &[], &o, Compression::Fast, false, &mut |_| {}).is_err());
        let len = fs::metadata(&p).unwrap().len();
        assert!(len > committed);
        assert_eq!(a.leftover_bytes(), len - committed);
        drop(a);

        assert_eq!(Archive::discard_unfinished(&p).unwrap(), (len - committed, false));
        assert_eq!(fs::metadata(&p).unwrap().len(), committed);
        let a = Archive::open(&p).unwrap();
        assert_eq!(a.versions().len(), 1);
        assert_eq!(read_all(&a, 1), d1);
        assert_eq!(a.leftover_bytes(), 0);
        drop(a);
        // Nothing left to cut: nothing changes.
        assert_eq!(Archive::discard_unfinished(&p).unwrap(), (0, false));
        assert_eq!(fs::metadata(&p).unwrap().len(), committed);
    }

    #[test]
    fn discard_unfinished_deletes_a_file_with_no_backups() {
        let t = TempDir::new("discard-first");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d = disk(8);
        let o = opts(d.len() as u64);
        let mut r = Failing(Cursor::new(d), 5 * u64::from(BS));
        assert!(a.backup(&mut r, None, &[], &o, Compression::Fast, false, &mut |_| {}).is_err());
        let len = fs::metadata(&p).unwrap().len();
        assert!(len > DATA_START);
        // Still open by a backup: refused, untouched.
        assert!(matches!(Archive::discard_unfinished(&p), Err(Error::Invalid(_))));
        drop(a);
        assert_eq!(Archive::discard_unfinished(&p).unwrap(), (len, true));
        assert!(!p.exists());
        // Gone already: nothing to do.
        assert_eq!(Archive::discard_unfinished(&p).unwrap(), (0, false));
        // Created, stopped before its header was written.
        fs::write(&p, b"").unwrap();
        assert_eq!(Archive::discard_unfinished(&p).unwrap(), (0, true));
        assert!(!p.exists());
        // Not a backup file: an error, and kept.
        fs::write(&p, b"something else").unwrap();
        assert!(Archive::discard_unfinished(&p).is_err());
        assert!(p.exists());
    }

    fn changed(d: &[u8], step: usize) -> Vec<u8> {
        let mut d = d.to_vec();
        d.iter_mut().step_by(step).for_each(|b| *b ^= 0x5A);
        d
    }

    /// File names in `dir`, but the lock a writer holds.
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.ends_with(".lock"))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn split_backups_each_get_their_own_files() {
        let t = TempDir::new("split");
        let p = t.0.join("C.btu");
        let d1 = disk(16);
        let d2 = changed(&d1, 200_003);
        let d3 = changed(&d2, 310_007);
        let mut a = Archive::open_for_split_backup(&p, 5_000).unwrap();
        let (v1, _) = backup(&mut a, &d1, false);
        let (v2, _) = backup(&mut a, &d2, false);
        let (v3, _) = backup(&mut a, &d3, false);
        assert_eq!((v1.id, v2.id, v3.id), (1, 2, 3));
        assert!(v1.full && !v2.full && !v3.full);
        assert!(v1.needs.is_empty());
        assert_eq!(v2.needs, vec![1]);
        assert!(v3.needs.contains(&1));
        assert!(a.files_of(1).len() > 1, "split into pieces: {:?}", names(&t.0));
        drop(a);

        let files = names(&t.0);
        assert!(!p.exists(), "no single file");
        assert!(!t.0.join("C.btu.lock").exists(), "the lock goes with the writer");
        assert!(files.iter().all(|n| !n.ends_with(".partial") && !n.ends_with(".lock")), "{files:?}");
        assert!(files.iter().any(|n| n.starts_with("C-00001-") && n.ends_with("-full.btu")));
        assert!(files.iter().any(|n| n.starts_with("C-00002-") && n.ends_with("-incr.btu")));

        // Opened by where the single file would be, or by any backup's file.
        let first = t.0.join(files.iter().find(|n| n.starts_with("C-00003-")).unwrap());
        for open_by in [&p, &first] {
            let a = Archive::open(open_by).unwrap();
            assert_eq!(a.path(), p.as_path());
            assert_eq!(a.versions().len(), 3);
            assert_eq!(read_all(&a, 1), d1);
            assert_eq!(read_all(&a, 2), d2);
            assert_eq!(read_all(&a, 3), d3);
            let r = a.verify(true, &mut |_, _| {}).unwrap();
            assert!(r.ok(), "{:?}", r.problems);
            assert!(a.reread_version(3, true, &mut |_, _| {}).unwrap().ok());
        }
    }

    #[test]
    fn a_stopped_split_backup_leaves_nothing() {
        let t = TempDir::new("split-stop");
        let p = t.0.join("C.btu");
        let d1 = disk(16);
        let mut a = Archive::open_for_split_backup(&p, 0).unwrap();
        backup(&mut a, &d1, false);
        let before = names(&t.0);
        let d2 = changed(&d1, 170_001);
        let o = opts(d2.len() as u64);
        let mut r = Failing(Cursor::new(d2.clone()), 9 * u64::from(BS));
        assert!(a.backup(&mut r, None, &[], &o, Compression::Fast, true, &mut |_| {}).is_err());
        assert_eq!(a.versions().len(), 1);
        assert_eq!(a.leftover_bytes(), 0);
        drop(a);
        assert_eq!(names(&t.0), before);

        // Killed: what it left is found, reported and removed.
        let stray = t.0.join("C-00002-20261205-120000-incr.btu.partial");
        fs::write(&stray, vec![1u8; 5000]).unwrap();
        let orphan = t.0.join("C-00009-20261205-120000-incr.btu.002");
        fs::write(&orphan, vec![1u8; 700]).unwrap();
        let mut a = Archive::open_for_split_backup(&p, 0).unwrap();
        assert_eq!(a.leftover_bytes(), 5700);
        // Another backup is writing: refused.
        assert!(matches!(Archive::discard_unfinished(&p), Err(Error::Invalid(_))));
        backup(&mut a, &d2, false);
        assert!(!stray.exists() && !orphan.exists());
        drop(a);
        fs::write(&stray, vec![1u8; 5000]).unwrap();
        assert_eq!(Archive::discard_unfinished(&p).unwrap(), (5000, false));
        assert!(!stray.exists());
        let a = Archive::open(&p).unwrap();
        assert_eq!(read_all(&a, 2), d2);
    }

    #[test]
    fn split_retention_drops_whole_chains() {
        let t = TempDir::new("split-keep");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_split_backup(&p, 0).unwrap();
        let mut d = disk(16);
        // Full, incr, incr, full, incr.
        for (i, full) in [true, false, false, true, false].into_iter().enumerate() {
            d = changed(&d, 150_001 + i * 9973);
            backup(&mut a, &d, full);
        }
        assert_eq!(a.versions().iter().map(|v| v.full).collect::<Vec<_>>(), [true, false, false, true, false]);
        // A version another needs can't go alone.
        assert!(matches!(a.forget(&[4]), Err(Error::Invalid(_))));
        assert_eq!(a.versions().len(), 5);

        let keep_last = |n| crate::forget::Policy { last: n, ..Default::default() };
        // Keeping the newest keeps the full it needs; the older chain goes.
        assert_eq!(a.apply_retention(&keep_last(1)).unwrap(), 3);
        assert_eq!(a.versions().iter().map(|v| v.id).collect::<Vec<_>>(), [4, 5]);
        assert!(names(&t.0).iter().all(|n| !n.starts_with("C-00001") && !n.starts_with("C-00002") && !n.starts_with("C-00003")));
        drop(a);
        let a = Archive::open(&p).unwrap();
        assert_eq!(read_all(&a, 5), d);
        assert!(a.verify(true, &mut |_, _| {}).unwrap().ok());
    }

    #[test]
    fn a_missing_file_breaks_only_what_needs_it() {
        let t = TempDir::new("split-missing");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_split_backup(&p, 0).unwrap();
        let d1 = disk(16);
        let d2 = changed(&d1, 250_001);
        backup(&mut a, &d1, false);
        backup(&mut a, &d2, false);
        backup(&mut a, &d2, true);
        drop(a);
        let one = a_file(&t.0, "C-00001-");
        fs::remove_file(&one).unwrap();
        let mut a = Archive::open_for_split_backup(&p, 0).unwrap();
        assert_eq!(a.versions().iter().map(|v| v.id).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(a.missing_needs(a.version(2).unwrap()), vec![1]);
        assert_eq!(read_all(&a, 3), d2);
        let r = a.verify(false, &mut |_, _| {}).unwrap();
        assert!(!r.ok() && r.problems[0].contains("backup 1"), "{:?}", r.problems);
        assert!(a.reader(2).is_err());
        // The latest is fine: the next can be incremental on it.
        assert!(a.can_add_incremental());
        let (v4, _) = backup(&mut a, &d1, false);
        assert_eq!(v4.needs, vec![3]);
    }

    fn a_file(dir: &Path, prefix: &str) -> PathBuf {
        dir.join(names(dir).into_iter().find(|n| n.starts_with(prefix)).unwrap())
    }

    #[test]
    fn a_job_moving_to_split_keeps_its_single_file_backups() {
        let t = TempDir::new("split-mixed");
        let p = t.0.join("C.btu");
        let d1 = disk(16);
        let d2 = changed(&d1, 180_001);
        let mut a = Archive::open_for_backup(&p).unwrap();
        backup(&mut a, &d1, false);
        backup(&mut a, &d1, false);
        drop(a);

        let mut a = Archive::open_for_split_backup(&p, 0).unwrap();
        assert!(!a.can_add_incremental(), "the first split backup is full");
        let (v3, _) = backup(&mut a, &d2, false);
        assert_eq!(v3.id, 3);
        assert!(v3.full && v3.needs.is_empty());
        assert_eq!(a.versions().len(), 3);
        assert!(!a.is_split(1) && a.is_split(3));
        assert_eq!(read_all(&a, 1), d1);
        assert_eq!(read_all(&a, 3), d2);
        let (v4, _) = backup(&mut a, &d2, false);
        assert_eq!(v4.needs, vec![3]);
        // Retention takes the single file's backups too, and then the file.
        assert_eq!(a.apply_retention(&crate::forget::Policy { last: 2, ..Default::default() }).unwrap(), 2);
        assert!(!p.exists());
        drop(a);
        let a = Archive::open(&p).unwrap();
        assert_eq!(a.versions().iter().map(|v| v.id).collect::<Vec<_>>(), [3, 4]);
        assert!(a.verify(true, &mut |_, _| {}).unwrap().ok());

        // And back to the single file: numbers keep going.
        let mut a = Archive::open_for_backup(&p).unwrap();
        let (v5, _) = backup(&mut a, &d1, false);
        assert_eq!(v5.id, 5);
        assert!(v5.full, "nothing in the single file to share with");
        assert_eq!(read_all(&a, 4), d2);
        assert_eq!(read_all(&a, 5), d1);
    }

    #[test]
    fn a_stopped_single_file_backup_in_a_split_job_is_removed() {
        let t = TempDir::new("split-stale");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d = disk(16);
        let o = opts(d.len() as u64);
        let mut r = Failing(Cursor::new(d.clone()), 5 * u64::from(BS));
        assert!(a.backup(&mut r, None, &[], &o, Compression::Fast, false, &mut |_| {}).is_err());
        drop(a);
        let len = fs::metadata(&p).unwrap().len();
        let mut a = Archive::open_for_split_backup(&p, 0).unwrap();
        assert_eq!(a.leftover_bytes(), len);
        backup(&mut a, &d, false);
        assert!(!p.exists());
        assert_eq!(a.versions().len(), 1);
    }

    #[test]
    fn unreadable_newest_catalog_falls_back_and_keeps_the_bytes() {
        let t = TempDir::new("fallback");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d1 = disk(8);
        let mut d2 = d1.clone();
        d2[10] ^= 0xFF;
        backup(&mut a, &d1, false);
        backup(&mut a, &d2, false);
        let h = a.header;
        drop(a);

        // A drive that lost the newest catalog but kept the header naming it.
        let f = OpenOptions::new().write(true).open(&p).unwrap();
        write_at(&f, &p, h.catalog_pos, &vec![0xAA; h.catalog_len as usize]).unwrap();
        drop(f);
        let len = fs::metadata(&p).unwrap().len();

        let a = Archive::open(&p).unwrap();
        assert_eq!(a.versions().len(), 1);
        assert_eq!(read_all(&a, 1), d1);
        drop(a);

        // The next backup appends after the unreadable bytes, not over them.
        let mut a = Archive::open_for_backup(&p).unwrap();
        let (v, _) = backup(&mut a, &d2, false);
        assert_eq!(v.id, 2);
        assert!(a.header.catalog_pos > len);
        assert_eq!(&fs::read(&p).unwrap()[h.catalog_pos as usize..][..4], &[0xAA; 4]);
        assert_eq!(fs::metadata(&p).unwrap().len(), a.file_bytes());
        drop(a);
        let a = Archive::open(&p).unwrap();
        assert_eq!(a.versions().len(), 2);
        assert_eq!(read_all(&a, 1), d1);
        assert_eq!(read_all(&a, 2), d2);
        assert!(a.verify(true, &mut |_, _| {}).unwrap().ok());
    }

    #[test]
    fn forget_and_compact_free_space() {
        let t = TempDir::new("compact");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let d1 = disk(8);
        let mut d2 = d1.clone();
        d2.iter_mut().for_each(|b| *b = b.wrapping_add(1));
        backup(&mut a, &d1, false);
        backup(&mut a, &d2, false);
        assert_eq!(a.forget(&[1]).unwrap(), 1);
        assert_eq!(a.versions().len(), 1);
        assert!(a.unused_bytes().unwrap() > 0);
        let before = a.file_bytes();
        let freed = a.compact(&mut |_, _| {}).unwrap();
        assert!(freed > 0 && a.file_bytes() < before);
        assert_eq!(fs::metadata(&p).unwrap().len(), a.file_bytes());
        assert_eq!(a.unused_bytes().unwrap(), 0);
        assert_eq!(read_all(&a, 2), d2);
        // Still appendable after the swap.
        let (v, _) = backup(&mut a, &d2, false);
        assert_eq!((v.id, v.new_blocks), (3, 0));
        assert!(!p.with_extension("btu-compacting").exists());
    }

    #[test]
    fn verify_finds_damage_and_one_writer_at_a_time() {
        let t = TempDir::new("verify");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        backup(&mut a, &disk(4), false);
        assert!(matches!(Archive::open_for_backup(&p), Err(Error::Invalid(_))));
        let reading = Archive::open(&p).unwrap();
        assert_eq!(reading.versions().len(), 1);
        drop(a);
        drop(reading);

        let mut raw = fs::read(&p).unwrap();
        raw[DATA_START as usize + 50] ^= 0xFF;
        fs::write(&p, &raw).unwrap();
        let a = Archive::open(&p).unwrap();
        assert!(a.verify(false, &mut |_, _| {}).unwrap().ok());
        let r = a.verify(true, &mut |_, _| {}).unwrap();
        assert_eq!(r.damaged, 1);
        let mut out = Vec::new();
        assert!(a.reader(1).unwrap().read_to_end(&mut out).is_err());
    }

    #[test]
    fn compare_finds_what_differs_from_the_source() {
        let t = TempDir::new("compare");
        let p = t.0.join("C.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let mut d1 = disk(8);
        // One block of zeroes: not stored, and must still be zero.
        let bs = BS as usize;
        d1[2 * bs..3 * bs].fill(0);
        backup(&mut a, &d1, false);
        let mut d2 = d1.clone();
        d2[5] ^= 1;
        let (v2, _) = backup(&mut a, &d2, false);
        let o = opts(d2.len() as u64);

        let same = a.compare_part(v2.id, 0, &mut Cursor::new(&d2), None, &[], &o, &mut |_, _| {}).unwrap();
        assert!(same.ok(), "{:?}", same.problems);
        assert_eq!(same.blocks, 3);

        let mut changed = d2.clone();
        changed[bs + 7] ^= 1;
        changed[2 * bs] = 9;
        let r = a.compare_part(v2.id, 0, &mut Cursor::new(&changed), None, &[], &o, &mut |_, _| {}).unwrap();
        assert_eq!(r.different, 2, "{:?}", r.problems);

        let mut zeroed = d2.clone();
        zeroed[3 * bs..].fill(0);
        let r = a.compare_part(v2.id, 0, &mut Cursor::new(&zeroed), None, &[], &o, &mut |_, _| {}).unwrap();
        assert_eq!(r.different, 2, "{:?}", r.problems);

        // Every block version 2 needs, including the ones it shares.
        let rr = a.reread_version(v2.id, false, &mut |_, _| {}).unwrap();
        assert!(rr.ok(), "{:?}", rr.problems);
        assert_eq!(rr.blocks, 3);
        // Only what version 2 wrote: the one block that changed.
        let rr = a.reread_version(v2.id, true, &mut |_, _| {}).unwrap();
        assert!(rr.ok(), "{:?}", rr.problems);
        assert_eq!(rr.blocks, 1);
        let full = a.reread_version(1, true, &mut |_, _| {}).unwrap();
        assert_eq!(full.blocks, 3);

        // Damage a block version 2 shares: a whole re-read and a full
        // verify see it, a re-read of what version 2 wrote does not.
        let b = a.blocks(v2.id).unwrap()[2];
        drop(a);
        let f = OpenOptions::new().write(true).open(&p).unwrap();
        f.seek_write(&[0xAA; 4], b.pos + u64::from(b.stored) / 2).unwrap();
        drop(f);
        let a = Archive::open(&p).unwrap();
        let rr = a.reread_version(v2.id, false, &mut |_, _| {}).unwrap();
        assert_eq!(rr.different, 1, "{:?}", rr.problems);
        assert!(a.reread_version(v2.id, true, &mut |_, _| {}).unwrap().ok());
        let vr = a.verify(true, &mut |_, _| {}).unwrap();
        assert_eq!(vr.damaged, 1, "{:?}", vr.problems);
    }
}
