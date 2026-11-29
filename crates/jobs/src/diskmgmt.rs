//! Disk management: list every disk with its partition table and the
//! volumes on it, and change them (clean, initialize as GPT or MBR, create,
//! format, delete, drive letters, active flag, online, read-only). Changes
//! go through `diskpart`, which full Windows and WinPE both have, so the
//! recovery window can prepare a disk before restoring onto it.

use std::os::windows::process::CommandExt;
use std::process::Command;

use btu_scan::partitions::{self, DiskLayout, LayoutEntry, Partition, Role};

/// No console window for diskpart.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MIB: u64 = 1 << 20;

/// One disk: what it is, its table, and each partition with its volume.
#[derive(Debug, Clone, Default)]
pub struct DiskView {
    pub number: u32,
    pub model: String,
    pub bus: String,
    pub removable: bool,
    pub layout: DiskLayout,
    pub parts: Vec<PartView>,
    /// Unallocated stretches, aligned to 1 MiB: (offset, length).
    pub free: Vec<(u64, u64)>,
    /// Holds the running Windows (never in WinPE).
    pub system: bool,
}

/// A partition table entry and the volume on it, when Windows mounted one.
#[derive(Debug, Clone, Default)]
pub struct PartView {
    pub entry: LayoutEntry,
    /// `C:\`, empty when unlettered.
    pub letter: String,
    pub label: String,
    pub filesystem: String,
    pub total: Option<u64>,
    pub free: Option<u64>,
    /// What the type GUID / byte says it is.
    pub kind: String,
    pub active: bool,
}

/// Name of a GPT type GUID or MBR type byte (`0x07`).
pub fn type_name(kind: &str) -> String {
    let k = kind.trim_matches(['{', '}']).to_ascii_lowercase();
    let name = match k.as_str() {
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" => "EFI System",
        "e3c9e316-0b5c-4db8-817d-f92df00215ae" => "MS Reserved",
        "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7" => "Basic data",
        "de94bba4-06d1-4d40-a16a-bfd50179d6ac" => "Recovery",
        "5808c8aa-7e8f-42e0-85d2-e1e90434cfb3" => "LDM metadata",
        "af9b60a0-1431-4f62-bc68-3311714a69ad" => "LDM data",
        "e75caf8f-f680-4cee-afa3-b001e56efc2d" => "Storage Spaces",
        "21686148-6449-6e6f-744e-656564454649" => "BIOS boot",
        "0fc63daf-8483-4772-8e79-3d69d8477de4" => "Linux",
        "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f" => "Linux swap",
        "e6d6d379-f507-44c2-a23c-238f2a3df928" => "Linux LVM",
        "48465300-0000-11aa-aa11-00306543ecac" => "Apple HFS+",
        "7c3457ef-0000-11aa-aa11-00306543ecac" => "Apple APFS",
        "0x01" | "0x04" | "0x06" | "0x0e" => "FAT",
        "0x0b" | "0x0c" => "FAT32",
        "0x07" => "NTFS/exFAT",
        "0x05" | "0x0f" => "Extended",
        "0x27" => "Recovery",
        "0x42" => "Dynamic",
        "0x82" => "Linux swap",
        "0x83" => "Linux",
        "0x8e" => "Linux LVM",
        "0xee" => "GPT protective",
        "0xef" => "EFI System",
        _ => return kind.to_string(),
    };
    name.to_string()
}

/// Unallocated stretches of at least 4 MiB inside the usable range (the
/// slivers alignment leaves are left out).
pub fn free_space(l: &DiskLayout) -> Vec<(u64, u64)> {
    // Logical partitions sit inside the extended container; free space
    // there is not offered (diskpart can't place a primary in it).
    let mut used: Vec<(u64, u64)> = l
        .entries
        .iter()
        .filter(|e| e.container || e.number != 0)
        .map(|e| (e.offset, e.offset + e.length))
        .collect();
    used.sort();
    let mut out = Vec::new();
    let mut at = l.usable_start;
    let mut gap = |from: u64, to: u64| {
        let a = from.div_ceil(MIB) * MIB;
        let b = to.min(l.usable_end) / MIB * MIB;
        if b > a && b - a >= 4 * MIB {
            out.push((a, b - a));
        }
    };
    for (s, e) in used {
        if s > at {
            gap(at, s);
        }
        at = at.max(e);
    }
    if l.usable_end > at {
        gap(at, l.usable_end);
    }
    out
}

/// Every disk Windows sees, in number order.
pub fn list() -> Vec<DiskView> {
    let vols = partitions::list();
    let sys = vols.iter().find(|p| p.is_system).and_then(|p| p.disk_number);
    let mut out = Vec::new();
    for n in partitions::disk_numbers() {
        let info = partitions::disk(n).unwrap_or_default();
        let layout = partitions::layout(n).unwrap_or_else(|| DiskLayout {
            size: info.size,
            style: "?".into(),
            ..Default::default()
        });
        let mbr_active = mbr_active(n);
        let mut parts: Vec<PartView> = layout
            .entries
            .iter()
            .filter(|e| e.number != 0 || e.container)
            .map(|e| {
                let v: Option<&Partition> =
                    vols.iter().find(|p| p.disk_number == Some(n) && p.partition_number == Some(e.number) && e.number != 0);
                PartView {
                    entry: e.clone(),
                    letter: v.filter(|v| v.lettered()).map(|v| v.root.clone()).unwrap_or_default(),
                    label: v.map(|v| v.label.clone()).unwrap_or_default(),
                    filesystem: v.map(|v| v.filesystem.clone()).unwrap_or_default(),
                    total: v.and_then(|v| v.total),
                    free: v.and_then(|v| v.free),
                    kind: match v.filter(|v| v.role != Role::Data) {
                        Some(v) => v.role.label().to_string(),
                        // MBR data: primary (1-4) or logical, as Disk
                        // Management says; the type byte is shown below.
                        None if layout.style == "MBR" && is_mbr_data(&e.kind) => {
                            if e.number > 4 { "Logical" } else { "Primary" }.to_string()
                        }
                        None => type_name(&e.kind),
                    },
                    active: mbr_active.contains(&e.offset),
                }
            })
            .collect();
        parts.sort_by_key(|p| (p.entry.offset, !p.entry.container));
        out.push(DiskView {
            number: n,
            model: info.model,
            bus: info.bus,
            removable: info.removable,
            free: free_space(&layout),
            layout,
            parts,
            system: sys == Some(n),
        });
    }
    out
}

/// MBR type bytes of FAT and NTFS/exFAT data partitions.
fn is_mbr_data(kind: &str) -> bool {
    matches!(kind.to_ascii_lowercase().as_str(), "0x01" | "0x04" | "0x06" | "0x07" | "0x0b" | "0x0c" | "0x0e")
}

/// Offsets of active (boot) entries in the MBR's primary table.
fn mbr_active(disk: u32) -> Vec<u64> {
    let Ok(mut f) = std::fs::File::open(format!(r"\\.\PhysicalDrive{disk}")) else {
        return Vec::new();
    };
    let mut s = vec![0u8; 4096];
    use std::io::Read;
    // A raw disk reads in whole sectors; 4 KiB covers 512 and 4K disks.
    if f.read_exact(&mut s).is_err() && f.read_exact(&mut s[..512]).is_err() {
        return Vec::new();
    }
    mbr_active_in(&s[..512], partitions::layout(disk).map(|l| l.sector_size).unwrap_or(512))
}

fn mbr_active_in(s: &[u8], sector: u32) -> Vec<u64> {
    if s.len() < 512 || s[510] != 0x55 || s[511] != 0xAA {
        return Vec::new();
    }
    (0..4)
        .filter_map(|i| {
            let e = &s[446 + i * 16..462 + i * 16];
            let lba = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as u64;
            (e[0] == 0x80 && e[4] != 0 && e[4] != 0xEE).then_some(lba * sector as u64)
        })
        .collect()
}

/// Run a diskpart script; an error carries diskpart's own words.
pub fn diskpart(script: &str) -> Result<String, String> {
    let path = std::env::temp_dir().join(format!("btu-dm-{}-{}.txt", std::process::id(), seq()));
    std::fs::write(&path, script).map_err(|e| format!("{}: {e}", path.display()))?;
    let out = Command::new("diskpart.exe").arg("/s").arg(&path).creation_flags(CREATE_NO_WINDOW).output();
    let _ = std::fs::remove_file(&path);
    let out = out.map_err(|e| format!("could not run diskpart: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return Ok(text);
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("Microsoft DiskPart")
                && !l.starts_with("Copyright")
                && !l.starts_with("On computer")
                && !l.ends_with("is now the selected disk.")
                && !l.ends_with("is now the selected partition.")
                && !l.ends_with("is now the selected volume.")
        })
        .collect();
    let tail = lines[lines.len().saturating_sub(3)..].join(" ");
    Err(if tail.is_empty() { "diskpart failed".into() } else { tail })
}

fn seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Refuse to change the disk the running Windows is on.
fn guard(disk: u32) -> Result<(), String> {
    let sys = partitions::list().into_iter().find(|p| p.is_system).and_then(|p| p.disk_number);
    if sys == Some(disk) {
        return Err(format!("disk {disk} holds the running Windows"));
    }
    Ok(())
}

/// Partition table to make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    Gpt,
    Mbr,
}

/// Wipe the partition table (`clean`) and make a new empty one.
pub fn initialize(disk: u32, table: Table) -> Result<String, String> {
    guard(disk)?;
    let t = match table {
        Table::Gpt => "gpt",
        Table::Mbr => "mbr",
    };
    diskpart(&format!("select disk {disk}\nonline disk noerr\nattributes disk clear readonly noerr\nclean\nconvert {t}\n"))?;
    Ok(format!("Disk {disk} is now an empty {} disk", t.to_uppercase()))
}

/// Wipe the partition table, leaving the disk uninitialized.
pub fn clean(disk: u32) -> Result<String, String> {
    guard(disk)?;
    diskpart(&format!("select disk {disk}\nattributes disk clear readonly noerr\nclean\n"))?;
    Ok(format!("Disk {disk} cleaned"))
}

/// Bring an offline disk online and clear its read-only flag.
pub fn online(disk: u32) -> Result<String, String> {
    diskpart(&format!("select disk {disk}\nonline disk noerr\nattributes disk clear readonly\n"))?;
    Ok(format!("Disk {disk} is online"))
}

/// File systems [`format`] can write.
pub const FILESYSTEMS: &[&str] = &["NTFS", "FAT32", "exFAT"];

/// What a new partition is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewKind {
    /// Basic data (GPT) or primary (MBR).
    Data,
    /// EFI System, FAT32.
    Efi,
    /// Microsoft Reserved (GPT only, no file system).
    Msr,
    /// Windows Recovery (GPT type, NTFS).
    Recovery,
}

/// What [`create`] makes.
#[derive(Debug, Clone)]
pub struct NewPartition {
    pub disk: u32,
    /// Start of the free stretch to use.
    pub offset: u64,
    /// Bytes; whole MiB.
    pub size: u64,
    pub kind: NewKind,
    /// File system to format with; `None` leaves it raw.
    pub filesystem: Option<String>,
    pub label: String,
    /// Give it a drive letter.
    pub letter: bool,
}

/// diskpart's quoting: labels can't hold a double quote.
fn label_arg(label: &str) -> String {
    let l: String = label.chars().filter(|c| *c != '"').take(32).collect();
    if l.is_empty() { String::new() } else { format!(" label=\"{l}\"") }
}

/// Make a partition in free space, optionally formatted and lettered.
pub fn create(p: &NewPartition) -> Result<String, String> {
    guard(p.disk)?;
    let l = partitions::layout(p.disk).ok_or_else(|| format!("disk {} can't be read", p.disk))?;
    if l.style == "RAW" {
        return Err(format!("disk {} has no partition table: initialize it first", p.disk));
    }
    let gpt = l.style == "GPT";
    let size_mib = p.size / MIB;
    if size_mib == 0 {
        return Err("size must be at least 1 MiB".into());
    }
    let place = format!("size={size_mib} offset={}", p.offset / 1024);
    let make = match (p.kind, gpt) {
        (NewKind::Data, _) => format!("create partition primary {place}"),
        (NewKind::Efi, true) => format!("create partition efi {place}"),
        (NewKind::Efi, false) => format!("create partition primary {place} id=ef"),
        (NewKind::Msr, true) => format!("create partition msr {place}"),
        (NewKind::Msr, false) => return Err("an MS Reserved partition needs a GPT disk".into()),
        (NewKind::Recovery, true) => format!("create partition primary {place} id=de94bba4-06d1-4d40-a16a-bfd50179d6ac"),
        (NewKind::Recovery, false) => format!("create partition primary {place} id=27"),
    };
    let mut s = format!("select disk {}\n{make}\n", p.disk);
    let fs = match p.kind {
        NewKind::Msr => None,
        NewKind::Efi => Some("FAT32".to_string()),
        _ => p.filesystem.clone(),
    };
    if let Some(fs) = &fs {
        check_fs(fs)?;
        s.push_str(&format!("format fs={fs}{} quick\n", label_arg(&p.label)));
    }
    if p.kind == NewKind::Recovery && gpt {
        s.push_str("gpt attributes=0x8000000000000001\n");
    }
    if p.letter && fs.is_some() && p.kind == NewKind::Data {
        s.push_str("assign\n");
    }
    diskpart(&s)?;
    Ok(format!("Made a {} partition on disk {}", btu_scan::human_bytes(size_mib * MIB), p.disk))
}

fn check_fs(fs: &str) -> Result<(), String> {
    if FILESYSTEMS.iter().any(|f| f.eq_ignore_ascii_case(fs)) {
        Ok(())
    } else {
        Err(format!("can't format as {fs}"))
    }
}

/// Format partition `part` of `disk` (erases it).
pub fn format(disk: u32, part: u32, fs: &str, label: &str, quick: bool) -> Result<String, String> {
    guard(disk)?;
    check_fs(fs)?;
    let q = if quick { " quick" } else { "" };
    diskpart(&format!("select disk {disk}\nselect partition {part}\nformat fs={fs}{}{q} override\n", label_arg(label)))?;
    Ok(format!("Disk {disk} partition {part} formatted {fs}"))
}

/// Delete partition `part` of `disk`, protected ones (EFI, MSR, OEM) too.
pub fn delete(disk: u32, part: u32) -> Result<String, String> {
    guard(disk)?;
    diskpart(&format!("select disk {disk}\nselect partition {part}\ndelete partition override\n"))?;
    Ok(format!("Deleted disk {disk} partition {part}"))
}

/// Give a partition a drive letter: `letter` or the next free one.
pub fn assign(disk: u32, part: u32, letter: Option<char>) -> Result<String, String> {
    let l = letter.map(|c| format!(" letter={}", c.to_ascii_uppercase())).unwrap_or_default();
    diskpart(&format!("select disk {disk}\nselect partition {part}\nassign{l}\n"))?;
    Ok(format!("Disk {disk} partition {part} has a drive letter"))
}

/// Take a partition's drive letter away.
pub fn unassign(disk: u32, part: u32) -> Result<String, String> {
    diskpart(&format!("select disk {disk}\nselect partition {part}\nremove noerr\n"))?;
    Ok(format!("Disk {disk} partition {part} has no drive letter"))
}

/// Mark an MBR partition active (the one BIOS boots).
pub fn set_active(disk: u32, part: u32) -> Result<String, String> {
    guard(disk)?;
    diskpart(&format!("select disk {disk}\nselect partition {part}\nactive\n"))?;
    Ok(format!("Disk {disk} partition {part} is active"))
}

/// Grow a partition (and its NTFS volume) into the free space after it.
/// `add` bytes, or all of it when `None`.
pub fn extend(disk: u32, part: u32, add: Option<u64>) -> Result<String, String> {
    guard(disk)?;
    let size = add.map(|b| format!(" size={}", b / MIB)).unwrap_or_default();
    diskpart(&format!("select disk {disk}\nselect partition {part}\nextend{size} noerr\n"))?;
    Ok(format!("Disk {disk} partition {part} extended"))
}

/// Shrink a partition's volume by `by` bytes.
pub fn shrink(disk: u32, part: u32, by: u64) -> Result<String, String> {
    guard(disk)?;
    let mib = by / MIB;
    diskpart(&format!("select disk {disk}\nselect partition {part}\nshrink desired={mib} minimum={mib}\n"))?;
    Ok(format!("Disk {disk} partition {part} shrunk by {}", btu_scan::human_bytes(mib * MIB)))
}

/// Ask Windows to look at every disk again.
pub fn rescan() -> Result<String, String> {
    diskpart("rescan\n").map(|_| "Rescanned".into())
}

/// Free space right after partition `offset..offset+len` (for extend).
pub fn free_after(d: &DiskView, offset: u64, len: u64) -> u64 {
    let end = offset + len;
    d.free.iter().find(|(o, _)| *o >= end && *o - end < MIB).map(|f| f.1).unwrap_or(0)
}

/// `Disk 1, Partition 2` style names used in confirmations.
pub fn part_name(disk: u32, p: &PartView) -> String {
    let mut s = format!("Disk {disk} partition {}", p.entry.number);
    if !p.letter.is_empty() {
        s.push_str(&format!(" ({})", p.letter.trim_end_matches('\\')));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(entries: Vec<(u32, u64, u64, bool)>, start: u64, end: u64) -> DiskLayout {
        DiskLayout {
            style: "GPT".into(),
            entries: entries
                .into_iter()
                .map(|(number, offset, length, container)| LayoutEntry { number, offset, length, container, ..Default::default() })
                .collect(),
            usable_start: start,
            usable_end: end,
            size: end + MIB,
            ..Default::default()
        }
    }

    #[test]
    fn free_space_between_and_after() {
        let l = layout(vec![(1, MIB, 100 * MIB, false), (2, 200 * MIB, 100 * MIB, false)], 17 * 1024, 1000 * MIB);
        assert_eq!(free_space(&l), vec![(101 * MIB, 99 * MIB), (300 * MIB, 700 * MIB)]);
        let empty = layout(vec![], MIB, 10 * MIB);
        assert_eq!(free_space(&empty), vec![(MIB, 9 * MIB)]);
        // A 1 MiB sliver after the last partition is not offered.
        let full = layout(vec![(1, MIB, 98 * MIB, false)], MIB, 100 * MIB);
        assert_eq!(free_space(&full), vec![]);
    }

    #[test]
    fn free_space_skips_logicals_inside_extended() {
        let l = layout(vec![(0, MIB, 500 * MIB, true), (5, 2 * MIB, 100 * MIB, false)], MIB, 1000 * MIB);
        assert_eq!(free_space(&l), vec![(501 * MIB, 499 * MIB)]);
    }

    #[test]
    fn names_types() {
        assert_eq!(type_name("{EBD0A0A2-B9E5-4433-87C0-68B6B72699C7}"), "Basic data");
        assert_eq!(type_name("0x0C"), "FAT32");
        assert_eq!(type_name("0x99"), "0x99");
    }

    #[test]
    fn reads_active_flags() {
        let mut s = vec![0u8; 512];
        s[510] = 0x55;
        s[511] = 0xAA;
        s[446] = 0x80;
        s[446 + 4] = 0x07;
        s[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
        s[462 + 4] = 0x07;
        s[462 + 8..462 + 12].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(mbr_active_in(&s, 512), vec![2048 * 512]);
    }

    #[test]
    fn labels_drop_quotes() {
        assert_eq!(label_arg("a\"b"), " label=\"ab\"");
        assert_eq!(label_arg(""), "");
    }
}
