//! Restore a whole partition backup onto a disk: into free space as a new
//! partition (smaller or larger than the original), or over an existing
//! partition. Disk layout changes go through Windows' Storage cmdlets
//! (New-Partition, Resize-Partition), so Windows places, shrinks and
//! labels partitions the way Disk Management would.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use btu_core::archive::{Archive, Part, Version};
use btu_core::disk::Placement;
use btu_core::partition::{self, RestoreImageStats};
use serde::Deserialize;

#[path = "newpart_pe.rs"]
mod pe;

/// A disk and the largest free stretch on it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DiskSpace {
    pub number: u32,
    pub name: String,
    pub size: u64,
    /// Largest unallocated extent, bytes.
    pub free: u64,
    /// GPT, MBR or RAW.
    pub style: String,
    pub bus: String,
    /// Holds the running Windows (boot or system partition).
    pub system: bool,
    pub readonly: bool,
    pub offline: bool,
    /// Bytes per logical sector (0: not known).
    #[serde(default)]
    pub sector: u32,
}

const MIB: u64 = 1 << 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn powershell(script: &str) -> Result<String, String> {
    let full = format!("$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; {script}");
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &full])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("could not run PowerShell: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("PowerShell failed");
        Err(first.trim_start_matches("New-Partition : ").trim_start_matches("Resize-Partition : ").to_string())
    }
}

/// Every disk, with its largest free extent.
pub fn disks() -> Result<Vec<DiskSpace>, String> {
    if !pe::cmdlets() {
        return pe::disks();
    }
    let json = powershell(
        "ConvertTo-Json -Compress -InputObject @(Get-Disk | Sort-Object Number | ForEach-Object { \
           [pscustomobject]@{ number = [uint32]$_.Number; name = [string]$_.FriendlyName; \
             size = [uint64]$_.Size; free = [uint64]$_.LargestFreeExtent; \
             style = [string]$_.PartitionStyle; bus = [string]$_.BusType; \
             system = [bool]($_.IsBoot -or $_.IsSystem); readonly = [bool]$_.IsReadOnly; \
             offline = [bool]$_.IsOffline; sector = [uint32]$_.LogicalSectorSize } })",
    )?;
    serde_json::from_str(&json).map_err(|e| format!("reading the disk list: {e} ({json})"))
}

/// Every disk's number and id as `disk:<id>` sources name it (GPT disk
/// GUID, or `mbr-` and the signature). Unlike reading the partition table
/// this needs no administrator rights.
///
/// PowerShell takes a second or more to start, so the answer is kept for a
/// minute; callers at the same time wait for one read instead of each
/// starting their own. [`disk_ids_now`] never waits.
pub fn disk_ids() -> Vec<(u32, String)> {
    let mut c = IDS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ids) = fresh(&c) {
        return ids;
    }
    let ids = read_disk_ids();
    *c = Some((Instant::now(), ids.clone()));
    ids
}

/// The disk ids if they are known, without waiting: otherwise `None`, and
/// they are read in the background (ask again shortly).
pub fn disk_ids_now() -> Option<Vec<(u32, String)>> {
    if let Ok(c) = IDS.try_lock()
        && let Some(ids) = fresh(&c)
    {
        return Some(ids);
    }
    prefetch_disk_ids();
    None
}

/// Start reading the disk ids in the background (unless that is already
/// happening), so [`disk_ids`] answers at once later.
pub fn prefetch_disk_ids() {
    if READING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let _ = disk_ids();
        READING.store(false, Ordering::SeqCst);
    });
}

/// The lettered drive roots (`C:\`) on each disk now, by disk id as
/// `disk:<id>` sources name it, without waiting: `None` until known, then
/// read again in the background every few minutes.
pub fn disk_roots_now() -> Option<Vec<(String, Vec<String>)>> {
    let c = ROOTS.try_lock().ok()?;
    let known = c.as_ref().map(|(at, r)| (at.elapsed() < Duration::from_secs(300), r.clone()));
    drop(c);
    if known.as_ref().is_none_or(|(fresh, _)| !fresh) && !READING_ROOTS.swap(true, Ordering::SeqCst) {
        std::thread::spawn(|| {
            let ids = disk_ids();
            let parts = btu_scan::partitions::list();
            let roots = ids
                .into_iter()
                .map(|(n, id)| {
                    let r = parts.iter().filter(|p| p.disk_number == Some(n) && p.lettered()).map(|p| p.root.clone()).collect();
                    (id, r)
                })
                .collect();
            *ROOTS.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), roots));
            READING_ROOTS.store(false, Ordering::SeqCst);
        });
    }
    known.map(|(_, r)| r)
}

type Ids = Vec<(u32, String)>;
static IDS: Mutex<Option<(Instant, Ids)>> = Mutex::new(None);
static READING: AtomicBool = AtomicBool::new(false);
type Roots = Vec<(String, Vec<String>)>;
static ROOTS: Mutex<Option<(Instant, Roots)>> = Mutex::new(None);
static READING_ROOTS: AtomicBool = AtomicBool::new(false);

fn fresh(c: &Option<(Instant, Ids)>) -> Option<Ids> {
    c.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(60)).map(|(_, ids)| ids.clone())
}

fn read_disk_ids() -> Vec<(u32, String)> {
    #[derive(Deserialize)]
    struct D {
        number: u32,
        guid: Option<String>,
        signature: Option<u32>,
    }
    let Ok(json) = powershell(
        "ConvertTo-Json -Compress -InputObject @(Get-Disk | ForEach-Object { [pscustomobject]@{ number = [uint32]$_.Number; guid = $_.Guid; signature = $_.Signature } })",
    ) else {
        return Vec::new();
    };
    let list: Vec<D> = serde_json::from_str(&json).unwrap_or_default();
    list.into_iter()
        .filter_map(|d| {
            let g = d.guid.unwrap_or_default().trim_matches(['{', '}']).to_ascii_lowercase();
            let id = if !g.is_empty() {
                g
            } else {
                format!("mbr-{:08x}", d.signature.filter(|&s| s != 0)?)
            };
            Some((d.number, id))
        })
        .collect()
}

/// A partition this module made.
#[derive(Debug, Clone, Deserialize)]
struct Made {
    number: u32,
    size: u64,
    #[serde(default)]
    paths: Vec<String>,
}

impl Made {
    /// `\\?\Volume{...}` (no trailing `\`).
    fn volume(&self) -> Result<String, String> {
        self.paths
            .iter()
            .find(|p| p.starts_with(r"\\?\Volume{"))
            .map(|p| p.trim_end_matches('\\').to_string())
            .ok_or_else(|| "Windows gave the new partition no volume".into())
    }
}

fn create(disk: u32, size: u64, gpt_type: &str) -> Result<Made, String> {
    if !pe::cmdlets() {
        return pe::create(disk, size, gpt_type).map(|m| Made { number: m.number, size: m.size, paths: m.paths });
    }
    let ty = if gpt_type.is_empty() {
        String::new()
    } else {
        format!(" -GptType '{{{}}}'", gpt_type.trim_matches(['{', '}']))
    };
    let json = powershell(&format!(
        "$p = New-Partition -DiskNumber {disk} -Size {size}{ty}; \
         $p = Get-Partition -DiskNumber {disk} -PartitionNumber $p.PartitionNumber; \
         [pscustomobject]@{{ number = [uint32]$p.PartitionNumber; size = [uint64]$p.Size; \
           paths = @($p.AccessPaths) }} | ConvertTo-Json -Compress"
    ))?;
    serde_json::from_str(&json).map_err(|e| format!("reading the new partition: {e} ({json})"))
}

fn assign_letter(disk: u32, part: u32) -> Result<String, String> {
    if !pe::cmdlets() {
        return pe::assign_letter(disk, part);
    }
    let out = powershell(&format!(
        "Add-PartitionAccessPath -DiskNumber {disk} -PartitionNumber {part} -AssignDriveLetter; \
         (Get-Partition -DiskNumber {disk} -PartitionNumber {part}).DriveLetter"
    ))?;
    Ok(out.trim().chars().next().filter(char::is_ascii_alphabetic).map(|c| format!("{c}:\\")).unwrap_or_default())
}

fn remove(disk: u32, part: u32) {
    if !pe::cmdlets() {
        return pe::remove(disk, part);
    }
    let _ = powershell(&format!(
        "Remove-Partition -DiskNumber {disk} -PartitionNumber {part} -Confirm:$false"
    ));
}

fn round_up(n: u64) -> u64 {
    n.div_ceil(MIB) * MIB
}

/// The size range a new partition for `v` (a part of a backup) can have
/// on a disk with `free` bytes free: from about the data in it (NTFS is
/// shrunk as it is restored; the restore checks the exact minimum) to all
/// the free space. `None` when even the smallest doesn't fit.
pub fn size_range(v: &Part, free: u64) -> Option<(u64, u64)> {
    let min = round_up(btu_core::disk::min_part_size(v)).max(64 * MIB).min(round_up(v.total_bytes));
    let max = free / MIB * MIB;
    (max >= min).then_some((min, max))
}

/// Restore part `part` of version `id` of the backup file `path` as a new
/// partition of `size` bytes on disk `disk`. Larger than the original: the filesystem
/// is grown to fill it. Smaller: the NTFS volume is shrunk as it is
/// written. Returns the new partition's drive letter (or volume path).
/// With `verify`, the data is read back and checked right after writing.
#[allow(clippy::too_many_arguments)]
pub fn restore_to_new_partition(
    path: &Path,
    id: u32,
    part: usize,
    disk: u32,
    size: u64,
    verify: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<String, String> {
    let a = Archive::open(path).map_err(|e| e.to_string())?;
    let v = a
        .version(id)
        .map_err(|e| e.to_string())?
        .parts
        .get(part)
        .cloned()
        .ok_or_else(|| format!("backup {id} has no part {}", part + 1))?;
    let d = disks()?
        .into_iter()
        .find(|d| d.number == disk)
        .ok_or_else(|| format!("there is no disk {disk}"))?;
    if d.readonly || d.offline {
        return Err(format!("disk {disk} is read-only or offline"));
    }
    let size = round_up(size);
    let full = round_up(v.total_bytes);
    // Smaller than the original: shrunk on the way (checked before the
    // partition is made).
    let shrink = size < v.total_bytes;
    let make = if shrink { size } else { size.max(full) };
    let src = if shrink {
        progress("planning how to shrink the volume");
        let r = a.part_reader(id, part).map_err(|e| e.to_string())?;
        Some(btu_core::ntfsresize::shrink(r, v.total_bytes, size, a.version(id).map_err(|e| e.to_string())?.block_size, &v.zeroed_files).map_err(|e| e.to_string())?)
    } else {
        None
    };
    if d.free < make {
        return Err(format!(
            "disk {disk} has {} free in one piece; this needs {}",
            btu_scan::human_bytes(d.free),
            btu_scan::human_bytes(make)
        ));
    }
    // An uninitialized disk (RAW, only offered without the Storage
    // cmdlets) is made GPT.
    let gpt = d.style.eq_ignore_ascii_case("GPT") || d.style.eq_ignore_ascii_case("RAW");
    let gpt_type = if gpt { v.partition.partition_type.as_str() } else { "" };

    progress(&format!("creating a {} partition on disk {disk}", btu_scan::human_bytes(make)));
    let made = create(disk, make, gpt_type)?;
    let r = (|| -> Result<String, String> {
        let vol = made.volume()?;
        let mut stale = Vec::new();
        match src {
            Some(mut s) => {
                stale = std::mem::take(&mut s.stale);
                write_all(&mut s, &vol, verify, progress)?;
            }
            None => {
                let mut r = a.part_reader(id, part).map_err(|e| e.to_string())?;
                write_all(&mut r, &vol, verify, progress)?;
            }
        }
        if made.size > full {
            progress("growing the filesystem to fill the partition");
            partition::extend_filesystem(&vol).map_err(|e| e.to_string())?;
        }
        let left = remove_zeroed(&vol, &[v.zeroed_files.to_vec(), stale].concat(), progress);
        progress("assigning a drive letter");
        let letter = assign_letter(disk, made.number).unwrap_or_default();
        Ok(with_note(if letter.is_empty() { vol } else { letter }, left))
    })();
    if r.is_err() {
        // Nothing useful on it: give the space back.
        remove(disk, made.number);
    }
    r
}

/// Restore part `part` of version `id` over the partition at `target`
/// (`F:\`), erasing it, fitted to it: an NTFS volume larger than the
/// partition is shrunk as it is written, and extra room is added to the
/// filesystem. With `verify`, the data is read back
/// and checked right after writing.
pub fn restore_over_partition(
    path: &Path,
    id: u32,
    part: usize,
    target: &str,
    verify: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<String, String> {
    let root = btu_scan::partitions::normalize_root(target)
        .ok_or_else(|| format!("{target} is not a partition (pick a drive such as F:\\)"))?;
    if path
        .to_string_lossy()
        .get(..root.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(&root))
    {
        return Err(format!("the backup file is on {root}; it can't be restored over itself"));
    }
    let a = Archive::open(path).map_err(|e| e.to_string())?;
    let src = a.part_reader(id, part).map_err(|e| e.to_string())?;
    let p = src.part.clone();
    let room = btu_scan::partitions::inspect(&root).map_or(0, |t| t.size);
    let mut stale = Vec::new();
    if room > 0 && room < p.total_bytes {
        progress("planning how to shrink the volume");
        let mut s = btu_core::ntfsresize::shrink(src, p.total_bytes, room / 4096 * 4096, a.version(id).map_err(|e| e.to_string())?.block_size, &p.zeroed_files)
            .map_err(|e| e.to_string())?;
        stale = std::mem::take(&mut s.stale);
        write_all(&mut s, &root, verify, progress)?;
    } else {
        let mut src = src;
        write_all(&mut src, &root, verify, progress)?;
    }
    if room > round_up(p.total_bytes) {
        progress("growing the filesystem to fill the partition");
        partition::extend_filesystem(&root).map_err(|e| e.to_string())?;
    }
    let left = remove_zeroed(&root, &[p.zeroed_files.to_vec(), stale].concat(), progress);
    Ok(with_note(root, left))
}

/// The disk the file at `path` is on, if it is on a local disk.
fn disk_of(path: &Path) -> Option<u32> {
    let s = path.to_string_lossy();
    let root = btu_scan::partitions::normalize_root(s.get(..3)?)?;
    btu_scan::partitions::inspect(&root)?.disk_number
}

fn disk_progress(progress: &mut dyn FnMut(&str)) -> impl FnMut(&btu_core::disk::DiskProgress) + '_ {
    move |s| {
        let pct = if s.total > 0 { (s.done as f64 * 100.0 / s.total as f64).min(100.0) } else { 0.0 };
        progress(&format!(
            "{pct:.0}%  {} of {}  {}",
            btu_scan::human_bytes(s.done),
            btu_scan::human_bytes(s.total),
            s.part
        ));
    }
}

/// Where a whole-disk restore puts the partitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// Where they were, at their sizes.
    Original,
    /// Shrunk or grown to fill the disk ([`btu_core::disk::fit_layout`]).
    Fit,
    /// Just so.
    Exact(Vec<Placement>),
}

/// Restore disk `disk_id` of version `id` onto disk `target`, erasing
/// everything on it: the partition table, every partition and the boot
/// code, so it starts as the backed-up disk did, its partitions placed
/// by `layout`.
/// Refuses the disk running Windows and the disk holding the backup file.
/// With `verify`, every partition is read back and checked after writing.
pub fn restore_whole_disk(
    path: &Path,
    id: u32,
    disk_id: &str,
    target: u32,
    layout: &Layout,
    verify: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<String, String> {
    let d = disks()?
        .into_iter()
        .find(|d| d.number == target)
        .ok_or_else(|| format!("there is no disk {target}"))?;
    if d.system {
        return Err(format!("disk {target} holds the running Windows"));
    }
    if d.readonly {
        return Err(format!("disk {target} is read-only"));
    }
    if disk_of(path) == Some(target) {
        return Err(format!("the backup file is on disk {target}"));
    }
    let a = Archive::open(path).map_err(|e| e.to_string())?;
    let volumes: Vec<String> = btu_scan::partitions::list()
        .into_iter()
        .filter(|p| p.disk_number == Some(target))
        .map(|p| btu_scan::partitions::device_path(&p.root))
        .collect();
    progress(&format!("opening disk {target}"));
    let mut t = btu_core::disk::PhysicalDisk::open(target, &volumes).map_err(|e| e.to_string())?;
    let v = a.version(id).map_err(|e| e.to_string())?.clone();
    let layout = match layout {
        Layout::Exact(l) => l.clone(),
        Layout::Original => btu_core::disk::original_layout(&v, disk_id),
        Layout::Fit => {
            let info = v
                .disks
                .iter()
                .find(|x| x.id.eq_ignore_ascii_case(disk_id))
                .ok_or_else(|| format!("backup {id} holds no disk {disk_id}"))?;
            let sector = if d.sector == 0 { info.sector_size } else { d.sector };
            btu_core::disk::fit_layout(&v, info, d.size, sector).map_err(|e| format!("disk {target} is too small: {e}"))?
        }
    };
    let mut say = disk_progress(progress);
    let done = btu_core::disk::restore_disk_laid_out(&a, id, disk_id, &layout, &mut t, verify, &mut say)
        .map_err(|e| e.to_string())?;
    drop(t);
    drop(say);
    let left = after_disk(&v, &layout, &done.stale, target, progress);
    Ok(with_note(format!("disk {target}"), left))
}

/// Restore disk `disk_id` of version `id` to a new raw disk image file
/// `out` (the backed-up disk's size; space never written takes none).
/// With `verify`, the file is read back and checked after writing.
pub fn restore_disk_to_image(
    path: &Path,
    id: u32,
    disk_id: &str,
    out: &Path,
    verify: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<String, String> {
    let a = Archive::open(path).map_err(|e| e.to_string())?;
    let v = a.version(id).map_err(|e| e.to_string())?;
    let d = v
        .disks
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(disk_id))
        .ok_or_else(|| format!("backup {id} holds no disk {disk_id}"))?;
    let mut f = btu_core::disk::ImageFile::create(out, d.size, d.sector_size).map_err(|e| e.to_string())?;
    let mut say = disk_progress(progress);
    let r = btu_core::disk::restore_disk(&a, id, disk_id, &mut f, verify, &mut say);
    drop(f);
    if let Err(e) = r {
        let _ = std::fs::remove_file(out);
        return Err(e.to_string());
    }
    Ok(out.display().to_string())
}

/// Delete from the restored volume at `root` the excluded files whose
/// data the backup stored as zeroes. Returns what could not be removed,
/// if anything.
fn remove_zeroed(root: &str, files: &[String], progress: &mut dyn FnMut(&str)) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let dir = format!("{}\\", root.trim_end_matches('\\'));
    progress(&format!("removing {} excluded files from {dir}", files.len()));
    let r = partition::remove_zeroed(Path::new(&dir), files);
    let first = r.errors.first()?;
    Some(format!("{dir}: {} excluded not removed ({first})", r.errors.len()))
}

/// Once Windows has mounted the volumes of disk `target`, just written
/// with `layout`: grow the filesystems of partitions made larger, and
/// delete the excluded files whose data the backup stored as zeroes and
/// the shadow copies spoilt by shrinking (`stale`: where each volume
/// starts, and its files).
fn after_disk(
    v: &Version,
    layout: &[Placement],
    stale: &[(u64, Vec<String>)],
    target: u32,
    progress: &mut dyn FnMut(&str),
) -> Option<String> {
    let mut notes = Vec::new();
    for pl in layout {
        let p = &v.parts[pl.part];
        let grow = pl.size > round_up(p.total_bytes) && btu_core::disk::can_resize(p);
        let mut files = p.zeroed_files.to_vec();
        if let Some((_, s)) = stale.iter().find(|s| s.0 == pl.offset) {
            files.extend(s.iter().cloned());
        }
        if files.is_empty() && !grow {
            continue;
        }
        progress(&format!("waiting for {} to mount", p.name()));
        let found = (0..60).find_map(|n| {
            if n > 0 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            btu_scan::partitions::list()
                .into_iter()
                .find(|q| q.disk_number == Some(target) && q.offset == pl.offset && !q.filesystem.is_empty())
        });
        let Some(q) = found else {
            notes.push(format!("{}: not mounted, so not finished (grow it or delete excluded files by hand)", p.name()));
            continue;
        };
        if grow {
            progress(&format!("growing {} to fill its partition", p.name()));
            if let Err(e) = partition::extend_filesystem(&q.root) {
                notes.push(format!("{}: not grown to fill its partition ({e})", p.name()));
            }
        }
        notes.extend(remove_zeroed(&q.root, &files, progress));
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

/// Progress of reading a restore back: "verifying 40%  2 GB of 5 GB".
pub fn image_verify_line(s: &RestoreImageStats) -> String {
    let pct = if s.verify_total > 0 { (s.verified as f64 * 100.0 / s.verify_total as f64).min(100.0) } else { 0.0 };
    format!(
        "verifying {pct:.0}%  {} of {}",
        btu_scan::human_bytes(s.verified),
        btu_scan::human_bytes(s.verify_total)
    )
}

fn with_note(done: String, note: Option<String>) -> String {
    match note {
        Some(n) => format!("{done}; {n}"),
        None => done,
    }
}

fn write_all(
    src: &mut dyn partition::BlockSource,
    target: &str,
    verify: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<RestoreImageStats, String> {
    partition::write_blocks_to_volume(src, target, true, verify, &mut |s| {
        if s.verify_total > 0 {
            progress(&image_verify_line(s));
            return;
        }
        let total = if s.to_write > 0 { s.to_write } else { s.total_bytes };
        let pct = if total > 0 { (s.bytes_written as f64 * 100.0 / total as f64).min(100.0) } else { 0.0 };
        progress(&format!(
            "{pct:.0}%  {} of {} written",
            btu_scan::human_bytes(s.bytes_written),
            btu_scan::human_bytes(total)
        ));
    })
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_range_goes_down_to_the_data_on_ntfs() {
        let mut v = Part::default();
        v.total_bytes = 100 * MIB * 1024; // 100 GiB
        v.used_clusters_only = true;
        v.unallocated_bytes = 70 * MIB * 1024;
        v.partition.filesystem = "NTFS".into();
        // 30 GiB used, plus 2% room.
        let (min, max) = size_range(&v, 500 * MIB * 1024 + 123).unwrap();
        assert_eq!(max, 500 * MIB * 1024);
        assert_eq!(min, 31335 * MIB);
        assert_eq!(size_range(&v, 31334 * MIB), None);
        // Not NTFS: no smaller than it is.
        v.partition.filesystem = "FAT32".into();
        assert_eq!(size_range(&v, u64::MAX).unwrap().0, 100 * MIB * 1024);
        assert_eq!(size_range(&v, 99 * MIB * 1024), None);
    }

    #[test]
    fn lists_disks() {
        // Reading the disk list needs no administrator rights.
        let d = disks().unwrap();
        assert!(!d.is_empty());
        assert!(d.iter().any(|d| d.system), "{d:?}");
    }
}
