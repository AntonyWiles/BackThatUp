//! Whole disks: read stretches of a physical disk for a backup, and put a
//! disk backed up whole ([`DiskInfo::complete`]) back, onto a disk or into
//! a raw disk image file.
//!
//! A whole-disk backup holds every partition at its own offset and the
//! space around them (partition tables, boot code, EBRs). Restored, the
//! disk has the same partition table, disk and partition GUIDs (or MBR
//! signature) and offsets, so boot entries that name them still work.
//! On a disk of another size the GPT's backup copy is moved to the new
//! end and the headers are rewritten to match.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DISK_GEOMETRY_EX, FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_SET_SPARSE, FSCTL_UNLOCK_VOLUME,
    IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_UPDATE_PROPERTIES,
};

use crate::archive::{Archive, DiskInfo, Part, PartKind, Uncached, Version};
use crate::readback::{WriteLog, read_uncached};
use crate::error::{Error, IoCtx, Result};


const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const MIB: u64 = 1 << 20;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_device(path: &str, write: bool) -> Result<File> {
    let w = wide(path);
    let access = if write { GENERIC_READ | GENERIC_WRITE } else { GENERIC_READ };
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(Error::io(Path::new(path), std::io::Error::last_os_error()));
    }
    // SAFETY: an open handle we own; the File closes it.
    Ok(unsafe { File::from_raw_handle(h as RawHandle) })
}

/// Size and sector size of an open disk.
fn geometry(f: &File) -> Option<(u64, u32)> {
    let mut geo = vec![0u8; std::mem::size_of::<DISK_GEOMETRY_EX>()];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle() as HANDLE,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            null(),
            0,
            geo.as_mut_ptr().cast::<c_void>(),
            geo.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    let g = unsafe { std::ptr::read_unaligned(geo.as_ptr().cast::<DISK_GEOMETRY_EX>()) };
    Some((g.DiskSize as u64, g.Geometry.BytesPerSector.max(512)))
}

/// `\\.\PhysicalDriveN`.
pub fn drive_path(number: u32) -> String {
    format!(r"\\.\PhysicalDrive{number}")
}

/// A stretch of a physical disk, read like a file from 0 to its length.
/// Reads are widened to whole sectors, as disks need.
pub struct DiskRegion {
    file: File,
    path: String,
    base: u64,
    len: u64,
    pos: u64,
    sector: u64,
}

impl DiskRegion {
    pub fn open(number: u32, base: u64, len: u64) -> Result<DiskRegion> {
        let path = drive_path(number);
        let file = open_device(&path, false)?;
        let sector = geometry(&file).map_or(512, |g| u64::from(g.1));
        Ok(DiskRegion { file, path, base, len, pos: 0, sector })
    }
}

impl Read for DiskRegion {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len || out.is_empty() {
            return Ok(0);
        }
        let want = (out.len() as u64).min(self.len - self.pos);
        let from = self.base + self.pos;
        let s = self.sector;
        let a = from / s * s;
        let b = (from + want).div_ceil(s) * s;
        let mut buf = vec![0u8; (b - a) as usize];
        let mut done = 0usize;
        while done < buf.len() {
            let n = self.file.seek_read(&mut buf[done..], a + done as u64).map_err(|e| {
                std::io::Error::new(e.kind(), format!("{} at {:#x}: {e}", self.path, a + done as u64))
            })?;
            if n == 0 {
                break;
            }
            done += n;
        }
        let skip = (from - a) as usize;
        let n = (want as usize).min(done.saturating_sub(skip));
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("{} ends early", self.path)));
        }
        out[..n].copy_from_slice(&buf[skip..skip + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for DiskRegion {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if p < 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/// Where a disk restore writes.
pub trait DiskTarget {
    fn size(&self) -> u64;
    fn sector_size(&self) -> u32;
    /// Unwritten space already reads as zeroes (a new image file).
    fn fresh(&self) -> bool;
    fn write_at(&mut self, pos: u64, data: &[u8]) -> Result<()>;
    fn read_at(&mut self, pos: u64, len: usize) -> Result<Vec<u8>>;
    /// Make what was written reach the device.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
    /// Read what was written back off the device (not from a cache), to
    /// verify a restore.
    fn read_back(&mut self, pos: u64, len: usize) -> Result<Vec<u8>> {
        self.read_at(pos, len)
    }
    fn finish(&mut self) -> Result<()>;
    fn name(&self) -> String;
}

/// A new raw disk image file (sparse: space not written takes none).
pub struct ImageFile {
    file: File,
    path: PathBuf,
    size: u64,
    sector: u32,
    uncached: Option<Uncached>,
}

impl ImageFile {
    /// Refuses an existing file.
    pub fn create(path: &Path, size: u64, sector: u32) -> Result<ImageFile> {
        if let Some(d) = path.parent()
            && !d.as_os_str().is_empty()
        {
            std::fs::create_dir_all(d).ctx(d)?;
        }
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(path).ctx(path)?;
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                file.as_raw_handle() as HANDLE,
                FSCTL_SET_SPARSE,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            );
        }
        file.set_len(size).ctx(path)?;
        Ok(ImageFile { file, path: path.to_path_buf(), size, sector: sector.max(512), uncached: None })
    }
}

impl DiskTarget for ImageFile {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        self.sector
    }
    fn fresh(&self) -> bool {
        true
    }
    fn write_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
        let mut done = 0;
        while done < data.len() {
            done += self.file.seek_write(&data[done..], pos + done as u64).ctx(&self.path)?;
        }
        Ok(())
    }
    fn read_at(&mut self, pos: u64, len: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let mut done = 0;
        while done < len {
            let n = self.file.seek_read(&mut buf[done..], pos + done as u64).ctx(&self.path)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(buf)
    }
    fn flush(&mut self) -> Result<()> {
        self.file.sync_all().ctx(&self.path)
    }
    fn read_back(&mut self, pos: u64, len: usize) -> Result<Vec<u8>> {
        if self.uncached.is_none() {
            self.uncached = Some(Uncached::open(&self.path)?);
        }
        read_uncached(self.uncached.as_mut().expect("just opened"), pos, len)
    }
    fn finish(&mut self) -> Result<()> {
        self.file.sync_all().ctx(&self.path)
    }
    fn name(&self) -> String {
        self.path.display().to_string()
    }
}

/// A physical disk opened to be written whole. The volumes on it stay
/// locked and dismounted until it is dropped.
pub struct PhysicalDisk {
    file: File,
    number: u32,
    size: u64,
    sector: u32,
    locked: Vec<File>,
}

impl PhysicalDisk {
    /// `volumes`: device paths (`\\.\F:`, `\\?\Volume{...}`) of every
    /// mounted volume on the disk, locked and dismounted first so their
    /// sectors can be written.
    pub fn open(number: u32, volumes: &[String]) -> Result<PhysicalDisk> {
        let path = drive_path(number);
        let file = open_device(&path, true)?;
        let (size, sector) = geometry(&file)
            .ok_or_else(|| Error::Invalid(format!("could not read the size of disk {number}")))?;
        let mut locked = Vec::new();
        for v in volumes {
            let dev = v.trim_end_matches('\\');
            let f = open_device(dev, true)?;
            let h = f.as_raw_handle() as HANDLE;
            let mut returned = 0u32;
            let ok = unsafe { DeviceIoControl(h, FSCTL_LOCK_VOLUME, null(), 0, null_mut(), 0, &mut returned, null_mut()) };
            if ok == 0 {
                return Err(Error::Invalid(format!(
                    "could not lock {dev} on disk {number} (close any files open on it): {}",
                    std::io::Error::last_os_error()
                )));
            }
            unsafe { DeviceIoControl(h, FSCTL_DISMOUNT_VOLUME, null(), 0, null_mut(), 0, &mut returned, null_mut()) };
            locked.push(f);
        }
        Ok(PhysicalDisk { file, number, size, sector, locked })
    }
}

impl Drop for PhysicalDisk {
    fn drop(&mut self) {
        for f in self.locked.drain(..) {
            let mut returned = 0u32;
            unsafe {
                DeviceIoControl(
                    f.as_raw_handle() as HANDLE,
                    FSCTL_UNLOCK_VOLUME,
                    null(),
                    0,
                    null_mut(),
                    0,
                    &mut returned,
                    null_mut(),
                );
            }
        }
    }
}

impl DiskTarget for PhysicalDisk {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        self.sector
    }
    fn fresh(&self) -> bool {
        false
    }
    fn write_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
        let s = u64::from(self.sector);
        if !pos.is_multiple_of(s) || !(data.len() as u64).is_multiple_of(s) {
            // Disks take whole sectors: merge with what is there.
            let a = pos / s * s;
            let b = (pos + data.len() as u64).div_ceil(s) * s;
            let mut buf = self.read_at(a, (b - a) as usize)?;
            let at = (pos - a) as usize;
            buf[at..at + data.len()].copy_from_slice(data);
            return self.write_at(a, &buf);
        }
        let mut done = 0;
        while done < data.len() {
            done += self.file.seek_write(&data[done..], pos + done as u64).map_err(|e| {
                Error::Invalid(format!("disk {} at {:#x}: {e}", self.number, pos + done as u64))
            })?;
        }
        Ok(())
    }
    fn read_at(&mut self, pos: u64, len: usize) -> Result<Vec<u8>> {
        let s = u64::from(self.sector);
        let a = pos / s * s;
        let b = (pos + len as u64).div_ceil(s) * s;
        let mut buf = vec![0u8; (b - a) as usize];
        let mut done = 0;
        while done < buf.len() {
            let n = self
                .file
                .seek_read(&mut buf[done..], a + done as u64)
                .map_err(|e| Error::Invalid(format!("disk {} at {:#x}: {e}", self.number, a + done as u64)))?;
            if n == 0 {
                break;
            }
            done += n;
        }
        let at = (pos - a) as usize;
        Ok(buf[at..at + len].to_vec())
    }
    fn flush(&mut self) -> Result<()> {
        self.file
            .sync_all()
            .map_err(|e| Error::Invalid(format!("disk {}: {e}", self.number)))
    }
    fn finish(&mut self) -> Result<()> {
        self.file
            .sync_all()
            .map_err(|e| Error::Invalid(format!("disk {}: {e}", self.number)))?;
        // Have Windows read the new partition table.
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                self.file.as_raw_handle() as HANDLE,
                IOCTL_DISK_UPDATE_PROPERTIES,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            );
        }
        Ok(())
    }
    fn name(&self) -> String {
        format!("disk {}", self.number)
    }
}

/// How far a disk restore is.
#[derive(Debug, Clone, Default)]
pub struct DiskProgress {
    pub done: u64,
    pub total: u64,
    /// The part being written.
    pub part: String,
    /// Verify: bytes read back and checked (when done, all written).
    pub verified: u64,
    /// Shrunk volumes whose shadow copies are spoilt: where each starts
    /// and its shadow copy files, to delete once Windows has mounted it.
    pub stale: Vec<(u64, Vec<String>)>,
}

/// Why `disk` of a version can't go onto a target of `size` bytes with
/// `sector`-byte sectors; `None` when it can.
pub fn unfit(disk: &DiskInfo, size: u64, sector: u32) -> Option<String> {
    if !disk.complete {
        return Some("this backup does not hold the whole disk".into());
    }
    if disk.sector_size != 0 && sector != disk.sector_size {
        return Some(format!("it has {sector}-byte sectors; the backed-up disk had {}", disk.sector_size));
    }
    // GPT keeps a copy of its table after the last partition.
    let tail = if disk.style.eq_ignore_ascii_case("GPT") { 33 * u64::from(sector.max(512)) } else { 0 };
    let need = disk.used_end + tail;
    if size < need {
        return Some(format!("it is {size} bytes; this needs {need} at the least"));
    }
    None
}

/// Write disk `disk_id` of version `id` onto `target`. With `verify`,
/// every partition's data is read back and checked afterwards (before the
/// partition table is fitted to the disk, which changes it on purpose).
pub fn restore_disk(
    archive: &Archive,
    id: u32,
    disk_id: &str,
    target: &mut dyn DiskTarget,
    verify: bool,
    progress: &mut dyn FnMut(&DiskProgress),
) -> Result<DiskProgress> {
    let v = archive.version(id)?.clone();
    let disk = v
        .disks
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(disk_id))
        .ok_or_else(|| Error::Invalid(format!("backup {id} holds no disk {disk_id}")))?
        .clone();
    if let Some(why) = unfit(&disk, target.size(), target.sector_size()) {
        return Err(Error::Invalid(format!("{} can't take this disk: {why}", target.name())));
    }
    let size = target.size();
    let fresh = target.fresh();
    let mut parts: Vec<usize> = (0..v.parts.len()).filter(|&i| v.parts[i].disk.eq_ignore_ascii_case(&disk.id)).collect();
    parts.sort_by_key(|&i| v.parts[i].partition.offset);
    let clip = |p: u64, l: u64| -> u64 { l.min(size.saturating_sub(p)) };
    let mut st = DiskProgress {
        total: parts
            .iter()
            .map(|&i| {
                let p = &v.parts[i];
                p.data_bytes + if fresh { 0 } else { p.zeros.iter().map(|z| z.1 - z.0).sum::<u64>() }
            })
            .sum(),
        ..Default::default()
    };

    if !fresh {
        // Old tables at the end must not outlive the restore.
        let from = disk.used_end.max(size.saturating_sub(MIB));
        let zero = vec![0u8; (size - from) as usize];
        target.write_at(from, &zero)?;
    }
    let zero = vec![0u8; v.block_size.max(4096) as usize];
    let mut log = verify.then(WriteLog::new);
    for &i in &parts {
        let part = &v.parts[i];
        let base = part.partition.offset;
        st.part = part.name();
        let mut r = archive.part_reader(id, i)?;
        let blocks = r.blocks().to_vec();
        for (n, b) in blocks.iter().enumerate() {
            let at = base + b.offset;
            let len = clip(at, u64::from(b.length));
            if len == 0 {
                continue;
            }
            let data = crate::partition::BlockSource::read(&mut r, n)?;
            target.write_at(at, &data[..len as usize])?;
            if let Some(l) = log.as_mut() {
                l.data(at, &data[..len as usize]);
            }
            st.done += u64::from(b.length);
            progress(&st);
        }
        if !fresh {
            for &(s, e) in &part.zeros {
                let mut p = s;
                while p < e {
                    let n = (e - p).min(zero.len() as u64);
                    let len = clip(base + p, n);
                    if len > 0 {
                        target.write_at(base + p, &zero[..len as usize])?;
                        if let Some(l) = log.as_mut() {
                            l.zero(base + p, len);
                        }
                    }
                    p += n;
                    st.done += n;
                    progress(&st);
                }
            }
        }
    }
    if let Some(log) = &log {
        target.flush()?;
        st.part = "verifying".into();
        st.done = 0;
        st.total = log.bytes();
        progress(&st);
        let name = target.name();
        let r = log.check(
            &name,
            u64::from(v.block_size.max(4096)),
            &mut |p, n| target.read_back(p, n),
            &mut |d, t| {
                st.done = d;
                st.total = t;
                progress(&st);
            },
        );
        st.verified = r.into_result()?;
    }
    if disk.style.eq_ignore_ascii_case("GPT") {
        st.part = "partition table".into();
        progress(&st);
        fit_gpt(target)?;
    }
    target.finish()?;
    Ok(st)
}

/// Where a partition of a backed-up disk goes on the disk it is restored
/// to: `part` (an index into the version's parts) at `offset`, `size`
/// bytes long.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Placement {
    pub part: usize,
    pub offset: u64,
    pub size: u64,
}

/// `931.5 GiB`, `947 MiB`.
pub fn human_size(n: u64) -> String {
    const GIB: u64 = 1 << 30;
    if n >= GIB {
        format!("{:.1} GiB", n as f64 / GIB as f64)
    } else {
        format!("{} MiB", n.div_ceil(MIB))
    }
}

fn align_up(n: u64) -> u64 {
    n.div_ceil(MIB) * MIB
}

/// The partitions of disk `disk_id` in `v` (not the space around them),
/// in disk order.
pub fn disk_parts(v: &Version, disk_id: &str) -> Vec<usize> {
    let mut parts: Vec<usize> = (0..v.parts.len())
        .filter(|&i| v.parts[i].kind != PartKind::Gap && v.parts[i].disk.eq_ignore_ascii_case(disk_id))
        .collect();
    parts.sort_by_key(|&i| v.parts[i].partition.offset);
    parts
}

/// The partitions where they were.
pub fn original_layout(v: &Version, disk_id: &str) -> Vec<Placement> {
    disk_parts(v, disk_id)
        .into_iter()
        .map(|i| Placement { part: i, offset: v.parts[i].partition.offset, size: v.parts[i].total_bytes })
        .collect()
}

/// A partition whose filesystem a restore can shrink or grow: NTFS (not
/// a recovery partition, which stays as it is when fitting a disk).
pub fn can_resize(p: &Part) -> bool {
    p.kind == PartKind::Volume && p.partition.filesystem.trim().trim_end_matches('\0').eq_ignore_ascii_case("NTFS")
}

fn is_recovery(p: &Part) -> bool {
    let t = p.partition.partition_type.trim_matches(['{', '}']).to_ascii_lowercase();
    t == "de94bba4-06d1-4d40-a16a-bfd50179d6ac" || p.partition.partition_id.eq_ignore_ascii_case("27")
}

/// About the smallest a partition can be restored at: what its
/// filesystem uses and room to work, or its own size when it can't be
/// shrunk. The restore checks exactly, from the cluster bitmap.
pub fn min_part_size(p: &Part) -> u64 {
    if !can_resize(p) {
        return p.total_bytes;
    }
    // Two upper bounds on what it needs: all but its free clusters, and
    // the blocks the backup kept (stored or all-zero). Either can be
    // missing; the smaller one that is there counts. Excluded files
    // (zeroed, listed) are emptied by the shrink, so their clusters are
    // free too; without the list they are kept.
    let dropped = if p.zeroed_files.is_empty() { 0 } else { p.excluded_bytes };
    let mut used = p.total_bytes;
    if p.used_clusters_only && p.unallocated_bytes > 0 {
        used = used.min(p.total_bytes.saturating_sub(p.unallocated_bytes).saturating_sub(dropped));
    }
    let kept = p.data_bytes.saturating_add(p.zero_bytes).saturating_add(p.excluded_bytes - dropped);
    if p.blocks > 0 && kept > 0 {
        used = used.min(kept);
    }
    crate::ntfsresize::room(used, 512).min(p.total_bytes)
}

/// Where partitions on a disk of `size` bytes must end by.
pub fn usable_end(style: &str, size: u64, sector: u32) -> u64 {
    let ss = u64::from(sector.max(512));
    let end = if style.eq_ignore_ascii_case("GPT") {
        (size / ss).saturating_sub(33) * ss
    } else {
        size.min((1u64 << 32) * ss)
    };
    end / MIB * MIB
}

/// Lay the partitions of `disk_id` out with `sizes` (one per partition,
/// in disk order): those before the first one changed stay where they
/// were; the rest follow on, each at the next whole MiB.
pub fn pack(v: &Version, disk_id: &str, sizes: &[u64]) -> Vec<Placement> {
    let mut out = Vec::new();
    let mut changed = false;
    let mut cursor = 0u64;
    for (k, &i) in disk_parts(v, disk_id).iter().enumerate() {
        let p = &v.parts[i];
        let size = sizes.get(k).copied().unwrap_or(p.total_bytes);
        let offset = if changed { align_up(cursor) } else { p.partition.offset.max(cursor) };
        changed |= offset != p.partition.offset || size != p.total_bytes;
        out.push(Placement { part: i, offset, size });
        cursor = offset + size;
    }
    out
}

/// Shrink or grow the partitions that can be resized so the disk fills a
/// target of `size` bytes: each in proportion to its size, none below
/// what it holds. Others keep their sizes; recovery partitions too.
pub fn fit_layout(v: &Version, disk: &DiskInfo, size: u64, sector: u32) -> std::result::Result<Vec<Placement>, String> {
    let parts = disk_parts(v, &disk.id);
    let end = usable_end(&disk.style, size, sector);
    let flexible = |i: usize| can_resize(&v.parts[i]) && !is_recovery(&v.parts[i]);
    let Some(first) = parts.iter().position(|&i| flexible(i)) else {
        let l = original_layout(v, &disk.id);
        return match l.last() {
            Some(p) if p.offset + p.size > end => Err("none of its partitions can be resized".into()),
            _ => Ok(l),
        };
    };
    let start = v.parts[parts[first]].partition.offset;
    let fixed: u64 = parts[first..].iter().filter(|&&i| !flexible(i)).map(|&i| align_up(v.parts[i].total_bytes)).sum();
    let avail = end.saturating_sub(start).saturating_sub(fixed);
    let flex: Vec<usize> = parts[first..].iter().copied().filter(|&i| flexible(i)).collect();
    let mins: Vec<u64> = flex.iter().map(|&i| align_up(min_part_size(&v.parts[i]))).collect();
    let need: u64 = mins.iter().sum();
    if need > avail {
        let tail = size.saturating_sub(end).max(MIB);
        return Err(format!(
            "it needs {} at the least",
            human_size(start + fixed + need + tail)
        ));
    }
    // In proportion, pinning any that would go below their minimum.
    let mut sized: Vec<Option<u64>> = vec![None; flex.len()];
    loop {
        let left = avail - flex.iter().zip(&sized).filter_map(|(_, s)| *s).sum::<u64>();
        let weight: u64 = flex.iter().zip(&sized).filter(|(_, s)| s.is_none()).map(|(&i, _)| v.parts[i].total_bytes).sum();
        let mut pinned = false;
        let mut trial = sized.clone();
        for (k, &i) in flex.iter().enumerate() {
            if sized[k].is_none() {
                let s = (left as u128 * u128::from(v.parts[i].total_bytes) / u128::from(weight.max(1))) as u64 / MIB * MIB;
                if s < mins[k] {
                    sized[k] = Some(mins[k]);
                    pinned = true;
                } else {
                    trial[k] = Some(s);
                }
            }
        }
        if !pinned {
            sized = trial;
            break;
        }
    }
    let mut it = sized.into_iter();
    let sizes: Vec<u64> = parts
        .iter()
        .map(|&i| if parts[..first].contains(&i) || !flexible(i) { v.parts[i].total_bytes } else { it.next().flatten().unwrap_or(v.parts[i].total_bytes) })
        .collect();
    Ok(pack(v, &disk.id, &sizes))
}

/// Why `layout` can't go onto a target of `size` bytes, `sector`-byte
/// sectors; `None` when it can.
pub fn layout_unfit(v: &Version, disk: &DiskInfo, layout: &[Placement], size: u64, sector: u32) -> Option<String> {
    if layout == original_layout(v, &disk.id).as_slice() {
        return unfit(disk, size, sector);
    }
    if !disk.complete {
        return Some("this backup does not hold the whole disk".into());
    }
    if disk.sector_size != 0 && sector != disk.sector_size {
        return Some(format!("it has {sector}-byte sectors; the backed-up disk had {}", disk.sector_size));
    }
    let ss = u64::from(sector.max(512));
    let end = usable_end(&disk.style, size, sector);
    let mut prev = MIB.min(layout.first().map_or(0, |p| p.offset));
    for p in layout {
        let part = &v.parts[p.part];
        if p.offset % ss != 0 || p.size % ss != 0 || p.offset < prev {
            return Some(format!("{} is not placed on whole sectors after the one before it", part.name()));
        }
        if p.size < part.total_bytes && !can_resize(part) {
            return Some(format!("{} can't be shrunk ({} can't be resized)", part.name(), part.partition.filesystem));
        }
        if p.size < part.total_bytes && p.size < min_part_size(part) {
            return Some(format!("{} can't be shrunk below {}", part.name(), human_size(min_part_size(part))));
        }
        prev = p.offset + p.size;
    }
    if prev > end {
        return Some(format!(
            "the partitions need {}; it has room for {}",
            human_size(prev),
            human_size(end)
        ));
    }
    None
}

/// Write disk `disk_id` of version `id` onto `target` with its
/// partitions placed by `layout` (see [`fit_layout`]): moved, shrunk
/// (NTFS, rewritten on the way: see [`crate::ntfsresize`]) or grown (the
/// partition only: grow its filesystem once Windows has mounted it). The
/// partition table and boot sectors are changed to match. With the
/// partitions where they were this is [`restore_disk`].
pub fn restore_disk_laid_out(
    archive: &Archive,
    id: u32,
    disk_id: &str,
    layout: &[Placement],
    target: &mut dyn DiskTarget,
    verify: bool,
    progress: &mut dyn FnMut(&DiskProgress),
) -> Result<DiskProgress> {
    let v = archive.version(id)?.clone();
    let disk = v
        .disks
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(disk_id))
        .ok_or_else(|| Error::Invalid(format!("backup {id} holds no disk {disk_id}")))?
        .clone();
    if layout == original_layout(&v, &disk.id).as_slice() {
        return restore_disk(archive, id, disk_id, target, verify, progress);
    }
    let mut placed: Vec<usize> = layout.iter().map(|p| p.part).collect();
    placed.sort_unstable();
    let mut all = disk_parts(&v, &disk.id);
    all.sort_unstable();
    if placed != all {
        return Err(Error::Invalid("the layout must place every partition of the disk once".into()));
    }
    if let Some(why) = layout_unfit(&v, &disk, layout, target.size(), target.sector_size()) {
        return Err(Error::Invalid(format!("{} can't take this disk: {why}", target.name())));
    }
    let size = target.size();
    let ss = u64::from(target.sector_size());
    let fresh = target.fresh();
    let gpt = disk.style.eq_ignore_ascii_case("GPT");
    let head = (0..v.parts.len())
        .find(|&i| v.parts[i].kind == PartKind::Gap && v.parts[i].disk.eq_ignore_ascii_case(&disk.id) && v.parts[i].partition.offset == 0)
        .ok_or_else(|| Error::Invalid("the backup holds no partition table for this disk".into()))?;
    if !gpt {
        let mut r = archive.part_reader(id, head)?;
        let mut mbr = vec![0u8; 512];
        r.read_exact(&mut mbr).ctx(Path::new("partition table"))?;
        if (0..4).any(|k| matches!(mbr[446 + 16 * k + 4], 0x05 | 0x0F | 0x85)) {
            return Err(Error::Invalid(
                "this MBR disk has logical partitions; it can only be restored with its partitions where they were".into(),
            ));
        }
    }

    // Each partition's data, shrunk where it is smaller (planned now, so
    // a volume that can't be shrunk fails before anything is written).
    enum Src {
        Plain(Box<crate::archive::VersionReader>),
        Shrunk(Box<crate::ntfsresize::Shrunk<crate::archive::VersionReader>>),
    }
    let mut st = DiskProgress::default();
    let mut srcs = Vec::new();
    for pl in layout {
        let part = &v.parts[pl.part];
        let r = archive.part_reader(id, pl.part)?;
        if pl.size < part.total_bytes {
            st.part = format!("planning how to shrink {}", part.name());
            progress(&st);
            let s = crate::ntfsresize::shrink(r, part.total_bytes, pl.size, v.block_size, &part.zeroed_files)
                .map_err(|e| Error::Invalid(format!("{}: {e}", part.name())))?;
            if !s.stale.is_empty() {
                st.stale.push((pl.offset, s.stale.clone()));
            }
            srcs.push(Src::Shrunk(Box::new(s)));
        } else {
            srcs.push(Src::Plain(Box::new(r)));
        }
    }
    let mut head_r = archive.part_reader(id, head)?;
    let head_end = layout.iter().map(|p| p.offset).min().unwrap_or(0);
    let blocks_of = |s: &dyn crate::partition::BlockSource| (0..s.len()).map(|i| u64::from(s.block(i).1)).sum::<u64>();
    let zeros_of = |p: &Part| if fresh { 0 } else { p.zeros.iter().map(|z| z.1 - z.0).sum::<u64>() };
    st.total = blocks_of(&head_r) + zeros_of(&v.parts[head]);
    for (pl, s) in layout.iter().zip(&srcs) {
        st.total += match s {
            Src::Plain(r) => blocks_of(r.as_ref()) + zeros_of(&v.parts[pl.part]),
            Src::Shrunk(s) => blocks_of(s.as_ref()),
        };
    }

    let new_end = layout.iter().map(|p| p.offset + p.size).max().unwrap_or(0);
    if !fresh {
        let from = new_end.max(size.saturating_sub(MIB));
        target.write_at(from, &vec![0u8; (size - from) as usize])?;
    }
    let mut log = verify.then(WriteLog::new);
    let zero = vec![0u8; v.block_size.max(4096) as usize];
    // Write a part's blocks (and its zeroed ranges) at `base`, nothing at
    // or past `limit`.
    let mut put = |src: &mut dyn crate::partition::BlockSource,
                   zeros: &[(u64, u64)],
                   base: u64,
                   limit: u64,
                   st: &mut DiskProgress,
                   target: &mut dyn DiskTarget|
     -> Result<()> {
        for n in 0..src.len() {
            let (off, len) = src.block(n);
            let at = base + off;
            let keep = u64::from(len).min(limit.saturating_sub(at));
            if keep > 0 {
                let data = src.read(n)?;
                target.write_at(at, &data[..keep as usize])?;
                if let Some(l) = log.as_mut() {
                    l.data(at, &data[..keep as usize]);
                }
            }
            st.done += u64::from(len);
            progress(st);
        }
        if !fresh {
            for &(s, e) in zeros {
                let mut p = s;
                while p < e {
                    let n = (e - p).min(zero.len() as u64);
                    let keep = n.min(limit.saturating_sub(base + p));
                    if keep > 0 {
                        target.write_at(base + p, &zero[..keep as usize])?;
                        if let Some(l) = log.as_mut() {
                            l.zero(base + p, keep);
                        }
                    }
                    p += n;
                    st.done += n;
                    progress(st);
                }
            }
        }
        Ok(())
    };
    st.part = "partition table".into();
    put(&mut head_r, &v.parts[head].zeros, 0, head_end, &mut st, target)?;
    for (pl, s) in layout.iter().zip(srcs.iter_mut()) {
        st.part = v.parts[pl.part].name();
        let limit = pl.offset + pl.size;
        match s {
            Src::Plain(r) => put(r.as_mut(), &v.parts[pl.part].zeros, pl.offset, limit, &mut st, target)?,
            Src::Shrunk(s) => put(s.as_mut(), &[], pl.offset, limit, &mut st, target)?,
        }
    }
    drop(put);
    if let Some(log) = &log {
        target.flush()?;
        st.part = "verifying".into();
        st.done = 0;
        st.total = log.bytes();
        progress(&st);
        let name = target.name();
        let r = log.check(
            &name,
            u64::from(v.block_size.max(4096)),
            &mut |p, n| target.read_back(p, n),
            &mut |d, t| {
                st.done = d;
                st.total = t;
                progress(&st);
            },
        );
        st.verified = r.into_result()?;
    }
    st.part = "partition table".into();
    progress(&st);
    let moves: Vec<(u64, u64, u64)> =
        layout.iter().map(|p| (v.parts[p.part].partition.offset, p.offset, p.size)).collect();
    retable(target, gpt, ss, &moves)?;
    for p in layout {
        if p.offset != v.parts[p.part].partition.offset {
            fix_boot_sectors(target, p.offset, ss)?;
        }
    }
    if gpt {
        fit_gpt(target)?;
    }
    target.finish()?;
    Ok(st)
}

/// Point the partition table's entries at their new places: `moves` are
/// `(old offset, new offset, new size)`.
fn retable(t: &mut dyn DiskTarget, gpt: bool, ss: u64, moves: &[(u64, u64, u64)]) -> Result<()> {
    let bad = |why: &str| Error::Corrupt(format!("the restored partition table: {why}"));
    let find = |first_lba: u64| moves.iter().find(|m| m.0 == first_lba * ss);
    if !gpt {
        let mut mbr = t.read_at(0, 512)?;
        if mbr[510] != 0x55 || mbr[511] != 0xAA {
            return Err(bad("no MBR"));
        }
        for k in 0..4 {
            let e = 446 + 16 * k;
            if mbr[e + 4] == 0 {
                continue;
            }
            let start = u64::from(u32::from_le_bytes(mbr[e + 8..e + 12].try_into().expect("4")));
            if let Some(&(_, off, size)) = find(start) {
                let (s, n) = (off / ss, size / ss);
                if s + n > u64::from(u32::MAX) {
                    return Err(bad("a partition ends past what MBR can name"));
                }
                mbr[e + 8..e + 12].copy_from_slice(&(s as u32).to_le_bytes());
                mbr[e + 12..e + 16].copy_from_slice(&(n as u32).to_le_bytes());
            }
        }
        return t.write_at(0, &mbr);
    }
    let mut hdr = t.read_at(ss, ss as usize)?;
    if &hdr[..8] != b"EFI PART" {
        return Err(bad("no GPT header"));
    }
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().expect("4"));
    let u64_at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8"));
    let hsize = u32_at(&hdr, 12) as usize;
    let entries_lba = u64_at(&hdr, 72);
    let count = u64::from(u32_at(&hdr, 80));
    let esize = u64::from(u32_at(&hdr, 84));
    if !(92..=ss as usize).contains(&hsize) || esize < 128 || count == 0 || count * esize > 16 * MIB {
        return Err(bad("odd header"));
    }
    let mut entries = t.read_at(entries_lba * ss, (count * esize) as usize)?;
    for i in 0..count as usize {
        let e = i * esize as usize;
        if entries[e..e + 16].iter().all(|&b| b == 0) {
            continue;
        }
        if let Some(&(_, off, size)) = find(u64_at(&entries, e + 32)) {
            entries[e + 32..e + 40].copy_from_slice(&(off / ss).to_le_bytes());
            entries[e + 40..e + 48].copy_from_slice(&((off + size) / ss - 1).to_le_bytes());
        }
    }
    hdr[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
    hdr[16..20].fill(0);
    let c = crc32(&hdr[..hsize]);
    hdr[16..20].copy_from_slice(&c.to_le_bytes());
    t.write_at(entries_lba * ss, &entries)?;
    t.write_at(ss, &hdr)
}

/// A moved NTFS or FAT volume's boot sectors name where it starts
/// ("hidden sectors"): set it to `offset`.
fn fix_boot_sectors(t: &mut dyn DiskTarget, offset: u64, ss: u64) -> Result<()> {
    let Ok(lba) = u32::try_from(offset / ss) else { return Ok(()) };
    let mut b = t.read_at(offset, 512)?;
    if b[510] != 0x55 || b[511] != 0xAA {
        return Ok(());
    }
    let bps = u64::from(u16::from_le_bytes([b[0x0B], b[0x0C]]));
    let mut copies = vec![0u64];
    if &b[3..11] == b"NTFS    " {
        copies.push(u64::from_le_bytes(b[0x28..0x30].try_into().expect("8")) * bps);
    } else if &b[0x52..0x5A] == b"FAT32   " {
        copies.push(u64::from(u16::from_le_bytes([b[0x32], b[0x33]])) * bps);
    } else if &b[0x36..0x39] != b"FAT" {
        return Ok(());
    }
    for at in copies {
        if at != 0 {
            b = t.read_at(offset + at, 512)?;
            if b[510] != 0x55 || b[511] != 0xAA {
                continue;
            }
        }
        b[0x1C..0x20].copy_from_slice(&lba.to_le_bytes());
        t.write_at(offset + at, &b)?;
    }
    Ok(())
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

/// Point a GPT at the end of the disk it is now on: the primary header's
/// backup and last usable sectors, a fresh backup table and header, and
/// the protective MBR's size.
pub fn fit_gpt(t: &mut dyn DiskTarget) -> Result<()> {
    let ss = u64::from(t.sector_size());
    let bad = |why: &str| Error::Corrupt(format!("the restored partition table: {why}"));
    let mut hdr = t.read_at(ss, ss as usize)?;
    if &hdr[..8] != b"EFI PART" {
        return Err(bad("no GPT header"));
    }
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().expect("4"));
    let u64_at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8"));
    let hsize = u32_at(&hdr, 12) as usize;
    if !(92..=ss as usize).contains(&hsize) {
        return Err(bad("odd header size"));
    }
    let entries_lba = u64_at(&hdr, 72);
    let count = u64::from(u32_at(&hdr, 80));
    let esize = u64::from(u32_at(&hdr, 84));
    if esize < 128 || count == 0 || count * esize > 16 * MIB {
        return Err(bad("odd entry table"));
    }
    let esectors = (count * esize).div_ceil(ss);
    let entries = t.read_at(entries_lba * ss, (esectors * ss) as usize)?;
    if crc32(&entries[..(count * esize) as usize]) != u32_at(&hdr, 88) {
        return Err(bad("the entry table does not match its checksum"));
    }
    let last = t.size() / ss - 1;
    let backup_entries = last - esectors;
    let last_usable = backup_entries - 1;
    for i in 0..count as usize {
        let e = &entries[i * esize as usize..];
        if e[..16].iter().any(|&b| b != 0) && u64_at(e, 40) > last_usable {
            return Err(bad("a partition ends past the end of the disk"));
        }
    }
    let seal = |h: &mut Vec<u8>| {
        h[16..20].fill(0);
        let c = crc32(&h[..hsize]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
    };
    hdr[32..40].copy_from_slice(&last.to_le_bytes());
    hdr[48..56].copy_from_slice(&last_usable.to_le_bytes());
    seal(&mut hdr);
    let mut back = hdr.clone();
    back[24..32].copy_from_slice(&last.to_le_bytes());
    back[32..40].copy_from_slice(&1u64.to_le_bytes());
    back[72..80].copy_from_slice(&backup_entries.to_le_bytes());
    seal(&mut back);
    t.write_at(backup_entries * ss, &entries)?;
    t.write_at(last * ss, &back)?;
    t.write_at(ss, &hdr)?;

    let mut mbr = t.read_at(0, ss as usize)?;
    if mbr[510] == 0x55 && mbr[511] == 0xAA && mbr[446 + 4] == 0xEE {
        let n = last.min(u64::from(u32::MAX)) as u32;
        mbr[446 + 12..446 + 16].copy_from_slice(&n.to_le_bytes());
        t.write_at(0, &mbr)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk in memory.
    struct Mem(Vec<u8>, u32);

    impl DiskTarget for Mem {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn sector_size(&self) -> u32 {
            self.1
        }
        fn fresh(&self) -> bool {
            false
        }
        fn write_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
            self.0[pos as usize..pos as usize + data.len()].copy_from_slice(data);
            Ok(())
        }
        fn read_at(&mut self, pos: u64, len: usize) -> Result<Vec<u8>> {
            Ok(self.0[pos as usize..pos as usize + len].to_vec())
        }
        fn finish(&mut self) -> Result<()> {
            Ok(())
        }
        fn name(&self) -> String {
            "memory".into()
        }
    }

    /// Drops the third data write after 1 MiB (a partition block).
    struct Lossy(Mem, u32);

    impl DiskTarget for Lossy {
        fn size(&self) -> u64 {
            self.0.size()
        }
        fn sector_size(&self) -> u32 {
            self.0.sector_size()
        }
        fn fresh(&self) -> bool {
            false
        }
        fn write_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
            if (MIB..3 * MIB).contains(&pos) && data.iter().any(|&b| b != 0) {
                self.1 += 1;
                if self.1 == 3 {
                    return Ok(());
                }
            }
            self.0.write_at(pos, data)
        }
        fn read_at(&mut self, pos: u64, len: usize) -> Result<Vec<u8>> {
            self.0.read_at(pos, len)
        }
        fn finish(&mut self) -> Result<()> {
            Ok(())
        }
        fn name(&self) -> String {
            "lossy".into()
        }
    }

    /// A GPT disk of `sectors` 512-byte sectors with one partition.
    pub(crate) fn gpt_disk(sectors: u64, part: (u64, u64)) -> Vec<u8> {
        gpt_disk_n(sectors, &[part])
    }

    /// The same with several partitions.
    fn gpt_disk_n(sectors: u64, parts: &[(u64, u64)]) -> Vec<u8> {
        let ss = 512usize;
        let mut d = vec![0u8; sectors as usize * ss];
        let last = sectors - 1;
        let mut e = vec![0u8; 128 * 128];
        for (k, part) in parts.iter().enumerate() {
            let x = &mut e[k * 128..];
            x[..16].copy_from_slice(&[0xAA; 16]);
            x[16..32].copy_from_slice(&[0xB0 + k as u8; 16]);
            x[32..40].copy_from_slice(&part.0.to_le_bytes());
            x[40..48].copy_from_slice(&part.1.to_le_bytes());
        }
        let ecrc = crc32(&e);
        let mut h = vec![0u8; ss];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&1u64.to_le_bytes());
        h[32..40].copy_from_slice(&last.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(last - 33).to_le_bytes());
        h[56..72].copy_from_slice(&[0xCC; 16]);
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&ecrc.to_le_bytes());
        let c = crc32(&h[..92]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
        d[ss..2 * ss].copy_from_slice(&h);
        d[2 * ss..2 * ss + e.len()].copy_from_slice(&e);
        d[446 + 4] = 0xEE;
        d[446 + 12..446 + 16].copy_from_slice(&((last.min(u32::MAX as u64)) as u32).to_le_bytes());
        d[510] = 0x55;
        d[511] = 0xAA;
        d
    }

    fn check_gpt(d: &[u8]) {
        let ss = 512usize;
        let last = d.len() as u64 / 512 - 1;
        let h = &d[ss..2 * ss];
        let mut z = h[..92].to_vec();
        z[16..20].fill(0);
        assert_eq!(crc32(&z).to_le_bytes(), h[16..20], "primary header crc");
        assert_eq!(u64::from_le_bytes(h[32..40].try_into().unwrap()), last);
        assert_eq!(u64::from_le_bytes(h[48..56].try_into().unwrap()), last - 33);
        let b = &d[last as usize * ss..];
        assert_eq!(&b[..8], b"EFI PART");
        assert_eq!(u64::from_le_bytes(b[24..32].try_into().unwrap()), last);
        assert_eq!(u64::from_le_bytes(b[32..40].try_into().unwrap()), 1);
        let be = u64::from_le_bytes(b[72..80].try_into().unwrap()) as usize;
        assert_eq!(be as u64, last - 32);
        assert_eq!(&d[be * ss..be * ss + 128 * 128], &d[2 * ss..2 * ss + 128 * 128]);
        let mut z = b[..92].to_vec();
        z[16..20].fill(0);
        assert_eq!(crc32(&z).to_le_bytes(), b[16..20], "backup header crc");
        assert_eq!(u32::from_le_bytes(d[458..462].try_into().unwrap()) as u64, last);
    }

    #[test]
    fn gpt_moves_to_the_end_of_a_larger_disk() {
        let src = gpt_disk(4096, (2048, 3000));
        let mut big = Mem(vec![0u8; 8192 * 512], 512);
        big.0[..src.len()].copy_from_slice(&src);
        fit_gpt(&mut big).unwrap();
        check_gpt(&big.0);
        // On a same-size disk the primary table stays as it was.
        let mut same = Mem(src.clone(), 512);
        fit_gpt(&mut same).unwrap();
        check_gpt(&same.0);
        assert_eq!(same.0[..34 * 512], src[..34 * 512]);
    }

    #[test]
    fn gpt_refuses_a_disk_too_small_for_its_partitions() {
        let src = gpt_disk(8192, (2048, 6000));
        let mut small = Mem(src[..5000 * 512].to_vec(), 512);
        assert!(fit_gpt(&mut small).is_err());
        let mut ok = Mem(src[..6100 * 512].to_vec(), 512);
        fit_gpt(&mut ok).unwrap();
        check_gpt(&ok.0);
    }

    #[test]
    fn partitions_move_and_the_table_follows() {
        let dir = std::env::temp_dir().join(format!("btu-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 8 MiB GPT disk: P1 at 1 MiB and P2 at 3 MiB, 1 MiB each.
        let mut d = gpt_disk_n(16384, &[(2048, 4095), (6144, 8191)]);
        for (i, b) in d[MIB as usize..2 * MIB as usize].iter_mut().enumerate() {
            *b = (i % 251) as u8 | 1;
        }
        for (i, b) in d[3 * MIB as usize..4 * MIB as usize].iter_mut().enumerate() {
            *b = (i % 241) as u8 | 0x80;
        }
        let mut m = Mem(d, 512);
        fit_gpt(&mut m).unwrap();
        let d = m.0;
        let parts = [(0, MIB, false), (MIB, MIB, true), (2 * MIB, MIB, false), (3 * MIB, MIB, true), (4 * MIB, 4 * MIB, false)];
        let p = dir.join("M.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let v = backup_disk(&mut a, &d, &parts, false);
        drop(a);
        let a = Archive::open(&p).unwrap();
        let orig = original_layout(&v, "disk-1");
        assert_eq!(orig.iter().map(|p| p.offset).collect::<Vec<_>>(), vec![MIB, 3 * MIB]);
        // P2 next to P1 and twice the size (growing leaves its data as is).
        let layout = vec![orig[0], Placement { part: orig[1].part, offset: 2 * MIB, size: 2 * MIB }];
        let mut t = Mem(vec![0x5Au8; 6 * MIB as usize], 512);
        restore_disk_laid_out(&a, v.id, "disk-1", &layout, &mut t, true, &mut |_| {}).unwrap();
        assert_eq!(t.0[MIB as usize..2 * MIB as usize], d[MIB as usize..2 * MIB as usize], "P1 stays");
        assert_eq!(t.0[2 * MIB as usize..3 * MIB as usize], d[3 * MIB as usize..4 * MIB as usize], "P2 moved");
        check_gpt(&t.0);
        let e = &t.0[1024 + 128..1024 + 256];
        assert_eq!(u64::from_le_bytes(e[32..40].try_into().unwrap()), 4096);
        assert_eq!(u64::from_le_bytes(e[40..48].try_into().unwrap()), 8191);
        // A layout past the end, or one that shrinks what can't shrink, is refused.
        let mut small = Mem(vec![0u8; 3 * MIB as usize], 512);
        assert!(restore_disk_laid_out(&a, v.id, "disk-1", &layout, &mut small, false, &mut |_| {}).is_err());
        let shrunk = vec![orig[0], Placement { part: orig[1].part, offset: 2 * MIB, size: MIB / 2 }];
        assert!(layout_unfit(&v, &v.disks[0], &shrunk, 6 * MIB, 512).unwrap().contains("can't be shrunk"));
        drop(a);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fits_a_windows_disk_onto_a_smaller_one() {
        const GIB: u64 = 1 << 30;
        let part = |off: u64, size: u64, fs: &str, ty: &str, unalloc: u64| {
            let mut p = Part::default();
            p.kind = if fs.is_empty() { PartKind::Raw } else { PartKind::Volume };
            p.disk = "d".into();
            p.partition.offset = off;
            p.partition.size = size;
            p.partition.filesystem = fs.into();
            p.partition.partition_type = ty.into();
            p.total_bytes = size;
            p.used_clusters_only = true;
            p.unallocated_bytes = unalloc;
            p
        };
        let size = 1_000_204_886_016u64; // 931.5 GiB
        let rec = 947 * MIB;
        let c_off = 117 * MIB;
        let c = size - 33 * 512 - rec - c_off;
        let c = c / MIB * MIB;
        let mut v = crate::archive::Version::test_value(true);
        v.parts = vec![
            part(MIB, 100 * MIB, "FAT32", "c12a7328-f81f-11d2-ba4b-00a0c93ec93b", 0),
            part(101 * MIB, 16 * MIB, "", "e3c9e316-0b5c-4db8-817d-f92df00215ae", 0),
            part(c_off, c, "NTFS", "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7", c - 316 * GIB),
            part(c_off + c, rec, "NTFS", "de94bba4-06d1-4d40-a16a-bfd50179d6ac", 0),
        ];
        let disk = DiskInfo {
            id: "d".into(),
            style: "GPT".into(),
            size,
            sector_size: 512,
            complete: true,
            used_end: c_off + c + rec,
            ..Default::default()
        };
        let target = 512 * GIB;
        assert!(unfit(&disk, target, 512).is_some(), "as it was, it doesn't fit");
        let l = fit_layout(&v, &disk, target, 512).unwrap();
        assert!(layout_unfit(&v, &disk, &l, target, 512).is_none());
        // EFI and MSR where they were; C: shrunk to fill; recovery after it.
        assert_eq!((l[0].offset, l[0].size), (MIB, 100 * MIB));
        assert_eq!((l[1].offset, l[1].size), (101 * MIB, 16 * MIB));
        assert_eq!(l[2].offset, c_off);
        assert_eq!(l[3].size, rec);
        assert_eq!(l[3].offset, l[2].offset + l[2].size);
        assert!(l[3].offset + rec <= usable_end("GPT", target, 512));
        assert!(usable_end("GPT", target, 512) - (l[3].offset + rec) < MIB, "fills the disk");
        // A bigger disk: C: grows.
        let big = fit_layout(&v, &disk, 2000 * GIB, 512).unwrap();
        assert!(big[2].size > c);
        // Too small for what C: holds.
        assert!(fit_layout(&v, &disk, 300 * GIB, 512).unwrap_err().contains("at the least"));
        // No free-cluster count recorded: what the backup kept is the bound.
        let mut w = v.clone();
        w.parts[2].used_clusters_only = false;
        w.parts[2].unallocated_bytes = 0;
        w.parts[2].partition.filesystem = "NTFS ".into();
        assert!(fit_layout(&w, &disk, target, 512).unwrap_err().contains("at the least"));
        w.parts[2].blocks = 1000;
        w.parts[2].data_bytes = 316 * GIB;
        w.parts[2].zero_bytes = 2 * GIB;
        w.parts[2].excluded_bytes = 20 * GIB;
        let l = fit_layout(&w, &disk, target, 512).unwrap();
        assert!(layout_unfit(&w, &disk, &l, target, 512).is_none());
        assert!(min_part_size(&w.parts[2]) < 350 * GIB);
        // 600 GiB allocated, 280 GiB of it excluded files (listed): those
        // don't count; without the list they do.
        let mut x = v.clone();
        x.parts[2].unallocated_bytes = c - 600 * GIB;
        x.parts[2].excluded_bytes = 280 * GIB;
        assert!(fit_layout(&x, &disk, target, 512).unwrap_err().contains("at the least"));
        x.parts[2].zeroed_files = vec!["Users/me/big.vhdx".into()].into();
        let l = fit_layout(&x, &disk, target, 512).unwrap();
        assert!(layout_unfit(&x, &disk, &l, target, 512).is_none());
        assert!(min_part_size(&x.parts[2]) < 330 * GIB);
    }

    #[test]
    fn fit_checks_size_and_sectors() {
        let d = DiskInfo {
            id: "x".into(),
            style: "GPT".into(),
            size: 1000 * MIB,
            sector_size: 512,
            complete: true,
            used_end: 900 * MIB,
            ..Default::default()
        };
        assert!(unfit(&d, 900 * MIB, 512).is_some());
        assert!(unfit(&d, 901 * MIB, 512).is_none());
        assert!(unfit(&d, 2000 * MIB, 4096).is_some());
        assert!(unfit(&DiskInfo { complete: false, ..d }, 2000 * MIB, 512).is_some());
    }

    fn opts(mount: &str, offset: u64, total: u64) -> crate::partition::ImageOptions {
        crate::partition::ImageOptions {
            partition: crate::snapshot::PartitionInfo {
                mount: mount.into(),
                offset,
                size: total,
                ..Default::default()
            },
            total_bytes: total,
            block_size: 64 * 1024,
            used_clusters_only: false,
            vss: true,
            taken_ns: None,
            ignore: crate::ignore::Ignore::new(),
            excluded_files: 0,
            excluded_paths: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// Back up `d` as gaps and partitions at `parts` (offset, length,
    /// volume?), whole.
    fn backup_disk(a: &mut Archive, d: &[u8], parts: &[(u64, u64, bool)], full: bool) -> crate::archive::Version {
        use crate::archive::PartKind;
        let mut b = a.begin(crate::object::Compression::Fast, full, None).unwrap();
        for (n, &(o, l, vol)) in parts.iter().enumerate() {
            let kind = if vol { PartKind::Volume } else { PartKind::Gap };
            let mut r = std::io::Cursor::new(d[o as usize..(o + l) as usize].to_vec());
            b.add(kind, "disk-1", &mut r, None, &[], &opts(&format!("P{n}"), o, l), &mut |_| {}).unwrap();
        }
        let used_end = parts.iter().filter(|p| p.2).map(|p| p.0 + p.1).max().unwrap();
        b.finish(vec![DiskInfo {
            id: "disk-1".into(),
            style: "GPT".into(),
            size: d.len() as u64,
            sector_size: 512,
            complete: true,
            used_end,
            ..Default::default()
        }])
        .unwrap()
    }

    #[test]
    fn a_whole_disk_comes_back_on_a_bigger_used_disk_and_as_an_image() {
        let dir = std::env::temp_dir().join(format!("btu-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 4 MiB GPT disk: partitions at 1 MiB (1 MiB) and 2 MiB (1 MiB).
        let sectors = 8192u64;
        let mut d = gpt_disk(sectors, (2048, 6143));
        for (i, b) in d[MIB as usize..3 * MIB as usize].iter_mut().enumerate() {
            // A zero 64 KiB block every 4 keeps zeroes in the data.
            if (i / 65536) % 4 != 1 {
                *b = (i % 253) as u8 | 1;
            }
        }
        // The source's own backup table at its end.
        let mut m = Mem(d.clone(), 512);
        fit_gpt(&mut m).unwrap();
        let d = m.0;
        let parts = [(0, MIB, false), (MIB, MIB, true), (2 * MIB, MIB, true), (3 * MIB, MIB, false)];
        let p = dir.join("D.btu");
        let mut a = Archive::open_for_backup(&p).unwrap();
        let v1 = backup_disk(&mut a, &d, &parts, false);
        assert!(v1.full);
        assert_eq!(v1.parts.len(), 4);
        assert_eq!(v1.volumes(), vec![1, 2]);
        // Nothing changed: the second backup shares every block.
        let v2 = backup_disk(&mut a, &d, &parts, false);
        assert!(!v2.full);
        assert_eq!(v2.new_blocks, 0);
        assert!(a.verify(true, &mut |_, _| {}).unwrap().ok());
        drop(a);
        let a = Archive::open(&p).unwrap();
        // Each volume reads back alone.
        let mut out = Vec::new();
        a.part_reader(2, 2).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out, d[2 * MIB as usize..3 * MIB as usize]);

        // A bigger disk full of old data.
        let mut big = Mem(vec![0x5Au8; 8 * MIB as usize], 512);
        restore_disk(&a, 2, "disk-1", &mut big, true, &mut |_| {}).unwrap();
        // The primary header and protective MBR now name the bigger disk.
        assert_eq!(big.0[..446], d[..446], "boot code");
        assert_eq!(big.0[1024..3 * MIB as usize], d[1024..3 * MIB as usize], "table and partitions");
        check_gpt(&big.0);

        // A sparse image the same size as the disk: byte for byte.
        let img = dir.join("D.img");
        let mut f = ImageFile::create(&img, d.len() as u64, 512).unwrap();
        restore_disk(&a, 2, "disk-1", &mut f, true, &mut |_| {}).unwrap();
        drop(f);
        assert_eq!(std::fs::read(&img).unwrap(), d);
        assert!(ImageFile::create(&img, 1, 512).is_err(), "never overwrites");

        // A disk that silently loses one write: verify catches it, and a
        // restore without verify doesn't notice.
        let mut lossy = Lossy(Mem(vec![0x5Au8; 8 * MIB as usize], 512), 0);
        let e = restore_disk(&a, 2, "disk-1", &mut lossy, true, &mut |_| {}).unwrap_err().to_string();
        assert!(e.contains("differ from the backup"), "{e}");
        let mut lossy = Lossy(Mem(vec![0x5Au8; 8 * MIB as usize], 512), 0);
        restore_disk(&a, 2, "disk-1", &mut lossy, false, &mut |_| {}).unwrap();

        // Too small for the second partition.
        let mut small = Mem(vec![0u8; 2 * MIB as usize], 512);
        assert!(restore_disk(&a, 2, "disk-1", &mut small, false, &mut |_| {}).is_err());
        drop(a);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
