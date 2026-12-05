//! Disk changes without PowerShell, for WinPE (the recovery ISO): disks and
//! partitions are read with IOCTLs ([`btu_scan::partitions::layout`]) and
//! changed with `diskpart`, which WinPE has. Set `BTU_DISKPART` to use this
//! on a full Windows too.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

use super::{DiskSpace, MIB};

/// No console window for diskpart (the window has none to share).
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Use the Storage cmdlets? Not in WinPE, where PowerShell is missing.
pub fn cmdlets() -> bool {
    if std::env::var_os("BTU_DISKPART").is_some() {
        return false;
    }
    let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe").is_file()
}

/// Run a diskpart script; an error carries diskpart's own words.
fn diskpart(script: &str) -> Result<String, String> {
    let path = std::env::temp_dir().join(format!("btu-diskpart-{}.txt", std::process::id()));
    std::fs::write(&path, script).map_err(|e| format!("{}: {e}", path.display()))?;
    let out = Command::new("diskpart.exe").arg("/s").arg(&path).creation_flags(CREATE_NO_WINDOW).output();
    let _ = std::fs::remove_file(&path);
    let out = out.map_err(|e| format!("could not run diskpart: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return Ok(text);
    }
    // The error is the last lines diskpart wrote, after its banner.
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Microsoft DiskPart") && !l.starts_with("Copyright") && !l.starts_with("On computer"))
        .collect();
    let tail = lines[lines.len().saturating_sub(2)..].join(" ");
    Err(if tail.is_empty() { "diskpart failed".into() } else { tail })
}

/// The disk the running Windows is on (none in WinPE: it runs from X:).
fn system_disk() -> Option<u32> {
    btu_scan::partitions::list().into_iter().find(|p| p.is_system).and_then(|p| p.disk_number)
}

pub fn disks() -> Result<Vec<DiskSpace>, String> {
    let sys = system_disk();
    let mut out = Vec::new();
    let mut misses = 0;
    for n in 0..64u32 {
        let Some(l) = btu_scan::partitions::layout(n) else {
            misses += 1;
            if misses > 8 {
                break;
            }
            continue;
        };
        misses = 0;
        let info = btu_scan::partitions::disk(n).unwrap_or_default();
        out.push(DiskSpace {
            number: n,
            name: info.model,
            size: l.size,
            free: l.largest_free().1,
            style: l.style.clone(),
            bus: info.bus,
            system: sys == Some(n),
            readonly: !l.writable,
            offline: l.offline,
            sector: l.sector_size,
        });
    }
    if out.is_empty() {
        return Err("no disks could be read (this needs administrator rights)".into());
    }
    Ok(out)
}

/// A partition made by [`create`]: its number, size and paths.
pub struct Made {
    pub number: u32,
    pub size: u64,
    pub paths: Vec<String>,
}

/// Wait for Windows to mount partition `part` of `disk`; its paths.
fn paths_of(disk: u32, part: u32) -> Vec<String> {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(p) = btu_scan::partitions::list()
            .into_iter()
            .find(|p| p.disk_number == Some(disk) && p.partition_number == Some(part))
        {
            let mut v = vec![p.volume_guid.trim_end_matches('\\').to_string()];
            if p.lettered() {
                v.push(p.root.clone());
            }
            return v;
        }
        if Instant::now() > until {
            return Vec::new();
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Make a partition of `size` bytes in the disk's largest free stretch
/// (an uninitialized disk is made GPT first) and give it a drive letter.
pub fn create(disk: u32, size: u64, gpt_type: &str) -> Result<Made, String> {
    let mut before = btu_scan::partitions::layout(disk).ok_or_else(|| format!("disk {disk} can't be read"))?;
    let mut size = size;
    if before.style == "RAW" {
        // Initialize it first: diskpart may put a reserved partition on it,
        // so the room left is only known afterwards.
        diskpart(&format!("select disk {disk}\nconvert gpt\n"))?;
        before = btu_scan::partitions::layout(disk).ok_or_else(|| format!("disk {disk} can't be read"))?;
        let free = before.largest_free().1;
        // "All free space" was worked out before: take what there is.
        if size > free && size - free <= 64 * MIB {
            size = free;
        }
    }
    let (offset, free) = before.largest_free();
    if free < size {
        return Err(format!("disk {disk} has no free stretch of {}", btu_scan::human_bytes(size)));
    }
    let gpt = before.style != "MBR";
    let id = if gpt && is_guid(gpt_type) { format!(" id={}", gpt_type.trim_matches(['{', '}'])) } else { String::new() };
    // diskpart takes the offset in KiB and the size in MiB.
    diskpart(&format!(
        "select disk {disk}\ncreate partition primary size={} offset={}{id}\nassign\n",
        size / MIB,
        offset / 1024
    ))?;
    let after = btu_scan::partitions::layout(disk).ok_or_else(|| format!("disk {disk} can't be read"))?;
    let new = after
        .parts
        .iter()
        .filter(|p| p.0 > 0 && !before.parts.iter().any(|b| b.1 == p.1))
        .max_by_key(|p| p.2)
        .copied()
        .ok_or("diskpart made no partition")?;
    Ok(Made { number: new.0, size: new.2, paths: paths_of(disk, new.0) })
}

fn is_guid(s: &str) -> bool {
    let s = s.trim_matches(['{', '}']);
    s.len() == 36 && s.chars().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() })
}

/// The partition's drive letter, giving it one when it has none.
pub fn assign_letter(disk: u32, part: u32) -> Result<String, String> {
    if let Some(l) = paths_of(disk, part).into_iter().find(|p| p.len() == 3 && p.ends_with(":\\")) {
        return Ok(l);
    }
    diskpart(&format!("select disk {disk}\nselect partition {part}\nassign\n"))?;
    Ok(paths_of(disk, part).into_iter().find(|p| p.ends_with(":\\")).unwrap_or_default())
}

pub fn remove(disk: u32, part: u32) {
    let _ = diskpart(&format!("select disk {disk}\nselect partition {part}\ndelete partition override\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guids() {
        assert!(is_guid("{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}"));
        assert!(is_guid("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"));
        assert!(!is_guid("0x07"));
        assert!(!is_guid(""));
    }
}
