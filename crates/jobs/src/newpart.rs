//! Restore a whole partition backup onto a disk: into free space as a new
//! partition (smaller or larger than the original), or over an existing
//! partition. Disk layout changes go through Windows' Storage cmdlets
//! (New-Partition, Resize-Partition), so Windows places, shrinks and
//! labels partitions the way Disk Management would.

use std::path::Path;
use std::process::Command;

use btu_core::archive::{Archive, Part, Version};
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

fn powershell(script: &str) -> Result<String, String> {
    let full = format!("$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; {script}");
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &full])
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
pub fn disk_ids() -> Vec<(u32, String)> {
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

/// Smallest and largest size Windows can resize the partition to.
fn supported(disk: u32, part: u32) -> Result<(u64, u64), String> {
    if !pe::cmdlets() {
        return pe::supported(disk, part);
    }
    let out = powershell(&format!(
        "$s = Get-PartitionSupportedSize -DiskNumber {disk} -PartitionNumber {part}; \"$($s.SizeMin) $($s.SizeMax)\""
    ))?;
    let mut it = out.split_whitespace().map(str::parse::<u64>);
    match (it.next(), it.next()) {
        (Some(Ok(a)), Some(Ok(b))) => Ok((a, b)),
        _ => Err(format!("reading the supported sizes: {out}")),
    }
}

fn resize(disk: u32, part: u32, size: u64) -> Result<(), String> {
    if !pe::cmdlets() {
        return pe::resize(disk, part, size);
    }
    powershell(&format!("Resize-Partition -DiskNumber {disk} -PartitionNumber {part} -Size {size}")).map(|_| ())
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
/// on a disk with `free` bytes free: from about the data in it (Windows
/// decides the exact minimum after restoring) to all the free space.
/// `None` when even a same-size restore doesn't fit (shrinking needs room
/// for the full size first).
pub fn size_range(v: &Part, free: u64) -> Option<(u64, u64)> {
    let full = round_up(v.total_bytes);
    if free < full {
        return None;
    }
    let min = round_up(v.data_bytes + v.data_bytes / 10).max(64 * MIB).min(full);
    Some((min, free / MIB * MIB))
}

/// Restore part `part` of version `id` of the backup file `path` as a new
/// partition of `size` bytes on disk `disk`. Larger than the original: the filesystem
/// is grown to fill it. Smaller: restored at full size, then shrunk by
/// Windows. Returns the new partition's drive letter (or volume path).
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
    let make = size.max(full);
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
        let mut src = a.part_reader(id, part).map_err(|e| e.to_string())?;
        write_all(&mut src, &vol, verify, progress)?;
        if make > full {
            progress("growing the filesystem to fill the partition");
            partition::extend_filesystem(&vol).map_err(|e| e.to_string())?;
        }
        let left = remove_zeroed(&vol, &v.zeroed_files, progress);
        if size < make {
            progress(&format!("shrinking to {}", btu_scan::human_bytes(size)));
            let shrunk = supported(disk, made.number).and_then(|(min, _)| {
                if size < min {
                    Err(format!("Windows can shrink it to {} at the least", btu_scan::human_bytes(min)))
                } else {
                    resize(disk, made.number, size)
                }
            });
            if let Err(e) = shrunk {
                // The restore itself worked: keep it, at full size.
                let at = assign_letter(disk, made.number).unwrap_or_default();
                let at = if at.is_empty() { vol } else { at };
                return Err(format!("restored to {at} at {}, but not shrunk: {e}", btu_scan::human_bytes(made.size)));
            }
        }
        progress("assigning a drive letter");
        let letter = assign_letter(disk, made.number).unwrap_or_default();
        Ok(with_note(if letter.is_empty() { vol } else { letter }, left))
    })();
    if r.is_err() && !matches!(&r, Err(e) if e.starts_with("restored to ")) {
        // Nothing useful on it: give the space back.
        remove(disk, made.number);
    }
    r
}

/// Restore part `part` of version `id` over the partition at `target`
/// (`F:\`), erasing it.
/// The partition must be at least as large as the original; any extra
/// room is added to the filesystem. With `verify`, the data is read back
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
    let mut src = a.part_reader(id, part).map_err(|e| e.to_string())?;
    write_all(&mut src, &root, verify, progress)?;
    let target = btu_scan::partitions::inspect(&root);
    if target.is_some_and(|p| p.size > round_up(src.part.total_bytes)) {
        progress("growing the filesystem to fill the partition");
        partition::extend_filesystem(&root).map_err(|e| e.to_string())?;
    }
    let left = remove_zeroed(&root, &src.part.zeroed_files, progress);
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

/// Restore disk `disk_id` of version `id` onto disk `target`, erasing
/// everything on it: the partition table, every partition and the boot
/// code, at the same places, so it starts as the backed-up disk did.
/// Refuses the disk running Windows and the disk holding the backup file.
/// With `verify`, every partition is read back and checked after writing.
pub fn restore_whole_disk(
    path: &Path,
    id: u32,
    disk_id: &str,
    target: u32,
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
    let mut say = disk_progress(progress);
    btu_core::disk::restore_disk(&a, id, disk_id, &mut t, verify, &mut say).map_err(|e| e.to_string())?;
    drop(t);
    drop(say);
    let v = a.version(id).map_err(|e| e.to_string())?;
    let left = remove_zeroed_on_disk(v, disk_id, target, progress);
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

/// [`remove_zeroed`] on every volume of disk `disk_id` of `v`, just
/// written to disk `target`: each found at its offset once Windows has
/// mounted it.
fn remove_zeroed_on_disk(v: &Version, disk_id: &str, target: u32, progress: &mut dyn FnMut(&str)) -> Option<String> {
    let mut notes = Vec::new();
    for p in &v.parts {
        if !p.disk.eq_ignore_ascii_case(disk_id) || p.zeroed_files.is_empty() {
            continue;
        }
        progress(&format!("waiting for {} to mount", p.name()));
        let found = (0..60).find_map(|n| {
            if n > 0 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            btu_scan::partitions::list()
                .into_iter()
                .find(|q| q.disk_number == Some(target) && q.offset == p.partition.offset && !q.filesystem.is_empty())
        });
        match found {
            Some(q) => notes.extend(remove_zeroed(&q.root, &p.zeroed_files, progress)),
            None => notes.push(format!("{}: not mounted, excluded files not removed", p.name())),
        }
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
        let pct = if s.total_bytes > 0 { s.bytes_written as f64 * 100.0 / s.total_bytes as f64 } else { 0.0 };
        progress(&format!(
            "{pct:.0}%  {} of {} written",
            btu_scan::human_bytes(s.bytes_written),
            btu_scan::human_bytes(s.total_bytes)
        ));
    })
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_range_needs_room_for_the_full_size() {
        let mut v = Part::default();
        v.total_bytes = 100 * MIB * 1024; // 100 GiB
        v.data_bytes = 30 * MIB * 1024;
        assert_eq!(size_range(&v, 99 * MIB * 1024), None);
        let (min, max) = size_range(&v, 500 * MIB * 1024 + 123).unwrap();
        assert_eq!(max, 500 * MIB * 1024);
        assert_eq!(min, 33 * MIB * 1024);
        // Tiny data: no smaller than 64 MiB, never larger than the original.
        v.data_bytes = 1;
        assert_eq!(size_range(&v, u64::MAX).unwrap().0, 64 * MIB);
        v.total_bytes = 10 * MIB;
        assert_eq!(size_range(&v, u64::MAX).unwrap().0, 10 * MIB);
    }

    #[test]
    fn lists_disks() {
        // Reading the disk list needs no administrator rights.
        let d = disks().unwrap();
        assert!(!d.is_empty());
        assert!(d.iter().any(|d| d.system), "{d:?}");
    }
}
