//! Raw sector/cluster-level partition imaging and restore.
//!
//! Reads a frozen Volume Shadow Copy device (`\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN`)
//! in fixed-size blocks (1 MiB), skips unallocated clusters via
//! `FSCTL_GET_VOLUME_BITMAP` (unless all sectors are requested), zeroes out
//! clusters belonging to excluded files/folders via `FSCTL_GET_RETRIEVAL_POINTERS`,
//! elides all-zero blocks, and writes the non-zero blocks, compressed, into one
//! image file per run (see [`crate::container`]) in the repository's `images/`
//! folder. The repository's snapshot records which file it is. Images made by
//! earlier versions, stored as chunks, still restore.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, ERROR_MORE_DATA, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING, GetFileInformationByHandle, FILE_FLAG_SEQUENTIAL_SCAN, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_ALLOW_EXTENDED_DASD_IO, FSCTL_DISMOUNT_VOLUME, FSCTL_GET_RETRIEVAL_POINTER_BASE,
    FSCTL_GET_RETRIEVAL_POINTERS, FSCTL_GET_VOLUME_BITMAP, FSCTL_LOCK_VOLUME, FSCTL_UNLOCK_VOLUME,
    GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO, RETRIEVAL_POINTER_BASE,
    RETRIEVAL_POINTERS_BUFFER, STARTING_LCN_INPUT_BUFFER, STARTING_VCN_INPUT_BUFFER,
    VOLUME_BITMAP_BUFFER,
};

use crate::container::{ContainerReader, ContainerWriter};
use crate::error::{Error, IoCtx, Result};
use crate::ignore::Ignore;
use crate::protect::Protect;
use crate::archive::Uncached;
use crate::readback::{WriteLog, read_uncached};
use crate::repo::{Repo, now_ns, now_secs};
use crate::snapshot::{ImageBlock, PartitionImage, PartitionInfo, Snapshot};

/// Default raw image block size: 1 MiB (sector-aligned for both 512B and 4KiB).
pub const DEFAULT_BLOCK_SIZE: u32 = 1 << 20;

/// Never zero the first 1 MiB of a volume (boot sector, VBR, early metadata).
const SAFE_EXCLUSION_FLOOR: u64 = 1 << 20;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Allocation bitmap of a volume's clusters (1 bit per cluster, LSB-first).
#[derive(Debug, Clone)]
pub struct ClusterBitmap {
    /// Total number of clusters covered by `bits`.
    pub total_clusters: u64,
    /// Bytes per cluster.
    pub cluster_size: u64,
    /// Byte offset where LCN 0 starts (0 on NTFS; `FileAreaOffset * sector_size` on FAT/exFAT).
    pub file_area_offset: u64,
    /// Packed bitset: bit `(c & 7)` of `bits[c >> 3]` is 1 if cluster `c` is allocated.
    pub bits: Vec<u8>,
}

impl ClusterBitmap {
    /// Is cluster `c` allocated? Clusters past the bitmap are treated as allocated
    /// (safe fallback so trailing metadata/backup boot sectors are never dropped).
    pub fn is_allocated(&self, cluster: u64) -> bool {
        if cluster >= self.total_clusters {
            return true;
        }
        let idx = (cluster / 8) as usize;
        let bit = (cluster % 8) as u8;
        self.bits.get(idx).is_none_or(|&b| (b & (1 << bit)) != 0)
    }

    /// Does `[offset, offset + len)` overlap any allocated cluster or pre-file-area metadata?
    pub fn any_allocated(&self, offset: u64, len: u64) -> bool {
        if len == 0 || self.cluster_size == 0 {
            return true;
        }
        // Bytes before the file area (e.g. FAT tables / boot sectors) are always kept.
        if offset < self.file_area_offset {
            return true;
        }
        let start = (offset - self.file_area_offset) / self.cluster_size;
        let end = (offset + len - 1 - self.file_area_offset) / self.cluster_size;
        for c in start..=end {
            if self.is_allocated(c) {
                return true;
            }
        }
        false
    }

    /// Zero out unallocated cluster byte ranges inside `buf` (which covers `[offset, offset + buf.len())`).
    /// Returns how many bytes were zeroed.
    pub fn zero_unallocated(&self, offset: u64, buf: &mut [u8]) -> u64 {
        if buf.is_empty() || self.cluster_size == 0 {
            return 0;
        }
        let end_byte = offset + buf.len() as u64;
        if end_byte <= self.file_area_offset {
            return 0;
        }
        let scan_start = offset.max(self.file_area_offset);
        let first_c = (scan_start - self.file_area_offset) / self.cluster_size;
        let last_c = (end_byte - 1 - self.file_area_offset) / self.cluster_size;
        let mut zeroed = 0u64;
        for c in first_c..=last_c {
            if !self.is_allocated(c) {
                let c_start = self.file_area_offset + c * self.cluster_size;
                let c_end = c_start + self.cluster_size;
                let s = c_start.max(offset);
                let e = c_end.min(end_byte);
                if e > s {
                    let lo = (s - offset) as usize;
                    let hi = (e - offset) as usize;
                    buf[lo..hi].fill(0);
                    zeroed += e - s;
                }
            }
        }
        zeroed
    }

    /// Bytes of `[start, end)` in allocated clusters or before the file area.
    pub fn allocated_bytes(&self, start: u64, end: u64) -> u64 {
        if end <= start {
            return 0;
        }
        if self.cluster_size == 0 {
            return end - start;
        }
        let fao = self.file_area_offset;
        let cs = self.cluster_size;
        let mut n = 0;
        let mut s = start;
        if s < fao {
            let e = end.min(fao);
            n += e - s;
            s = e;
        }
        if s >= end {
            return n;
        }
        let first = (s - fao) / cs;
        let last = (end - 1 - fao) / cs;
        n += self.count_allocated(first, last + 1) * cs;
        // Take off the parts of the end clusters outside the range.
        let head = s - (fao + first * cs);
        if head > 0 && self.is_allocated(first) {
            n -= head;
        }
        let tail = fao + (last + 1) * cs - end;
        if tail > 0 && self.is_allocated(last) {
            n -= tail;
        }
        n
    }

    /// Allocated clusters in `[a, b)`.
    fn count_allocated(&self, a: u64, b: u64) -> u64 {
        let in_map = b.min(self.total_clusters);
        // Clusters past the bitmap count as allocated.
        let mut n = b.saturating_sub(self.total_clusters.max(a));
        let mut c = a;
        while c < in_map && !c.is_multiple_of(8) {
            n += self.is_allocated(c) as u64;
            c += 1;
        }
        while c + 8 <= in_map {
            n += self.bits.get((c / 8) as usize).map_or(8, |b| b.count_ones() as u64);
            c += 8;
        }
        while c < in_map {
            n += self.is_allocated(c) as u64;
            c += 1;
        }
        n
    }
}

/// Bytes of `[start, end)` an image keeps: allocated (per `bitmap`, or all
/// without one) and outside `excluded` (merged, see [`merge_ranges`]).
pub fn kept_bytes(bitmap: Option<&ClusterBitmap>, excluded: &[(u64, u64)], start: u64, end: u64) -> u64 {
    let alloc = |s: u64, e: u64| bitmap.map_or(e.saturating_sub(s), |bm| bm.allocated_bytes(s, e));
    let mut n = alloc(start, end);
    let i = excluded.partition_point(|&(_, re)| re <= start);
    for &(rs, re) in &excluded[i..] {
        if rs >= end {
            break;
        }
        n -= alloc(rs.max(start), re.min(end));
    }
    n
}

/// Bytes of `[start, end)` inside `excluded` (merged).
fn excluded_overlap(excluded: &[(u64, u64)], start: u64, end: u64) -> u64 {
    let i = excluded.partition_point(|&(_, re)| re <= start);
    excluded[i..]
        .iter()
        .take_while(|&&(rs, _)| rs < end)
        .map(|&(rs, re)| re.min(end).saturating_sub(rs.max(start)))
        .sum()
}

/// Statistics from a raw partition image backup.
#[derive(Debug, Default, Clone)]
pub struct ImageStats {
    pub total_bytes: u64,
    pub bytes_read: u64,
    pub blocks_stored: u64,
    /// Size of the image file (so far, while it is being written).
    pub bytes_stored: u64,
    pub unallocated_bytes: u64,
    pub excluded_bytes: u64,
    pub zero_bytes: u64,
    pub excluded_files: u64,
    pub errors: u64,
    pub stray_temp_files: usize,
    /// Merged ranges that held data (or excluded files) and were not
    /// stored because they read as zeroes.
    pub zeros: Vec<(u64, u64)>,
}

fn push_range(v: &mut Vec<(u64, u64)>, start: u64, end: u64) {
    match v.last_mut() {
        Some(last) if last.1 == start => last.1 = end,
        _ => v.push((start, end)),
    }
}

pub struct ImageProgress<'a> {
    pub offset: u64,
    pub total: u64,
    /// Data to back up handled so far: allocated, not excluded.
    pub done: u64,
    /// All the data to back up: `total` less free space and exclusions.
    pub data_total: u64,
    pub stats: &'a ImageStats,
}

/// Parameters for [`image_reader`].
#[derive(Debug, Clone)]
pub struct ImageOptions {
    pub partition: PartitionInfo,
    pub total_bytes: u64,
    pub block_size: u32,
    pub used_clusters_only: bool,
    pub vss: bool,
    pub taken_ns: Option<u64>,
    pub ignore: Ignore,
    pub excluded_files: u64,
    /// The excluded files whose data was zeroed (`/` between names), so a
    /// restore can delete them.
    pub excluded_paths: Vec<String>,
    pub errors: Vec<String>,
}

/// Merge overlapping or adjacent half-open byte intervals `[start, end)`.
pub fn merge_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.retain(|(s, e)| e > s);
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_by_key(|&(s, e)| (s, e));
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = out.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        out.push((s, e));
    }
    out
}

/// Zero out any portions of `buf` (representing `[offset, offset + buf.len())`)
/// that overlap `excluded` (sorted, non-overlapping byte intervals).
/// Returns how many bytes were zeroed.
pub fn zero_excluded_ranges(offset: u64, buf: &mut [u8], excluded: &[(u64, u64)]) -> u64 {
    if excluded.is_empty() || buf.is_empty() {
        return 0;
    }
    let end = offset + buf.len() as u64;
    // Binary search for the first range whose end > offset.
    let i = excluded.partition_point(|&(_, re)| re <= offset);
    let mut zeroed = 0u64;
    for &(rs, re) in &excluded[i..] {
        if rs >= end {
            break;
        }
        let s = rs.max(offset);
        let e = re.min(end);
        if e > s {
            let lo = (s - offset) as usize;
            let hi = (e - offset) as usize;
            buf[lo..hi].fill(0);
            zeroed += e - s;
        }
    }
    zeroed
}

/// Image a partition from any `Read + Seek` stream into `repo` as a snapshot.
///
/// Works on both real Windows VSS volume handles and synthetic files in tests.
pub fn image_reader<R: Read + Seek>(
    repo: &mut Repo,
    reader: &mut R,
    bitmap: Option<&ClusterBitmap>,
    excluded_ranges: &[(u64, u64)],
    opts: &ImageOptions,
    progress: &mut dyn FnMut(&ImageProgress),
) -> Result<(String, Snapshot, ImageStats)> {
    let _lock = repo.lock("partition-image")?;
    let mut stats = ImageStats {
        total_bytes: opts.total_bytes,
        excluded_files: opts.excluded_files,
        errors: opts.errors.len() as u64,
        stray_temp_files: repo.remove_stray_temp_files()?,
        ..Default::default()
    };

    match run_image(repo, reader, bitmap, excluded_ranges, opts, &mut stats, progress) {
        Ok((id, snap)) => {
            repo.log(&image_summary(&id, &snap, &stats));
            Ok((id, snap, stats))
        }
        Err(e) => {
            repo.log(&format!("partition image of {} FAILED: {e}", opts.partition.mount));
            Err(e)
        }
    }
}

fn run_image<R: Read + Seek>(
    repo: &mut Repo,
    reader: &mut R,
    bitmap: Option<&ClusterBitmap>,
    excluded_ranges: &[(u64, u64)],
    opts: &ImageOptions,
    stats: &mut ImageStats,
    progress: &mut dyn FnMut(&ImageProgress),
) -> Result<(String, Snapshot)> {
    let block_size = opts.block_size.max(4096) as u64;
    let total = opts.total_bytes;
    let excluded = merge_ranges(excluded_ranges.to_vec());
    let (time, time_ns) = match opts.taken_ns {
        Some(ns) => (ns / 1_000_000_000, ns),
        None => (now_secs(), now_ns()),
    };

    let dir = repo.images_dir();
    fs::create_dir_all(&dir).ctx(&dir)?;
    let name = image_file_name(repo, &opts.partition.mount, time)?;
    let path = repo.image_path(&name)?;
    let mut out = ContainerWriter::create(&path, repo.config.compression, block_size as u32, total)?;

    scan_blocks(reader, bitmap, &excluded, opts, stats, progress, &mut |offset, data| {
        out.push(offset, data.to_vec())?;
        Ok(out.written())
    })?;

    let image = PartitionImage {
        block_size: block_size as u32,
        total_bytes: total,
        used_clusters_only: opts.used_clusters_only && bitmap.is_some(),
        unallocated_bytes: stats.unallocated_bytes,
        excluded_bytes: stats.excluded_bytes,
        zero_bytes: stats.zero_bytes,
        excluded_files: stats.excluded_files,
        blocks: Vec::new(),
        container: name,
        stored_blocks: stats.blocks_stored,
        stored_bytes: 0,
    };
    let mut snap = Snapshot {
        time,
        time_ns,
        host: std::env::var("COMPUTERNAME").unwrap_or_default(),
        source: opts.partition.mount.clone(),
        vss: opts.vss,
        partition: Some(opts.partition.clone()),
        image: Some(image),
        files: 0,
        dirs: 0,
        bytes: total,
        excluded: stats.excluded_files,
        ignore: opts.ignore.clone(),
        errors: opts.errors.clone(),
        restored: Vec::new(),
        entries: Vec::new(),
    };
    // The file carries its own description, so it can be restored alone.
    let meta = serde_json::to_vec(&snap).expect("snapshot serializes");
    let size = out.finish(&meta)?;
    stats.bytes_stored = size;
    if let Some(img) = snap.image.as_mut() {
        img.stored_bytes = size;
    }
    match repo.save_snapshot(&snap) {
        Ok(id) => Ok((id, snap)),
        Err(e) => {
            let _ = fs::remove_file(&path);
            Err(e)
        }
    }
}

/// `C-20261129-153012.btuimg`: the drive and when the image was taken.
fn image_file_name(repo: &Repo, mount: &str, time: u64) -> Result<String> {
    let mut chars = mount.chars();
    let drive = match (chars.next(), chars.next()) {
        (Some(c), Some(':')) if c.is_ascii_alphabetic() => c.to_ascii_uppercase().to_string(),
        _ => "volume".to_string(),
    };
    let stamp = match crate::time::Local::of(time) {
        Some(l) => format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            l.year, l.month, l.day, l.hour, l.minute, l.second
        ),
        None => time.to_string(),
    };
    let ext = crate::container::EXTENSION;
    for n in 1..1000 {
        let name = if n == 1 {
            format!("{drive}-{stamp}.{ext}")
        } else {
            format!("{drive}-{stamp}-{n}.{ext}")
        };
        let p = repo.image_path(&name)?;
        if !p.exists() && !p.with_extension("tmp").exists() {
            return Ok(name);
        }
    }
    Err(Error::Invalid("could not choose a file name for the image".into()))
}

/// The stored blocks of an image snapshot, wherever they are kept.
pub struct ImageData<'a> {
    repo: &'a Repo,
    src: ImageSrc<'a>,
    total_bytes: u64,
    block_size: u32,
}

enum ImageSrc<'a> {
    Chunks(&'a [ImageBlock]),
    Container(ContainerReader),
}

impl<'a> ImageData<'a> {
    pub fn open(repo: &'a Repo, snap: &'a Snapshot) -> Result<ImageData<'a>> {
        let img = snap
            .image
            .as_ref()
            .ok_or_else(|| Error::Invalid("this snapshot is not a raw partition image".into()))?;
        let src = if img.container.is_empty() {
            ImageSrc::Chunks(&img.blocks)
        } else {
            let r = ContainerReader::open(&repo.image_path(&img.container)?)?;
            if r.total_bytes != img.total_bytes || r.index.len() as u64 != img.stored_blocks {
                return Err(Error::Corrupt(format!(
                    "{}: does not match its snapshot",
                    r.path().display()
                )));
            }
            ImageSrc::Container(r)
        };
        Ok(ImageData {
            repo,
            src,
            total_bytes: img.total_bytes,
            block_size: img.block_size,
        })
    }
}

impl BlockSource for ImageData<'_> {
    fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn len(&self) -> usize {
        match &self.src {
            ImageSrc::Chunks(b) => b.len(),
            ImageSrc::Container(r) => r.index.len(),
        }
    }


    /// Partition offset and length of block `i`.
    fn block(&self, i: usize) -> (u64, u32) {
        match &self.src {
            ImageSrc::Chunks(b) => (b[i].offset, b[i].length),
            ImageSrc::Container(r) => (r.index[i].offset, r.index[i].length),
        }
    }

    /// Read block `i`, checking its length and hash.
    fn read(&mut self, i: usize) -> Result<Vec<u8>> {
        match &mut self.src {
            ImageSrc::Chunks(b) => {
                let b = &b[i];
                let data = self.repo.get_chunk(&b.chunk)?;
                if data.len() as u32 != b.length {
                    return Err(Error::Corrupt(format!(
                        "image block at offset {:#x}: decoded {} bytes, expected {}",
                        b.offset,
                        data.len(),
                        b.length
                    )));
                }
                Ok(data)
            }
            ImageSrc::Container(r) => r.read_block(i),
        }
    }

    fn fetch(&mut self, i: usize) -> Result<crate::pipeline::Fetched> {
        match &mut self.src {
            ImageSrc::Chunks(_) => self.read(i).map(crate::pipeline::Fetched::ready),
            ImageSrc::Container(r) => r.stored(i).map(crate::pipeline::Fetched::stored),
        }
    }
}

/// Read the partition block by block: skip unallocated blocks, zero free
/// clusters and excluded ranges, skip blocks that end up all zero, and hand
/// every other block to `store`, which returns the bytes written so far.
/// `excluded` must be merged (see [`merge_ranges`]).
pub(crate) fn scan_blocks<R: Read + Seek>(
    reader: &mut R,
    bitmap: Option<&ClusterBitmap>,
    excluded: &[(u64, u64)],
    opts: &ImageOptions,
    stats: &mut ImageStats,
    progress: &mut dyn FnMut(&ImageProgress),
    store: &mut dyn FnMut(u64, &[u8]) -> Result<u64>,
) -> Result<()> {
    let block_size = opts.block_size.max(4096) as u64;
    let total = opts.total_bytes;
    let mut need_seek = true;
    let mut offset = 0u64;
    let mut buf = vec![0u8; block_size as usize];
    let bitmap = bitmap.filter(|_| opts.used_clusters_only);
    let data_total = kept_bytes(bitmap, excluded, 0, total);
    let mut done = 0u64;

    while offset < total {
        let len = (total - offset).min(block_size) as usize;
        let end = offset + len as u64;
        let kept = kept_bytes(bitmap, excluded, offset, end);

        // Nothing to keep (free space, excluded files): not read at all.
        if kept == 0 {
            let alloc = bitmap.map_or(len as u64, |bm| bm.allocated_bytes(offset, end));
            stats.unallocated_bytes += len as u64 - alloc;
            if alloc > 0 {
                stats.excluded_bytes += excluded_overlap(excluded, offset, end);
                push_range(&mut stats.zeros, offset, end);
            }
            need_seek = true;
            offset = end;
            progress(&ImageProgress { offset, total, done, data_total, stats });
            continue;
        }

        if need_seek {
            reader
                .seek(SeekFrom::Start(offset))
                .map_err(|e| Error::io(Path::new(&opts.partition.mount), e))?;
            need_seek = false;
        }

        let slice = &mut buf[..len];
        read_full(reader, slice).map_err(|e| Error::io(Path::new(&opts.partition.mount), e))?;
        stats.bytes_read += len as u64;

        if let Some(bm) = bitmap {
            stats.unallocated_bytes += bm.zero_unallocated(offset, slice);
        }

        if !excluded.is_empty() {
            stats.excluded_bytes += zero_excluded_ranges(offset, slice, excluded);
        }

        if is_all_zero(slice) {
            stats.zero_bytes += len as u64;
            push_range(&mut stats.zeros, offset, end);
        } else {
            stats.bytes_stored = store(offset, slice)?;
            stats.blocks_stored += 1;
        }

        offset = end;
        done += kept;
        progress(&ImageProgress { offset, total, done, data_total, stats });
    }
    Ok(())
}

fn read_full<R: Read>(r: &mut R, mut buf: &mut [u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        match r.read(buf) {
            Ok(0) => {
                // Unexpected early EOF on a partition device: pad remaining with zero only if
                // truly at end; otherwise signal EOF.
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected end of volume while reading partition",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn is_all_zero(buf: &[u8]) -> bool {
    // Check 8 bytes at a time for speed on 1 MiB blocks.
    let (head, mid, tail) = unsafe { buf.align_to::<u64>() };
    head.iter().all(|&b| b == 0) && mid.iter().all(|&w| w == 0) && tail.iter().all(|&b| b == 0)
}

fn image_summary(id: &str, snap: &Snapshot, s: &ImageStats) -> String {
    format!(
        "partition image {} of {}{} in {}: {} bytes total, {} read, {} blocks stored, {} bytes written, {} unallocated skipped, {} excluded ({} files), {} zero skipped, {} errors",
        &id[..12],
        snap.source,
        if snap.vss { " (shadow copy)" } else { "" },
        snap.container().unwrap_or("chunks"),
        s.total_bytes,
        s.bytes_read,
        s.blocks_stored,
        s.bytes_stored,
        s.unallocated_bytes,
        s.excluded_bytes,
        s.excluded_files,
        s.zero_bytes,
        snap.errors.len()
    )
}

/// A partition opened for imaging: the device, which clusters are in use,
/// and which byte ranges belong to excluded files.
pub struct VolumeSource {
    pub file: File,
    pub bitmap: Option<ClusterBitmap>,
    /// Merged byte ranges to zero.
    pub excluded: Vec<(u64, u64)>,
    pub opts: ImageOptions,
}

/// Open a partition for imaging.
///
/// - `device`: `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN` or a live
///   volume (no trailing `\`)
/// - `root`: the same, as a folder (for walking exclusions)
/// - `all_sectors`: if `false`, queries `FSCTL_GET_VOLUME_BITMAP` to skip unallocated clusters.
/// - `vss`: whether `device` is a shadow copy (`false` for a live volume).
#[allow(clippy::too_many_arguments)]
pub fn open_volume_source(
    device: &str,
    root: &Path,
    mut partition: PartitionInfo,
    ignore: &Ignore,
    all_sectors: bool,
    vss: bool,
    taken_ns: Option<u64>,
) -> Result<VolumeSource> {
    let device_clean = device.trim_end_matches('\\');
    let handle = open_volume_read(device_clean)?;

    let mut errors = Vec::new();
    let total_bytes = query_volume_length(handle)
        .filter(|&n| n > 0)
        .unwrap_or(partition.size);
    if total_bytes == 0 {
        unsafe { CloseHandle(handle) };
        return Err(Error::Invalid(format!(
            "could not determine the size of partition {}",
            partition.mount
        )));
    }
    partition.size = total_bytes;
    let sector_size = partition.sector_size.max(512) as u64;
    let cluster_size = partition.cluster_size.max(sector_size as u32) as u64;
    let file_area_offset = query_file_area_offset(handle, sector_size);

    let bitmap = if all_sectors {
        None
    } else {
        match query_volume_bitmap(handle, cluster_size, file_area_offset) {
            Ok(bm) => Some(bm),
            Err(e) => {
                errors.push(format!(
                    "{}: volume bitmap unavailable ({e}); reading all sectors",
                    partition.mount
                ));
                None
            }
        }
    };

    // SAFETY: `handle` is an open, owned Win32 HANDLE; `File::from_raw_handle` takes ownership and closes it on drop.
    let file = unsafe { File::from_raw_handle(handle as RawHandle) };

    // What a shadow copy doesn't freeze (the hibernation and paging files,
    // its own storage) is left out whatever the rules say: read through
    // the copy, it is junk.
    let unkept = match crate::unpreserved::find(&mut crate::unpreserved::Aligned::new(&file)) {
        Ok(found) => found.unwrap_or_default(),
        Err(e) => {
            errors.push(format!(
                "{}: could not look for the hibernation and paging files ({e}); they are backed up as read",
                partition.mount
            ));
            Default::default()
        }
    };

    let (mut excluded, mut excluded_paths) = (unkept.ranges, unkept.paths);
    if !ignore.is_empty() {
        // Never what Windows needs to start, whatever the rules say.
        let protect = Protect::detect(root, &partition);
        let skip: std::collections::HashSet<String> = excluded_paths.iter().map(|p| p.to_lowercase()).collect();
        let (ranges, files, mut walk_errs) =
            collect_excluded_ranges(root, ignore, &protect, &skip, cluster_size, file_area_offset);
        errors.append(&mut walk_errs);
        excluded.extend(ranges);
        excluded_paths.extend(files);
    }
    let excluded = merge_ranges(excluded);
    let opts = ImageOptions {
        partition,
        total_bytes,
        block_size: DEFAULT_BLOCK_SIZE,
        used_clusters_only: !all_sectors && bitmap.is_some(),
        vss,
        taken_ns,
        ignore: ignore.clone(),
        excluded_files: excluded_paths.len() as u64,
        excluded_paths,
        errors,
    };
    Ok(VolumeSource { file, bitmap, excluded, opts })
}

/// Image a Windows Volume Shadow Copy device directly into `repo`.
#[allow(clippy::too_many_arguments)]
pub fn image_volume(
    repo: &mut Repo,
    shadow_device: &str,
    shadow_root: &Path,
    partition: PartitionInfo,
    ignore: &Ignore,
    all_sectors: bool,
    vss: bool,
    taken_ns: Option<u64>,
    progress: &mut dyn FnMut(&ImageProgress),
) -> Result<(String, Snapshot, ImageStats)> {
    let mut src = open_volume_source(shadow_device, shadow_root, partition, ignore, all_sectors, vss, taken_ns)?;
    image_reader(repo, &mut src.file, src.bitmap.as_ref(), &src.excluded, &src.opts, progress)
}

/// Statistics from restoring a raw partition image.
#[derive(Debug, Default, Clone)]
pub struct RestoreImageStats {
    pub blocks: u64,
    pub bytes_written: u64,
    pub total_bytes: u64,
    /// Bytes to write, of `total_bytes`: less when free space is skipped
    /// (0 where not worked out: then all of it).
    pub to_write: u64,
    /// Verify: bytes read back so far, of `verify_total` (zero while
    /// writing, and without verify).
    pub verified: u64,
    pub verify_total: u64,
}

/// Stored blocks of a partition backup, in offset order.
pub trait BlockSource {
    fn total_bytes(&self) -> u64;
    fn block_size(&self) -> u32;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Partition offset and length of block `i`.
    fn block(&self, i: usize) -> (u64, u32);
    /// Read block `i`, checking its length and hash.
    fn read(&mut self, i: usize) -> Result<Vec<u8>>;
    /// Read block `i` without decoding it yet, so a worker thread can
    /// (see [`crate::pipeline`]).
    fn fetch(&mut self, i: usize) -> Result<crate::pipeline::Fetched> {
        self.read(i).map(crate::pipeline::Fetched::ready)
    }
    /// Where the partition held data that reads as zeroes, if known: then
    /// a restore writes only the blocks and these, and skips free space.
    /// `None`: every byte not in a block must be written as zero.
    fn zeros(&self) -> Option<Vec<(u64, u64)>> {
        None
    }
}

/// Restore a raw partition image snapshot to a `.img` file.
///
/// Refuses to overwrite an existing file. If `target` is an existing directory,
/// creates a descriptive `.img` file inside it.
pub fn restore_image_to_file(
    repo: &Repo,
    snap: &Snapshot,
    target: &Path,
    verify: bool,
    progress: &mut dyn FnMut(&RestoreImageStats),
) -> Result<(PathBuf, RestoreImageStats)> {
    let out_path = if target.is_dir() {
        let letter = snap
            .source
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
            .unwrap_or('P');
        target.join(format!("partition-{letter}-{}.img", snap.time))
    } else {
        target.to_path_buf()
    };
    let mut src = ImageData::open(repo, snap)?;
    let st = write_blocks_to_file(&mut src, &out_path, verify, progress)?;
    Ok((out_path, st))
}

/// Write a whole partition to a new file `out_path` (refuses an existing one).
/// With `verify`, read the file back afterwards and check it.
pub fn write_blocks_to_file(
    src: &mut dyn BlockSource,
    out_path: &Path,
    verify: bool,
    progress: &mut dyn FnMut(&RestoreImageStats),
) -> Result<RestoreImageStats> {
    if out_path.exists() {
        return Err(Error::Invalid(format!(
            "{} already exists; choose a new file or folder",
            out_path.display()
        )));
    }
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).ctx(parent)?;
    }

    let tmp = out_path.with_extension("btu-img-tmp");
    let res = (|| -> Result<RestoreImageStats> {
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .ctx(&tmp)?;
        // Pre-size to exact logical partition length (zero-filled gaps).
        f.set_len(src.total_bytes()).ctx(&tmp)?;

        let mut stats = RestoreImageStats {
            total_bytes: src.total_bytes(),
            ..Default::default()
        };
        let mut log = verify.then(WriteLog::new);
        // Gaps are already zero; blocks are in offset order, so this writes
        // front to back.
        let mut f = BufWriter::with_capacity(8 << 20, f);
        let mut at = 0u64;
        let blocks: Vec<(u64, u32)> = (0..src.len()).map(|i| src.block(i)).collect();
        stats.to_write = blocks.iter().map(|b| u64::from(b.1)).sum();
        crate::pipeline::run(src, 0..blocks.len(), &mut |i, data| {
            let offset = blocks[i].0;
            if offset != at {
                f.seek(SeekFrom::Start(offset)).ctx(&tmp)?;
            }
            f.write_all(&data).ctx(&tmp)?;
            if let Some(l) = log.as_mut() {
                l.data(offset, &data);
            }
            at = offset + data.len() as u64;
            stats.blocks += 1;
            stats.bytes_written += data.len() as u64;
            progress(&stats);
            Ok(())
        })?;
        let f = f.into_inner().map_err(|e| Error::io(&tmp, e.into_error()))?;
        f.sync_all().ctx(&tmp)?;
        drop(f);
        if let Some(log) = &log {
            let mut u = Uncached::open(&tmp)?;
            let r = log.check(
                &out_path.display().to_string(),
                u64::from(src.block_size()),
                &mut |p, n| read_uncached(&mut u, p, n),
                &mut |d, t| {
                    stats.verified = d;
                    stats.verify_total = t;
                    progress(&stats);
                },
            );
            stats.verified = r.into_result()?;
        }
        Ok(stats)
    })();

    match res {
        Ok(stats) => {
            fs::rename(&tmp, out_path).ctx(out_path)?;
            Ok(stats)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Restore a raw partition image snapshot onto a partition (e.g. `F:\`).
pub fn restore_image_to_volume(
    repo: &Repo,
    snap: &Snapshot,
    target_root: &str,
    force: bool,
    verify: bool,
    progress: &mut dyn FnMut(&RestoreImageStats),
) -> Result<RestoreImageStats> {
    let mut src = ImageData::open(repo, snap)?;
    write_blocks_to_volume(&mut src, target_root, force, verify, progress)
}

/// Write a whole partition onto the partition at `target_root` (e.g. `F:\`
/// or `\\?\Volume{...}\`), overwriting everything on it.
///
/// Safety guards:
/// - `force` must be `true`.
/// - Refuses to overwrite the Windows system drive (`SystemDrive`, typically `C:\`).
/// - Refuses if the target partition is smaller than the backup.
/// - Locks and dismounts the target volume before writing.
///
/// With `verify`, everything written is read back off the partition while
/// it is still locked, before anything else can change it.
pub fn write_blocks_to_volume(
    src: &mut dyn BlockSource,
    target_root: &str,
    force: bool,
    verify: bool,
    progress: &mut dyn FnMut(&RestoreImageStats),
) -> Result<RestoreImageStats> {
    if !force {
        return Err(Error::Invalid(
            "writing a backup directly to a partition overwrites everything on it; pass --force to confirm".into(),
        ));
    }
    let total = src.total_bytes();
    let trimmed = target_root.trim().trim_end_matches(['\\', '/']);
    let (dev, shown) = if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        let drive = trimmed.to_ascii_uppercase();
        let sys_drive = std::env::var("SystemDrive")
            .unwrap_or_else(|_| "C:".into())
            .trim()
            .trim_end_matches(['\\', '/'])
            .to_ascii_uppercase();
        if drive == sys_drive {
            return Err(Error::Invalid(format!(
                "refusing to overwrite the running Windows system partition ({drive}\\)"
            )));
        }
        (format!(r"\\.\{drive}"), format!("{drive}\\"))
    } else if trimmed.starts_with(r"\\?\Volume{") {
        (trimmed.to_string(), trimmed.to_string())
    } else {
        return Err(Error::Invalid(format!(
            "'{target_root}' is not a drive letter like F:\\"
        )));
    };

    let mut d = crate::rawdev::Device::open(&dev, FILE_FLAG_NO_BUFFERING).map_err(|e| Error::io(Path::new(&dev), e))?;
    let _ = d.ioctl(FSCTL_ALLOW_EXTENDED_DASD_IO, &[], &mut []);

    let target_len = device_length(&d).unwrap_or(0);
    if target_len < total {
        return Err(Error::Invalid(format!(
            "target partition {shown} is {} bytes, smaller than the backup ({total} bytes)",
            target_len
        )));
    }
    if let Err(e) = d.ioctl(FSCTL_LOCK_VOLUME, &[], &mut []) {
        return Err(Error::Invalid(format!(
            "could not lock {shown} (close any open files or Explorer windows on it): {e}"
        )));
    }
    if let Err(e) = d.ioctl(FSCTL_DISMOUNT_VOLUME, &[], &mut []) {
        let _ = d.ioctl(FSCTL_UNLOCK_VOLUME, &[], &mut []);
        return Err(Error::Invalid(format!("could not dismount {shown}: {e}")));
    }

    // Blocks are read and decoded ahead on other threads, and several
    // writes are in flight at once. Where the backup knows which ranges
    // held data that reads as zeroes, only those and the blocks are
    // written and free space is left as it is; otherwise every gap is
    // zeroed so old sectors don't bleed through.
    let block_size = u64::from(src.block_size().max(4096));
    let blocks: Vec<(u64, u32)> = (0..src.len()).map(|i| src.block(i)).collect();
    let zeros = src.zeros();
    let in_part = |s: u64, e: u64| e.min(total).saturating_sub(s.min(total));
    let mut stats = RestoreImageStats {
        total_bytes: total,
        to_write: match &zeros {
            Some(z) => {
                blocks.iter().map(|b| in_part(b.0, b.0 + u64::from(b.1))).sum::<u64>()
                    + z.iter().map(|r| in_part(r.0, r.1)).sum::<u64>()
            }
            None => total,
        },
        ..Default::default()
    };
    let mut log = verify.then(WriteLog::new);
    let zero = vec![0u8; block_size as usize];
    let path = Path::new(&dev);

    let write_res = (|| -> Result<()> {
        let mut at = 0u64;
        crate::pipeline::run(src, 0..blocks.len(), &mut |i, data| {
            let (offset, len) = blocks[i];
            if offset < at || offset + u64::from(len) > total || data.len() != len as usize {
                return Err(Error::Corrupt(format!(
                    "block at offset {offset:#x} ({} bytes) does not fit a partition of {total} bytes",
                    data.len()
                )));
            }
            if zeros.is_none() {
                put_zeros(&mut d, &zero, path, &mut stats, &mut log, progress, at, offset)?;
            }
            d.write_at(offset, &data).ctx(path)?;
            if let Some(l) = log.as_mut() {
                l.data(offset, &data);
            }
            stats.blocks += 1;
            stats.bytes_written += data.len() as u64;
            at = offset + data.len() as u64;
            progress(&stats);
            Ok(())
        })?;
        match &zeros {
            None => put_zeros(&mut d, &zero, path, &mut stats, &mut log, progress, at, total)?,
            Some(z) => {
                for &(s, e) in z {
                    put_zeros(&mut d, &zero, path, &mut stats, &mut log, progress, s.min(total), e.min(total))?;
                }
            }
        }
        d.flush().ctx(path)?;
        if let Some(log) = &log {
            let r = log.check(
                &shown,
                block_size,
                &mut |p, n| {
                    let mut buf = vec![0u8; n];
                    let k = d.read_at(p, &mut buf).ctx(path)?;
                    buf.truncate(k);
                    Ok(buf)
                },
                &mut |done, t| {
                    stats.verified = done;
                    stats.verify_total = t;
                    progress(&stats);
                },
            );
            stats.verified = r.into_result()?;
        }
        Ok(())
    })();

    // Every write done before the volume is let go.
    let _ = d.wait_all();
    let _ = d.ioctl(FSCTL_UNLOCK_VOLUME, &[], &mut []);
    drop(d);
    write_res?;
    Ok(stats)
}

/// Write zeroes over `s..e` of the partition open as `d`.
#[allow(clippy::too_many_arguments)]
fn put_zeros(
    d: &mut crate::rawdev::Device,
    zero: &[u8],
    path: &Path,
    stats: &mut RestoreImageStats,
    log: &mut Option<WriteLog>,
    progress: &mut dyn FnMut(&RestoreImageStats),
    s: u64,
    e: u64,
) -> Result<()> {
    let mut p = s;
    while p < e {
        let n = (e - p).min(zero.len() as u64);
        d.write_at(p, &zero[..n as usize]).ctx(path)?;
        if let Some(l) = log.as_mut() {
            l.zero(p, n);
        }
        stats.bytes_written += n;
        p += n;
        progress(stats);
    }
    Ok(())
}

/// The length of the partition open as `d`.
fn device_length(d: &crate::rawdev::Device) -> Option<u64> {
    let mut out = [0u8; std::mem::size_of::<GET_LENGTH_INFORMATION>()];
    d.ioctl(IOCTL_DISK_GET_LENGTH_INFO, &[], &mut out).ok()?;
    let len = u64::from_le_bytes(out[..8].try_into().expect("8 bytes"));
    (len > 0).then_some(len)
}

/// Grow the filesystem on `target` (`F:\` or `\\?\Volume{...}`) to fill
/// its partition, after a backup was restored into a larger one.
pub fn extend_filesystem(target: &str) -> Result<()> {
    use windows_sys::Win32::System::Ioctl::{DISK_GEOMETRY, FSCTL_EXTEND_VOLUME, IOCTL_DISK_GET_DRIVE_GEOMETRY};
    let t = target.trim().trim_end_matches(['\\', '/']);
    let dev = if t.len() == 2 && t.ends_with(':') { format!(r"\\.\{t}") } else { t.to_string() };
    let w = wide(&dev);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(Error::io(Path::new(&dev), std::io::Error::last_os_error()));
    }
    let r = (|| -> Result<()> {
        let len = query_volume_length(h)
            .ok_or_else(|| Error::Invalid(format!("could not read the size of {target}")))?;
        // SAFETY: plain data; all-zero is valid.
        let mut geo: DISK_GEOMETRY = unsafe { std::mem::zeroed() };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_DISK_GET_DRIVE_GEOMETRY,
                null(),
                0,
                (&mut geo as *mut DISK_GEOMETRY).cast::<c_void>(),
                std::mem::size_of::<DISK_GEOMETRY>() as u32,
                &mut returned,
                null_mut(),
            ) != 0
        };
        let sector = if ok && geo.BytesPerSector > 0 { u64::from(geo.BytesPerSector) } else { 512 };
        let sectors = (len / sector) as i64;
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_EXTEND_VOLUME,
                (&sectors as *const i64).cast::<c_void>(),
                8,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            ) != 0
        };
        if ok {
            Ok(())
        } else {
            Err(Error::Invalid(format!(
                "could not grow the filesystem on {target}: {}",
                std::io::Error::last_os_error()
            )))
        }
    })();
    unsafe { CloseHandle(h) };
    r
}

fn open_volume_read(device: &str) -> Result<*mut c_void> {
    let w = wide(device);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(Error::io(Path::new(device), std::io::Error::last_os_error()));
    }
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            h,
            FSCTL_ALLOW_EXTENDED_DASD_IO,
            null(),
            0,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        );
    }
    Ok(h)
}

/// The files (with what part of them: data, a folder index, file system
/// metadata) whose clusters lie in `[start, end)` of the volume
/// `device`, as its file system sees them. For naming what is in a block
/// that went wrong.
pub fn files_at(device: &str, cluster_size: u64, file_area_offset: u64, start: u64, end: u64) -> Result<Vec<String>> {
    const FSCTL_LOOKUP_STREAM_FROM_CLUSTER: u32 = 0x0009_03F0;
    let cs = cluster_size.max(512);
    let first = start.saturating_sub(file_area_offset) / cs;
    let last = end.saturating_sub(file_area_offset).div_ceil(cs);
    let clusters: Vec<u64> = (first..last).take(4096).collect();
    if clusters.is_empty() {
        return Ok(Vec::new());
    }
    let h = open_volume_read(device.trim_end_matches('\\'))?;
    // Flags, the cluster count, then the clusters.
    let mut input: Vec<u64> = Vec::with_capacity(clusters.len() + 1);
    input.push(u64::from(clusters.len() as u32) << 32);
    input.extend(&clusters);
    let mut out: Vec<u64> = vec![0; 8 << 10];
    let mut returned = 0u32;
    let got = loop {
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_LOOKUP_STREAM_FROM_CLUSTER,
                input.as_ptr().cast::<c_void>(),
                (input.len() * 8) as u32,
                out.as_mut_ptr().cast::<c_void>(),
                (out.len() * 8) as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            unsafe { CloseHandle(h) };
            return Err(Error::io(Path::new(device), e));
        }
        // SAFETY: the output starts with three u32s (offset, matches, size needed).
        let bytes = unsafe { std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), out.len() * 8) };
        let need = u32::from_le_bytes(bytes[8..12].try_into().expect("4")) as usize;
        if need > bytes.len() && out.len() < (4 << 20) {
            out = vec![0; need.div_ceil(8)];
            continue;
        }
        break bytes[..(returned as usize).min(bytes.len())].to_vec();
    };
    unsafe { CloseHandle(h) };
    Ok(lookup_entries(&got))
}

/// The names in an FSCTL_LOOKUP_STREAM_FROM_CLUSTER answer, each once.
fn lookup_entries(b: &[u8]) -> Vec<String> {
    let u32_at = |a: usize| b.get(a..a + 4).map(|s| u32::from_le_bytes(s.try_into().expect("4")));
    let mut names = Vec::new();
    let (Some(mut at), Some(count)) = (u32_at(0).map(|v| v as usize), u32_at(4)) else { return names };
    for _ in 0..count {
        let (Some(next), Some(flags)) = (u32_at(at), u32_at(at + 4)) else { break };
        let units: Vec<u16> = b
            .get(at + 24..)
            .unwrap_or_default()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&c| c != 0)
            .collect();
        let mut name = String::from_utf16_lossy(&units);
        let what = match flags & 0xFF00_0000 {
            0x0200_0000 => " (folder index)",
            0x0300_0000 => " (file system data)",
            _ => "",
        };
        name.push_str(what);
        if flags & 1 != 0 {
            name.push_str(" (paging file)");
        }
        if !names.contains(&name) {
            names.push(name);
        }
        if next == 0 {
            break;
        }
        at += next as usize;
    }
    names
}

fn query_volume_length(handle: *mut c_void) -> Option<u64> {
    let mut len = GET_LENGTH_INFORMATION::default();
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_LENGTH_INFO,
            null(),
            0,
            (&mut len as *mut GET_LENGTH_INFORMATION).cast::<c_void>(),
            std::mem::size_of::<GET_LENGTH_INFORMATION>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    (ok != 0 && len.Length > 0).then_some(len.Length as u64)
}

fn query_file_area_offset(handle: *mut c_void, sector_size: u64) -> u64 {
    let mut base = RETRIEVAL_POINTER_BASE::default();
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_RETRIEVAL_POINTER_BASE,
            null(),
            0,
            (&mut base as *mut RETRIEVAL_POINTER_BASE).cast::<c_void>(),
            std::mem::size_of::<RETRIEVAL_POINTER_BASE>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok != 0 && base.FileAreaOffset > 0 {
        (base.FileAreaOffset as u64).saturating_mul(sector_size)
    } else {
        0
    }
}

/// Query the full cluster allocation bitmap from a volume handle using `FSCTL_GET_VOLUME_BITMAP`.
fn query_volume_bitmap(
    handle: *mut c_void,
    cluster_size: u64,
    file_area_offset: u64,
) -> std::result::Result<ClusterBitmap, String> {
    // 1 MiB chunk buffer covers 8 million clusters (~32 GiB at 4 KiB clusters) per call.
    const HEADER_SIZE: usize = std::mem::offset_of!(VOLUME_BITMAP_BUFFER, Buffer);
    const CHUNK_BYTES: usize = 1 << 20;
    let mut out_buf = vec![0u8; HEADER_SIZE + CHUNK_BYTES];
    let mut bits = Vec::new();
    let mut start_lcn: i64 = 0;
    let mut total_clusters: u64 = 0;

    loop {
        let input = STARTING_LCN_INPUT_BUFFER {
            StartingLcn: start_lcn,
        };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_VOLUME_BITMAP,
                (&input as *const STARTING_LCN_INPUT_BUFFER).cast::<c_void>(),
                std::mem::size_of::<STARTING_LCN_INPUT_BUFFER>() as u32,
                out_buf.as_mut_ptr().cast::<c_void>(),
                out_buf.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        let err = if ok == 0 {
            std::io::Error::last_os_error()
        } else {
            std::io::Error::from_raw_os_error(0)
        };
        let more = ok == 0 && err.raw_os_error() == Some(ERROR_MORE_DATA as i32);
        if ok == 0 && !more {
            return Err(err.to_string());
        }
        if (returned as usize) < HEADER_SIZE {
            return Err("volume bitmap reply was truncated".into());
        }
        let hdr = unsafe { &*(out_buf.as_ptr().cast::<VOLUME_BITMAP_BUFFER>()) };
        let remaining_clusters = hdr.BitmapSize.max(0) as u64;
        if total_clusters == 0 {
            total_clusters = (hdr.StartingLcn.max(0) as u64).saturating_add(remaining_clusters);
        }
        let got_bytes = (returned as usize) - HEADER_SIZE;
        let want_bytes = remaining_clusters.div_ceil(8) as usize;
        let copy_bytes = got_bytes.min(want_bytes);
        bits.extend_from_slice(&out_buf[HEADER_SIZE..HEADER_SIZE + copy_bytes]);

        if !more || copy_bytes == 0 {
            break;
        }
        // Windows aligns `StartingLcn` down to a multiple of 8; advancing by `copy_bytes * 8` stays aligned.
        start_lcn = hdr.StartingLcn + (copy_bytes as i64) * 8;
    }

    Ok(ClusterBitmap {
        total_clusters,
        cluster_size,
        file_area_offset,
        bits,
    })
}

/// Walk `shadow_root` and collect byte ranges on the volume for files
/// matching `ignore`, never what `protect` keeps. Returns the ranges, the
/// files whose data they hold (`/` between names) and walk errors. A file
/// with more than one hard link is kept: its clusters are also another
/// name's, maybe a kept one (WinSxS and System32 share files this way).
/// Walk the volume at `shadow_root` for the files `ignore` leaves out
/// (except what `protect` keeps and the paths in `skip`, lower case, left
/// out already): their byte ranges, their paths, and what could not be
/// looked at.
fn collect_excluded_ranges(
    shadow_root: &Path,
    ignore: &Ignore,
    protect: &Protect,
    skip: &std::collections::HashSet<String>,
    cluster_size: u64,
    file_area_offset: u64,
) -> (Vec<(u64, u64)>, Vec<String>, Vec<String>) {
    let mut ranges = Vec::new();
    let mut zeroed = Vec::new();
    let mut errors = Vec::new();
    if protect.whole {
        return (ranges, zeroed, errors);
    }
    // An administrator may look into what only SYSTEM may open (System
    // Volume Information): directory listings and the opens below ask for
    // backup access.
    enable_privileges(&["SeBackupPrivilege"]);
    // (path, rel_path, already_inside_excluded_dir)
    let mut stack: Vec<(PathBuf, String, bool)> = vec![(shadow_root.to_path_buf(), String::new(), false)];

    while let Some((dir, rel_dir, parent_excluded)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                let what = if rel_dir.is_empty() { "the volume's top folder".to_string() } else { rel_dir.clone() };
                errors.push(format!("{what}: could not be read ({e}); the skip rules were not applied in it"));
                continue;
            }
        };
        for ent in rd.flatten() {
            let Ok(md) = ent.metadata() else { continue };
            if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                continue;
            }
            let path = ent.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_metafile(&rel_dir, name) {
                continue;
            }
            let rel = if rel_dir.is_empty() {
                name.to_string()
            } else {
                format!("{rel_dir}/{name}")
            };
            let is_dir = md.is_dir();
            if is_dir && protect.covers(&rel) {
                continue;
            }
            let excluded = parent_excluded || ignore.excluded(&rel, is_dir, md.len());
            if is_dir {
                stack.push((path, rel, excluded));
            } else if excluded && !protect.protects(&rel) && !skip.contains(&rel.to_lowercase()) {
                match query_file_extents(&path, cluster_size, file_area_offset) {
                    Ok(ext) if !ext.is_empty() => {
                        ranges.extend(ext);
                        zeroed.push(rel);
                    }
                    Ok(_) => {}
                    Err(e) => errors.push(format!("{rel}: could not be left out ({e}); it is backed up")),
                }
            }
        }
    }

    (merge_ranges(ranges), zeroed, errors)
}

/// Root NTFS metafiles (`$MFT`, `$LogFile`, `$Extend`, ...) are never
/// excluded. `$Recycle.Bin` is a regular folder and can be.
fn is_metafile(rel_dir: &str, name: &str) -> bool {
    rel_dir.is_empty() && name.starts_with('$') && !name.eq_ignore_ascii_case("$Recycle.Bin")
}

/// What [`remove_zeroed`] did.
#[derive(Debug, Default, Clone)]
pub struct Removed {
    /// Files removed.
    pub items: u64,
    pub errors: Vec<String>,
}

/// Delete from the restored volume at `root` (`F:\`, `\\?\Volume{...}\`)
/// the files its backup zeroed ([`ImageOptions::excluded_paths`]): their
/// entries came back with the restore, their data did not. Nothing else
/// is touched.
pub fn remove_zeroed(root: &Path, files: &[String]) -> Removed {
    let mut out = Removed::default();
    if files.is_empty() {
        return out;
    }
    // Administrators may delete what only SYSTEM may open (System Volume
    // Information).
    enable_privileges(&["SeBackupPrivilege", "SeRestorePrivilege"]);
    for rel in files {
        let path = root.join(rel.replace('/', "\\"));
        let md = match fs::symlink_metadata(&path) {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                out.errors.push(format!("{rel}: {e}"));
                continue;
            }
        };
        if md.is_dir() {
            continue;
        }
        if md.permissions().readonly() {
            let mut perm = md.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(&path, perm);
        }
        match fs::remove_file(&path) {
            Ok(()) => out.items += 1,
            Err(e) => out.errors.push(format!("{rel}: {e}")),
        }
    }
    out
}

/// Turn on privileges this process holds but has off.
fn enable_privileges(names: &[&str]) {
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) } == 0 {
        return;
    }
    for name in names {
        let w = wide(name);
        let mut tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: unsafe { std::mem::zeroed() }, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        unsafe {
            if LookupPrivilegeValueW(null(), w.as_ptr(), &mut tp.Privileges[0].Luid) != 0 {
                AdjustTokenPrivileges(token, 0, &tp, 0, null_mut(), null_mut());
            }
        }
    }
    unsafe { CloseHandle(token) };
}

/// Query non-resident volume byte ranges `[start, end)` for a single file via `FSCTL_GET_RETRIEVAL_POINTERS`.
fn query_file_extents(
    path: &Path,
    cluster_size: u64,
    file_area_offset: u64,
) -> std::result::Result<Vec<(u64, u64)>, String> {
    let w = wide(&path.to_string_lossy());
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let e = std::io::Error::last_os_error();
        // Gone since it was listed: nothing to leave out.
        return if e.kind() == std::io::ErrorKind::NotFound { Ok(Vec::new()) } else { Err(e.to_string()) };
    }
    // SAFETY: plain data; `h` is open.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(h, &mut info) } == 0 {
        let e = std::io::Error::last_os_error();
        unsafe { CloseHandle(h) };
        return Err(e.to_string());
    }
    // Hard-linked: its other names may be kept.
    if info.nNumberOfLinks > 1 {
        unsafe { CloseHandle(h) };
        return Ok(Vec::new());
    }

    const BUF_EXTENTS: usize = 512;
    let buf_size = std::mem::size_of::<RETRIEVAL_POINTERS_BUFFER>()
        + BUF_EXTENTS * std::mem::size_of::<windows_sys::Win32::System::Ioctl::RETRIEVAL_POINTERS_BUFFER_0>();
    let mut out_buf = vec![0u8; buf_size];
    let mut vcn: i64 = 0;
    let mut ranges = Vec::new();

    loop {
        let input = STARTING_VCN_INPUT_BUFFER { StartingVcn: vcn };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_GET_RETRIEVAL_POINTERS,
                (&input as *const STARTING_VCN_INPUT_BUFFER).cast::<c_void>(),
                std::mem::size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                out_buf.as_mut_ptr().cast::<c_void>(),
                out_buf.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        let err = if ok == 0 {
            std::io::Error::last_os_error()
        } else {
            std::io::Error::from_raw_os_error(0)
        };
        let code = err.raw_os_error().unwrap_or(0) as u32;
        if ok == 0 && code == ERROR_HANDLE_EOF {
            // Resident file inside MFT or empty file: no external clusters to zero.
            break;
        }
        let more = ok == 0 && code == ERROR_MORE_DATA;
        if ok == 0 && !more {
            unsafe { CloseHandle(h) };
            return Err(err.to_string());
        }

        let hdr = unsafe { &*(out_buf.as_ptr().cast::<RETRIEVAL_POINTERS_BUFFER>()) };
        let count = hdr.ExtentCount as usize;
        let mut cur_vcn = hdr.StartingVcn;
        let extents_ptr = std::ptr::addr_of!(hdr.Extents[0]);
        for i in 0..count {
            let ext = unsafe { *extents_ptr.add(i) };
            let run_clusters = ext.NextVcn.saturating_sub(cur_vcn).max(0) as u64;
            if ext.Lcn >= 0 && run_clusters > 0 {
                let start = file_area_offset.saturating_add((ext.Lcn as u64).saturating_mul(cluster_size));
                let end = start.saturating_add(run_clusters.saturating_mul(cluster_size));
                if start >= SAFE_EXCLUSION_FLOOR {
                    ranges.push((start, end));
                } else if end > SAFE_EXCLUSION_FLOOR {
                    ranges.push((SAFE_EXCLUSION_FLOOR, end));
                }
            }
            cur_vcn = ext.NextVcn;
        }

        if !more || count == 0 {
            break;
        }
        vcn = cur_vcn;
    }

    unsafe { CloseHandle(h) };
    Ok(ranges)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compression, forget, testrestore, verify};
    use std::io::Cursor;

    /// A made-up FSCTL_LOOKUP_STREAM_FROM_CLUSTER answer.
    fn lookup_answer(entries: &[(u32, &str)]) -> Vec<u8> {
        let mut b = vec![0u8; 16];
        b[0..4].copy_from_slice(&16u32.to_le_bytes());
        b[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (i, (flags, name)) in entries.iter().enumerate() {
            let mut e = vec![0u8; 24];
            e.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
            e.resize(e.len().next_multiple_of(8), 0);
            let next = if i + 1 == entries.len() { 0 } else { e.len() as u32 };
            e[0..4].copy_from_slice(&next.to_le_bytes());
            e[4..8].copy_from_slice(&flags.to_le_bytes());
            b.extend(e);
        }
        b
    }

    #[test]
    fn names_the_files_in_a_lookup_answer() {
        let b = lookup_answer(&[
            (0x0100_0000, r"\Users\me\a.db::$DATA"),
            (0x0100_0000, r"\Users\me\a.db::$DATA"),
            (0x0200_0000, r"\Windows"),
            (0x0300_0000 | 4, r"\$Mft"),
            (0x0100_0001, r"\pagefile.sys::$DATA"),
        ]);
        assert_eq!(
            lookup_entries(&b),
            [
                r"\Users\me\a.db::$DATA",
                r"\Windows (folder index)",
                r"\$Mft (file system data)",
                r"\pagefile.sys::$DATA (paging file)"
            ]
        );
        assert!(lookup_entries(&lookup_answer(&[])).is_empty());
        assert!(lookup_entries(&[1, 2]).is_empty(), "too short");
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("btu-part-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// This PC's system drive with a job's skip types (run elevated).
    #[test]
    #[ignore]
    fn walk_the_system_drive() {
        let mut ig = Ignore::new();
        for t in ["exe", "msi", "cab", "wim", "log", "etl", "tmp", "bak", "old", "dmp", "zip", "iso"] {
            ig.add_type(t).unwrap();
        }
        for r in ["pagefile.sys", "hiberfil.sys", "swapfile.sys", "system volume information/", "$recycle.bin/"] {
            ig.add(r).unwrap();
        }
        let root = Path::new("C:\\");
        let protect = Protect::detect(root, &PartitionInfo::default());
        let (_, zeroed, _) = collect_excluded_ranges(root, &ig, &protect, &Default::default(), 4096, 0);
        let lower: Vec<String> = zeroed.iter().map(|z| z.to_lowercase()).collect();
        let mut tops = std::collections::BTreeMap::<String, usize>::new();
        for z in &lower {
            let k: Vec<&str> = z.split('/').take(3).collect();
            *tops.entry(k.join("/")).or_default() += 1;
        }
        println!("{protect:?}: {} files zeroed", zeroed.len());
        for (k, n) in &tops {
            println!("  {n:6}  {k}");
        }
        for bad in ["windows/system32/ntoskrnl.exe", "windows/system32/smss.exe", "windows/explorer.exe"] {
            assert!(!lower.iter().any(|z| z == bad), "{bad}");
        }
        assert!(lower.iter().all(|z| !z.starts_with("windows/system32/") || z.starts_with("windows/system32/logfiles")
            || z.starts_with("windows/system32/winevt/logs")));
    }

    #[test]
    fn the_walk_keeps_windows_and_hard_linked_files() {
        let t = TempDir::new("walk");
        let r = &t.0;
        for d in ["Windows/System32/config", "Windows/Temp", "Users/bob/Downloads", "Users/bob/AppData/Roaming/Microsoft/Protect"] {
            fs::create_dir_all(r.join(d)).unwrap();
        }
        let big = vec![7u8; 64 * 1024];
        for f in ["Windows/System32/config/SYSTEM", "Windows/System32/ntoskrnl.exe", "Windows/System32/smss.exe",
                  "Windows/Temp/x.exe", "Users/bob/Downloads/setup.exe", "Users/bob/AppData/Roaming/Microsoft/Protect/k.exe",
                  "Users/bob/one.exe"] {
            fs::write(r.join(f), &big).unwrap();
        }
        fs::hard_link(r.join("Users/bob/one.exe"), r.join("Users/bob/two.exe")).unwrap();
        let mut ig = Ignore::new();
        ig.add_type("exe").unwrap();
        let protect = Protect::detect(r, &PartitionInfo::default());
        assert_eq!(protect.windows, ["windows"]);
        let (ranges, mut zeroed, errors) = collect_excluded_ranges(r, &ig, &protect, &Default::default(), 4096, 0);
        assert!(errors.is_empty(), "{errors:?}");
        zeroed.sort();
        assert_eq!(zeroed, ["Users/bob/Downloads/setup.exe", "Windows/Temp/x.exe"]);
        assert!(!ranges.is_empty());
        // Files left out already (found in the file table) aren't looked at again.
        let skip = std::collections::HashSet::from(["users/bob/downloads/setup.exe".to_string()]);
        let (_, zeroed, errors) = collect_excluded_ranges(r, &ig, &protect, &skip, 4096, 0);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(zeroed, ["Windows/Temp/x.exe"]);
        // Nothing on a boot partition.
        let whole = Protect { whole: true, windows: Vec::new() };
        let (ranges, zeroed, _) = collect_excluded_ranges(r, &ig, &whole, &Default::default(), 4096, 0);
        assert!(ranges.is_empty() && zeroed.is_empty());
    }

    #[test]
    fn removes_only_the_zeroed_files() {
        let t = TempDir::new("prune");
        let r = &t.0;
        fs::create_dir_all(r.join("keep/sub")).unwrap();
        for f in ["keep/a.txt", "keep/sub/b.iso", "pagefile.sys"] {
            fs::write(r.join(f), b"x").unwrap();
        }
        let ro = r.join("keep/sub/b.iso");
        let mut perm = fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&ro, perm).unwrap();
        let zeroed = vec!["keep/sub/b.iso".to_string(), "pagefile.sys".into(), "gone/already.txt".into(), "keep".into()];
        let got = remove_zeroed(r, &zeroed);
        assert!(got.errors.is_empty(), "{:?}", got.errors);
        assert_eq!(got.items, 2);
        assert!(!r.join("keep/sub/b.iso").exists() && !r.join("pagefile.sys").exists());
        assert!(r.join("keep/a.txt").exists(), "folders are never removed");
        assert_eq!(remove_zeroed(r, &[]).items, 0);
    }

    #[test]
    fn merges_and_zeroes_excluded_ranges() {
        let m = merge_ranges(vec![(100, 200), (150, 250), (250, 300), (10, 20), (50, 50)]);
        assert_eq!(m, vec![(10, 20), (100, 300)]);

        let mut buf = vec![0xAAu8; 400];
        let z = zero_excluded_ranges(50, &mut buf, &m);
        // [100, 300) inside [50, 450) -> buf[50..250] zeroed (200 bytes)
        assert_eq!(z, 200);
        assert!(buf[..50].iter().all(|&b| b == 0xAA));
        assert!(buf[50..250].iter().all(|&b| b == 0));
        assert!(buf[250..].iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn bitmap_skips_and_zeroes_unallocated_clusters() {
        // 8 clusters of 4096 bytes each; clusters 0, 2, 5 allocated (bits 0, 2, 5 = 0b0010_0101 = 0x25)
        let bm = ClusterBitmap {
            total_clusters: 8,
            cluster_size: 4096,
            file_area_offset: 0,
            bits: vec![0b0010_0101],
        };
        assert!(bm.any_allocated(0, 4096));
        assert!(!bm.any_allocated(4096, 4096)); // cluster 1 unallocated
        assert!(bm.any_allocated(4096, 8192)); // clusters 1..=2
        assert!(!bm.any_allocated(6 * 4096, 2 * 4096)); // clusters 6, 7 unallocated

        let mut block = vec![0xFFu8; 4 * 4096]; // clusters 0..4
        let z = bm.zero_unallocated(0, &mut block);
        // Clusters 1 and 3 are unallocated -> 8192 bytes zeroed
        assert_eq!(z, 8192);
        assert!(block[0..4096].iter().all(|&b| b == 0xFF));
        assert!(block[4096..8192].iter().all(|&b| b == 0));
        assert!(block[8192..12288].iter().all(|&b| b == 0xFF));
        assert!(block[12288..16384].iter().all(|&b| b == 0));
    }

    #[test]
    fn counts_allocated_and_kept_bytes() {
        // 20 clusters of 4 KiB after a 1 KiB pre-file area; clusters 0, 2, 5,
        // 8..16 allocated; 16..20 past the bitmap count as allocated.
        let bm = ClusterBitmap {
            total_clusters: 16,
            cluster_size: 4096,
            file_area_offset: 1024,
            bits: vec![0b0010_0101, 0xFF],
        };
        let at = |c: u64| 1024 + c * 4096;
        assert_eq!(bm.allocated_bytes(0, 1024), 1024);
        assert_eq!(bm.allocated_bytes(0, at(1)), 1024 + 4096);
        assert_eq!(bm.allocated_bytes(at(1), at(2)), 0);
        // Half of cluster 0, all of 1 and 2, a quarter of 3.
        assert_eq!(bm.allocated_bytes(at(0) + 2048, at(3) + 1024), 2048 + 4096);
        assert_eq!(bm.allocated_bytes(at(0), at(16)), 11 * 4096);
        assert_eq!(bm.allocated_bytes(at(0), at(20)), 15 * 4096);
        // Matches a cluster-by-cluster count everywhere.
        for s in (0..at(20)).step_by(1500) {
            for e in (s..at(20)).step_by(2300) {
                let slow: u64 = (s..e)
                    .filter(|&b| b < 1024 || bm.is_allocated((b - 1024) / 4096))
                    .count() as u64;
                assert_eq!(bm.allocated_bytes(s, e), slow, "[{s}, {e})");
            }
        }

        // Excluding cluster 2 and the free cluster 3 takes off only cluster 2.
        let ex = vec![(at(2), at(4))];
        assert_eq!(kept_bytes(Some(&bm), &ex, 0, at(20)), 1024 + 14 * 4096);
        assert_eq!(kept_bytes(Some(&bm), &ex, at(2), at(4)), 0);
        assert_eq!(kept_bytes(None, &ex, 0, at(20)), at(20) - 2 * 4096);
    }

    #[test]
    fn fully_excluded_blocks_are_not_read() {
        // Four 64 KiB blocks, all allocated; block 1 is one excluded file and
        // block 2 is half excluded.
        let block_size = 64 * 1024u32;
        let total = 4 * block_size as u64;
        let disk = vec![0x5Au8; total as usize];
        let bm = ClusterBitmap {
            total_clusters: 64,
            cluster_size: 4096,
            file_area_offset: 0,
            bits: vec![0xFF; 8],
        };
        let excluded = vec![(65536, 131072), (131072, 163840)];
        let opts = ImageOptions {
            partition: PartitionInfo { mount: "X:\\".into(), size: total, ..Default::default() },
            total_bytes: total,
            block_size,
            used_clusters_only: true,
            vss: false,
            taken_ns: None,
            ignore: Ignore::new(),
            excluded_files: 2,
            excluded_paths: Vec::new(),
            errors: Vec::new(),
        };
        let excluded = merge_ranges(excluded);
        let mut stats = ImageStats::default();
        let mut seen = Vec::new();
        let mut stored = Vec::new();
        scan_blocks(
            &mut Cursor::new(&disk),
            Some(&bm),
            &excluded,
            &opts,
            &mut stats,
            &mut |p| seen.push((p.done, p.data_total)),
            &mut |off, _| {
                stored.push(off);
                Ok(0)
            },
        )
        .unwrap();
        assert_eq!(stats.bytes_read, 3 * 65536);
        assert_eq!(stats.excluded_bytes, 65536 + 32768);
        assert_eq!(stored, vec![0, 131072, 196608]);
        let data = total - 65536 - 32768;
        assert_eq!(seen, vec![(65536, data), (65536, data), (98304, data), (data, data)]);
    }

    #[test]
    fn synthetic_partition_image_container_verify_and_restore_roundtrip() {
        let dir = TempDir::new("roundtrip");
        let repo_path = dir.0.join("repo");
        let mut repo = Repo::init(&repo_path, Compression::Fast).unwrap();

        // Build a synthetic 256 KiB partition with 4 KiB clusters and 64 KiB blocks (4 blocks).
        // Block 0 [0..64K]: allocated data (boot/FS)
        // Block 1 [64K..128K]: unallocated garbage (should be skipped via bitmap!)
        // Block 2 [128K..192K]: allocated, with [144K..160K) belonging to an excluded file (should be zeroed!)
        // Block 3 [192K..256K]: allocated but all zeroes (should be elided as zero block!)
        let block_size = 64 * 1024u32;
        let total_bytes = 4 * block_size as u64;
        let mut disk = vec![0u8; total_bytes as usize];
        for (i, b) in disk[0..65536].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        disk[65536..131072].fill(0xDE); // unallocated garbage
        for (i, b) in disk[131072..196608].iter_mut().enumerate() {
            *b = ((i * 7 + 3) % 251) as u8;
        }
        // Block 3 remains all zeroes.

        // 64 clusters of 4 KiB:
        // clusters 0..16 allocated (0xFF, 0xFF)
        // clusters 16..32 unallocated (0x00, 0x00)
        // clusters 32..64 allocated (0xFF, 0xFF, 0xFF, 0xFF)
        let bm = ClusterBitmap {
            total_clusters: 64,
            cluster_size: 4096,
            file_area_offset: 0,
            bits: vec![0xFF, 0xFF, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF],
        };
        let excluded = vec![(144 * 1024, 160 * 1024)];
        let info = PartitionInfo {
            mount: "X:\\".into(),
            label: "TestVol".into(),
            filesystem: "NTFS".into(),
            style: "gpt".into(),
            disk_number: Some(1),
            partition_number: Some(2),
            size: total_bytes,
            sector_size: 512,
            cluster_size: 4096,
            ..Default::default()
        };
        let opts = ImageOptions {
            partition: info.clone(),
            total_bytes,
            block_size,
            used_clusters_only: true,
            vss: true,
            taken_ns: Some(1_700_000_000_000_000_000),
            ignore: Ignore::new(),
            excluded_files: 1,
            excluded_paths: Vec::new(),
            errors: Vec::new(),
        };

        let mut cursor = Cursor::new(&disk);
        let (id1, snap1, st1) =
            image_reader(&mut repo, &mut cursor, Some(&bm), &excluded, &opts, &mut |_| {}).unwrap();
        assert_eq!(st1.blocks_stored, 2); // Block 0 and Block 2
        assert_eq!(st1.unallocated_bytes, 65536);
        assert_eq!(st1.excluded_bytes, 16384);
        assert_eq!(st1.zero_bytes, 65536);
        assert!(snap1.is_partition() && snap1.is_image());

        // One file per run, named after the drive and time, holding only the
        // two stored blocks; nothing goes into chunks/.
        let name1 = snap1.container().unwrap().to_string();
        assert!(name1.starts_with("X-") && name1.ends_with(".btuimg"), "{name1}");
        let file1 = repo.image_path(&name1).unwrap();
        assert_eq!(fs::metadata(&file1).unwrap().len(), st1.bytes_stored);
        assert_eq!(repo.chunk_ids().unwrap().len(), 0);
        assert_eq!(snap1.image.as_ref().unwrap().block_count(), 2);
        // The file describes itself, so it can be restored without the repository.
        let inner = crate::container::ContainerReader::open(&file1).unwrap().snapshot().unwrap();
        assert_eq!(inner.partition, snap1.partition);

        // A second run writes a second, separate file.
        let mut cursor2 = Cursor::new(&disk);
        let opts2 = ImageOptions {
            taken_ns: Some(1_700_000_060_000_000_000),
            ..opts.clone()
        };
        let (_id2, snap2, st2) =
            image_reader(&mut repo, &mut cursor2, Some(&bm), &excluded, &opts2, &mut |_| {}).unwrap();
        assert_eq!(st2.blocks_stored, 2);
        let name2 = snap2.container().unwrap().to_string();
        assert_ne!(name1, name2);
        assert_eq!(repo.image_names().unwrap(), vec![name1.clone(), name2.clone()]);

        // Quick + full verify pass and see both image files.
        let vq = verify::verify(&mut repo, false, &mut |_, _| {}).unwrap();
        assert!(vq.ok() && vq.images == 2 && vq.unreferenced_images == 0, "{vq:?}");
        let vf = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
        assert!(vf.ok(), "{vf:?}");

        // Test restore verifies image blocks cleanly.
        let tr = testrestore::test_restore(&repo, &snap1, Some(10), None, false, &mut |_, _, _| {})
            .unwrap();
        assert!(tr.ok() && tr.checked == 2 && tr.identical == 2);

        // Restore to .img file and verify exact reconstructed bytes!
        let out_img = dir.0.join("restored.img");
        let (path, rstats) = restore_image_to_file(&repo, &snap1, &out_img, true, &mut |_| {}).unwrap();
        assert_eq!(path, out_img);
        assert_eq!(rstats.blocks, 2);
        assert_eq!(rstats.total_bytes, total_bytes);

        let restored = fs::read(&out_img).unwrap();
        assert_eq!(restored.len(), disk.len());
        // Expected disk: block 0 intact, block 1 zeroed, block 2 intact except [144K..160K) zeroed, block 3 zeroed.
        let mut expected = disk.clone();
        expected[65536..131072].fill(0);
        expected[144 * 1024..160 * 1024].fill(0);
        assert_eq!(restored, expected);

        // A damaged block shows in a full verify; a missing file in a quick one.
        let mut raw = fs::read(&file1).unwrap();
        raw[100] ^= 0xFF;
        fs::write(&file1, &raw).unwrap();
        let vq = verify::verify(&mut repo, false, &mut |_, _| {}).unwrap();
        assert!(vq.ok(), "the index is intact: {vq:?}");
        let vf = verify::verify(&mut repo, true, &mut |_, _| {}).unwrap();
        assert_eq!(vf.damaged_images.len(), 1, "{vf:?}");
        assert!(restore_image_to_file(&repo, &snap1, &dir.0.join("bad.img"), false, &mut |_| {}).is_err());
        raw[100] ^= 0xFF;
        fs::write(&file1, &raw).unwrap();
        fs::rename(&file1, file1.with_extension("moved")).unwrap();
        let vq = verify::verify(&mut repo, false, &mut |_, _| {}).unwrap();
        assert_eq!(vq.missing_images, vec![name1.clone()]);
        fs::rename(file1.with_extension("moved"), &file1).unwrap();

        // Forget 1 snapshot + prune deletes its image file only.
        let policy = forget::Policy { last: 1, ..Default::default() };
        let fg = forget::forget(&mut repo, &policy, false).unwrap();
        assert_eq!(fg.forgotten, 1);
        let pr = forget::prune(&mut repo, false, &mut |_, _| {}).unwrap();
        assert_eq!(pr.images_removed, 1);
        assert_eq!(repo.image_names().unwrap(), vec![name2.clone()]);

        // Deleting remaining snapshot and pruning frees its file too.
        let snaps = repo.snapshots().unwrap();
        assert_eq!(snaps.len(), 1);
        assert_ne!(snaps[0].0, id1);
        repo.delete_snapshot(&snaps[0].0).unwrap();
        let pr2 = forget::prune(&mut repo, false, &mut |_, _| {}).unwrap();
        assert_eq!(pr2.images_removed, 1);
        assert!(repo.image_names().unwrap().is_empty());
    }
}
