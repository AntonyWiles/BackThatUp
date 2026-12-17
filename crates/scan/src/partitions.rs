//! Partition and volume inspection for Windows drives.
//!
//! Enriches [`crate::drives::list`] with physical disk/partition numbers,
//! partition style (GPT/MBR/RAW), byte offset and length, sector/cluster sizes,
//! volume GUID path, system-drive flag, and whether Volume Shadow Copy (VSS)
//! is supported on the filesystem.

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW,
    FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceW, GetVolumeNameForVolumeMountPointW,
    GetVolumePathNamesForVolumeNameW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DISK_GEOMETRY_EX, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_GET_PARTITION_INFO_EX, IOCTL_STORAGE_GET_DEVICE_NUMBER,
    IOCTL_STORAGE_QUERY_PROPERTY, PARTITION_INFORMATION_EX, PARTITION_STYLE_GPT,
    PARTITION_STYLE_MBR, PARTITION_STYLE_RAW, PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR,
    STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
};
use windows_sys::core::GUID;

use crate::drives::{self, Drive, DriveKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Gpt,
    Mbr,
    Raw,
    Unknown,
}

impl Style {
    pub fn as_str(self) -> &'static str {
        match self {
            Style::Gpt => "gpt",
            Style::Mbr => "mbr",
            Style::Raw => "raw",
            Style::Unknown => "unknown",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Style::Gpt => "GPT",
            Style::Mbr => "MBR",
            Style::Raw => "RAW",
            Style::Unknown => "?",
        }
    }
}

/// What a partition is for, from its GPT type GUID or MBR type byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Data,
    Efi,
    Recovery,
    /// MBR active partition holding the boot files ("System Reserved").
    SystemReserved,
    MsReserved,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Data => "Data",
            Role::Efi => "EFI System",
            Role::Recovery => "Recovery",
            Role::SystemReserved => "System Reserved",
            Role::MsReserved => "MS Reserved",
        }
    }
}

const GPT_EFI: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const GPT_RECOVERY: &str = "de94bba4-06d1-4d40-a16a-bfd50179d6ac";
const GPT_MSR: &str = "e3c9e316-0b5c-4db8-817d-f92df00215ae";

/// Role of a GPT partition type GUID.
pub fn gpt_role(type_guid: &str) -> Role {
    match type_guid.to_ascii_lowercase().as_str() {
        GPT_EFI => Role::Efi,
        GPT_RECOVERY => Role::Recovery,
        GPT_MSR => Role::MsReserved,
        _ => Role::Data,
    }
}

/// Role of an MBR partition from its type byte and active (boot) flag. An
/// active partition without a drive letter is the "System Reserved" one.
pub fn mbr_role(type_byte: u8, active: bool, lettered: bool) -> Role {
    match type_byte {
        0xEF => Role::Efi,
        0x27 => Role::Recovery,
        _ if active && !lettered => Role::SystemReserved,
        _ => Role::Data,
    }
}

/// A mounted partition/volume with filesystem and disk-layout details.
#[derive(Debug, Clone)]
pub struct Partition {
    /// Mount root, e.g. `C:\`, or the volume GUID path (`\\?\Volume{...}\`)
    /// for a partition without a drive letter (EFI, Recovery, System Reserved).
    pub root: String,
    /// Volume GUID path, e.g. `\\?\Volume{...}\`.
    pub volume_guid: String,
    pub kind: DriveKind,
    pub label: String,
    pub filesystem: String,
    pub style: Style,
    pub role: Role,
    pub disk_number: Option<u32>,
    pub partition_number: Option<u32>,
    /// Starting byte offset on the physical disk.
    pub offset: u64,
    /// Partition length in bytes (falls back to filesystem total size when
    /// partition IOCTLs are unavailable without administrator rights).
    pub size: u64,
    /// Total filesystem bytes, if mounted and readable.
    pub total: Option<u64>,
    /// Free filesystem bytes, if mounted and readable.
    pub free: Option<u64>,
    pub sector_size: u32,
    pub cluster_size: u32,
    /// GPT partition GUID, or MBR partition type hex (e.g. `0x07`).
    pub partition_id: String,
    /// GPT partition type GUID.
    pub partition_type: String,
    /// True for the Windows system drive (typically `C:\`).
    pub is_system: bool,
    /// True when this volume is a local fixed/removable NTFS or ReFS volume
    /// that Windows Volume Shadow Copy (VSS) can snapshot.
    pub vss_supported: bool,
}

impl Partition {
    /// True when the partition has a drive letter.
    pub fn lettered(&self) -> bool {
        !self.root.starts_with(r"\\")
    }

    /// Short name: the drive root, or the role/location of an unlettered
    /// partition (`EFI System`, `Disk 0, Part 4`).
    pub fn name(&self) -> String {
        if self.lettered() {
            return self.root.clone();
        }
        if self.role != Role::Data {
            return self.role.label().to_string();
        }
        match (self.disk_number, self.partition_number) {
            (Some(d), Some(p)) => format!("Disk {d}, Part {p}"),
            _ if !self.label.is_empty() => self.label.clone(),
            _ => "Volume".into(),
        }
    }

    /// True when a partition backup can read it: through a shadow copy, or
    /// live off a real disk partition (FAT volumes such as EFI System).
    /// Virtual drives without VSS (cloud-sync drives) can't be imaged.
    pub fn can_image(&self) -> bool {
        self.vss_supported || self.disk_number.is_some()
    }

    /// Used bytes on the filesystem, when known.
    pub fn used(&self) -> Option<u64> {
        Some(self.total?.saturating_sub(self.free?))
    }

    /// Short location label, e.g. `Disk 0, Part 3 · GPT`.
    pub fn location(&self) -> String {
        let mut parts = Vec::new();
        if let Some(d) = self.disk_number {
            if let Some(p) = self.partition_number {
                parts.push(format!("Disk {d}, Part {p}"));
            } else {
                parts.push(format!("Disk {d}"));
            }
        }
        if self.style != Style::Unknown {
            parts.push(self.style.label().to_string());
        }
        parts.join(" · ")
    }
}

/// List all local partitions that hold a volume, on GPT and MBR disks,
/// lettered or not (EFI, Recovery, System Reserved), in disk order.
/// Network shares and optical drives are left out.
pub fn list() -> Vec<Partition> {
    let mut out: Vec<Partition> = drives::list()
        .into_iter()
        .filter(|d| matches!(d.kind, DriveKind::Fixed | DriveKind::Removable))
        .map(from_drive)
        .collect();
    for guid in volume_guids() {
        if out.iter().any(|p| p.volume_guid.eq_ignore_ascii_case(&guid)) {
            continue;
        }
        // Lettered volumes left out above (optical, network) stay out.
        if mount_paths(&guid).iter().any(|m| normalize_letter(m).is_some()) {
            continue;
        }
        if let Some(p) = from_volume(&guid) {
            out.push(p);
        }
    }
    out.sort_by(|a, b| {
        (a.disk_number.unwrap_or(u32::MAX), a.offset, &a.root)
            .cmp(&(b.disk_number.unwrap_or(u32::MAX), b.offset, &b.root))
    });
    out
}

/// Inspect a single partition by drive root (`C:\`, `C:`, `c:\`) or volume
/// GUID path (`\\?\Volume{...}\`).
pub fn inspect(root: &str) -> Option<Partition> {
    let want = normalize_root(root)?;
    if want.starts_with(r"\\") {
        return from_volume(&want);
    }
    drives::list()
        .into_iter()
        .find(|d| d.root.eq_ignore_ascii_case(&want))
        .map(from_drive)
}

/// Normalize `C:`, `c:/`, `C:\` -> `Some("C:\\")`, and a volume GUID path to
/// `\\?\Volume{guid}\` (lowercase GUID, trailing `\`). `None` for anything else.
pub fn normalize_root(path: &str) -> Option<String> {
    normalize_letter(path).or_else(|| normalize_volume(path))
}

fn normalize_volume(path: &str) -> Option<String> {
    let t = path.trim().replace('/', "\\");
    let t = t.strip_suffix('\\').unwrap_or(&t);
    let rest = t.strip_prefix(r"\\?\").or_else(|| t.strip_prefix(r"\\.\"))?;
    // "Volume{" + 36-char GUID + "}"
    if rest.len() != 44 || !rest.is_char_boundary(7) || !rest[..7].eq_ignore_ascii_case("Volume{") || !rest.ends_with('}') {
        return None;
    }
    let guid = &rest[7..43];
    let ok = guid.char_indices().all(|(i, c)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            c == '-'
        } else {
            c.is_ascii_hexdigit()
        }
    });
    ok.then(|| format!(r"\\?\Volume{{{}}}\", guid.to_ascii_lowercase()))
}

fn normalize_letter(path: &str) -> Option<String> {
    let t = path.trim().replace('/', "\\");
    let t = t.strip_prefix(r"\\?\").unwrap_or(&t);
    let bytes = t.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &t[2..];
        if rest.is_empty() || rest == "\\" {
            return Some(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()));
        }
    }
    None
}

/// Every volume GUID path on the machine (`\\?\Volume{...}\`).
fn volume_guids() -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = [0u16; 128];
    let h = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if h == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        if let Some(v) = normalize_volume(&String::from_utf16_lossy(&buf[..end])) {
            out.push(v);
        }
        if unsafe { FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            break;
        }
    }
    unsafe {
        FindVolumeClose(h);
    }
    out
}

/// Drive letters and folders a volume is mounted at.
fn mount_paths(guid: &str) -> Vec<String> {
    let w = wide(guid);
    let mut buf = vec![0u16; 1024];
    let mut len = 0u32;
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut len)
    };
    if ok == 0 {
        return Vec::new();
    }
    buf.split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// A partition without a drive letter, addressed by its volume GUID path.
/// Volumes not backed by a disk partition (virtual drives) are skipped.
/// The volume on disk `disk` starting at byte `offset`, found by its
/// volume GUID path whatever its drive letter.
pub fn volume_at(disk: u32, offset: u64) -> Option<Partition> {
    volume_guids()
        .into_iter()
        .filter_map(|g| from_volume(&g))
        .find(|p| p.disk_number == Some(disk) && p.offset == offset)
}

fn from_volume(guid: &str) -> Option<Partition> {
    let d = drives::info(guid.to_string());
    if !matches!(d.kind, DriveKind::Fixed | DriveKind::Removable) {
        return None;
    }
    let p = from_drive(d);
    (p.disk_number.is_some() && p.partition_number.is_some()).then_some(p)
}

fn from_drive(d: Drive) -> Partition {
    let system_drive = std::env::var("SystemDrive")
        .ok()
        .and_then(|s| normalize_root(&s))
        .unwrap_or_else(|| "C:\\".into());
    let is_system = d.root.eq_ignore_ascii_case(&system_drive);
    let lettered = !d.root.starts_with(r"\\");
    let volume_guid = if lettered {
        query_volume_guid(&d.root)
    } else {
        d.root.clone()
    };
    let (sector_size, cluster_size) = query_geometry(&d.root);
    let vss_supported = matches!(d.kind, DriveKind::Fixed)
        && (d.filesystem.eq_ignore_ascii_case("NTFS") || d.filesystem.eq_ignore_ascii_case("ReFS"));

    let mut part = Partition {
        root: d.root.clone(),
        volume_guid,
        kind: d.kind,
        label: d.label,
        filesystem: d.filesystem,
        style: Style::Unknown,
        role: Role::Data,
        disk_number: None,
        partition_number: None,
        offset: 0,
        size: d.total.unwrap_or(0),
        total: d.total,
        free: d.free,
        sector_size,
        cluster_size,
        partition_id: String::new(),
        partition_type: String::new(),
        is_system,
        vss_supported,
    };

    query_device_ioctls(&device_path(&d.root), &mut part, lettered);
    part
}

/// Device path for volume IOCTLs and raw reads, without a trailing
/// backslash: `\\.\C:` or `\\?\Volume{...}`.
pub fn device_path(root: &str) -> String {
    if root.starts_with(r"\\") {
        root.trim_end_matches('\\').to_string()
    } else {
        format!(r"\\.\{}", root.trim_end_matches('\\'))
    }
}

fn query_device_ioctls(dev: &str, out: &mut Partition, lettered: bool) {
    let w = wide(dev);
    // Open with 0 access first: Windows allows IOCTL_STORAGE_GET_DEVICE_NUMBER
    // and IOCTL_DISK_GET_PARTITION_INFO_EX on volumes even without admin in
    // many setups, and always when elevated.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return;
    }

    let mut sdn = STORAGE_DEVICE_NUMBER::default();
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            null(),
            0,
            (&mut sdn as *mut STORAGE_DEVICE_NUMBER).cast::<c_void>(),
            std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    // Virtual drives report partition 0xFFFFFFFF: not a disk partition.
    if ok != 0 && sdn.PartitionNumber != u32::MAX && sdn.DeviceNumber != u32::MAX {
        out.disk_number = Some(sdn.DeviceNumber);
        if sdn.PartitionNumber > 0 {
            out.partition_number = Some(sdn.PartitionNumber);
        }
    }

    let mut info = PARTITION_INFORMATION_EX::default();
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_GET_PARTITION_INFO_EX,
            null(),
            0,
            (&mut info as *mut PARTITION_INFORMATION_EX).cast::<c_void>(),
            std::mem::size_of::<PARTITION_INFORMATION_EX>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok != 0 && out.disk_number.is_some() {
        out.offset = info.StartingOffset.max(0) as u64;
        if info.PartitionLength > 0 {
            out.size = info.PartitionLength as u64;
        }
        if info.PartitionNumber > 0 && info.PartitionNumber != u32::MAX {
            out.partition_number = Some(info.PartitionNumber);
        }
        match info.PartitionStyle {
            PARTITION_STYLE_GPT => {
                out.style = Style::Gpt;
                let gpt = unsafe { info.Anonymous.Gpt };
                out.partition_id = format_guid(&gpt.PartitionId);
                out.partition_type = format_guid(&gpt.PartitionType);
                out.role = gpt_role(&out.partition_type);
            }
            PARTITION_STYLE_MBR => {
                out.style = Style::Mbr;
                let mbr = unsafe { info.Anonymous.Mbr };
                out.partition_id = format!("0x{:02X}", mbr.PartitionType);
                out.role = mbr_role(mbr.PartitionType, mbr.BootIndicator, lettered);
            }
            PARTITION_STYLE_RAW => {
                out.style = Style::Raw;
            }
            _ => {}
        }
    } else {
        // Fallback for exact byte length on volumes without partition info.
        let mut len = GET_LENGTH_INFORMATION::default();
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_DISK_GET_LENGTH_INFO,
                null(),
                0,
                (&mut len as *mut GET_LENGTH_INFORMATION).cast::<c_void>(),
                std::mem::size_of::<GET_LENGTH_INFORMATION>() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok != 0 && len.Length > 0 {
            out.size = len.Length as u64;
        }
    }

    unsafe {
        CloseHandle(h);
    }
}

/// A physical disk that holds partitions.
#[derive(Debug, Clone, Default)]
pub struct Disk {
    pub number: u32,
    /// Vendor and product, e.g. `Samsung SSD 980 PRO 1TB`.
    pub model: String,
    /// Bus, e.g. `NVMe`, `SATA`, `USB`.
    pub bus: String,
    pub size: u64,
    pub removable: bool,
}

/// Model, bus and size of a physical disk. Works without administrator
/// rights: both IOCTLs accept a handle opened with no access.
pub fn disk(number: u32) -> Option<Disk> {
    let w = wide(&format!(r"\\.\PhysicalDrive{number}"));
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut out = Disk {
        number,
        ..Disk::default()
    };

    let mut geo = DISK_GEOMETRY_EX::default();
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            null(),
            0,
            (&mut geo as *mut DISK_GEOMETRY_EX).cast::<c_void>(),
            std::mem::size_of::<DISK_GEOMETRY_EX>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok != 0 && geo.DiskSize > 0 {
        out.size = geo.DiskSize as u64;
    }

    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut buf = vec![0u8; 1024];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&query as *const STORAGE_PROPERTY_QUERY).cast::<c_void>(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok != 0 && returned as usize >= std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
        let d = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()) };
        let text = |off: u32| -> String {
            let off = off as usize;
            if off == 0 || off >= buf.len() {
                return String::new();
            }
            let end = buf[off..].iter().position(|&b| b == 0).map_or(buf.len(), |e| off + e);
            String::from_utf8_lossy(&buf[off..end]).trim().to_string()
        };
        let vendor = text(d.VendorIdOffset);
        let product = text(d.ProductIdOffset);
        out.model = if vendor.is_empty() || product.starts_with(&vendor) {
            product
        } else {
            format!("{vendor} {product}")
        };
        out.removable = d.RemovableMedia;
        out.bus = bus_label(d.BusType).to_string();
    }

    unsafe {
        CloseHandle(h);
    }
    Some(out)
}

/// One entry of a disk's partition table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutEntry {
    /// 0 for an MBR extended container.
    pub number: u32,
    pub offset: u64,
    pub length: u64,
    /// GPT type GUID, or MBR type as `0x07`.
    pub kind: String,
    /// GPT partition GUID (empty for MBR).
    pub id: String,
    /// An MBR extended or logical-chain container (holds EBRs, not data).
    pub container: bool,
}

/// A disk's partition table and state (needs administrator rights).
#[derive(Debug, Clone, Default)]
pub struct DiskLayout {
    pub style: String,
    /// (partition number, offset, length) of each partition.
    pub parts: Vec<(u32, u64, u64)>,
    /// Every table entry, containers too, in table order.
    pub entries: Vec<LayoutEntry>,
    /// GPT disk GUID, or `mbr-XXXXXXXX` (the MBR signature); empty for a
    /// blank disk.
    pub id: String,
    pub sector_size: u32,
    pub size: u64,
    /// Where partitions may go: the GPT usable range, or after the first
    /// MiB for MBR and uninitialized disks.
    pub usable_start: u64,
    pub usable_end: u64,
    pub writable: bool,
    pub offline: bool,
}

const MIB: u64 = 1 << 20;

impl DiskLayout {
    /// The largest unallocated stretch, aligned to 1 MiB: (offset, length).
    pub fn largest_free(&self) -> (u64, u64) {
        let mut parts: Vec<(u64, u64)> = self.parts.iter().map(|&(_, o, l)| (o, o + l)).collect();
        parts.sort();
        let mut best = (0, 0);
        let mut at = self.usable_start;
        let mut gap = |from: u64, to: u64| {
            let a = from.div_ceil(MIB) * MIB;
            let b = to / MIB * MIB;
            if b > a && b - a > best.1 {
                best = (a, b - a);
            }
        };
        for (s, e) in parts {
            if s > at {
                gap(at, s.min(self.usable_end));
            }
            at = at.max(e);
        }
        if self.usable_end > at {
            gap(at, self.usable_end);
        }
        best
    }
}

/// Read disk `number`'s partition table with IOCTL_DISK_GET_DRIVE_LAYOUT_EX.
pub fn layout(number: u32) -> Option<DiskLayout> {
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::System::Ioctl::{
        DRIVE_LAYOUT_INFORMATION_EX, GET_DISK_ATTRIBUTES, IOCTL_DISK_GET_DISK_ATTRIBUTES,
        IOCTL_DISK_GET_DRIVE_LAYOUT_EX, IOCTL_DISK_IS_WRITABLE,
    };
    let w = wide(&format!(r"\\.\PhysicalDrive{number}"));
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let ioctl = |code: u32, out: &mut [u8]| -> Option<u32> {
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(h, code, null(), 0, out.as_mut_ptr().cast::<c_void>(), out.len() as u32, &mut returned, null_mut())
        };
        (ok != 0).then_some(returned)
    };
    let mut geo = vec![0u8; std::mem::size_of::<DISK_GEOMETRY_EX>()];
    let (size, sector_size) = ioctl(IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &mut geo)
        .map(|_| {
            let g = unsafe { std::ptr::read_unaligned(geo.as_ptr().cast::<DISK_GEOMETRY_EX>()) };
            (g.DiskSize as u64, g.Geometry.BytesPerSector)
        })
        .unwrap_or((0, 0));
    let mut buf = vec![0u8; 64 * 1024];
    let got = ioctl(IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &mut buf);
    let writable = ioctl(IOCTL_DISK_IS_WRITABLE, &mut []).is_some();
    let mut attrs = vec![0u8; std::mem::size_of::<GET_DISK_ATTRIBUTES>()];
    let offline = ioctl(IOCTL_DISK_GET_DISK_ATTRIBUTES, &mut attrs)
        .map(|_| unsafe { std::ptr::read_unaligned(attrs.as_ptr().cast::<GET_DISK_ATTRIBUTES>()) }.Attributes & 1 != 0)
        .unwrap_or(false);
    unsafe {
        CloseHandle(h);
    }
    got?;
    let head = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<DRIVE_LAYOUT_INFORMATION_EX>()) };
    let entries = std::mem::offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
    let mut out = DiskLayout {
        size,
        sector_size: if sector_size == 0 { 512 } else { sector_size },
        writable,
        offline,
        usable_start: MIB,
        usable_end: size,
        ..Default::default()
    };
    let gpt_disk = head.PartitionStyle as i32 == PARTITION_STYLE_GPT;
    let one = std::mem::size_of::<PARTITION_INFORMATION_EX>();
    for i in 0..head.PartitionCount as usize {
        let at = entries + i * one;
        if at + one > buf.len() {
            break;
        }
        let p = unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast::<PARTITION_INFORMATION_EX>()) };
        // Extended MBR containers (number 0) take space too.
        if p.PartitionLength > 0 {
            out.parts.push((p.PartitionNumber, p.StartingOffset as u64, p.PartitionLength as u64));
            let (kind, id, container) = if gpt_disk {
                let g = unsafe { p.Anonymous.Gpt };
                (format_guid(&g.PartitionType), format_guid(&g.PartitionId), false)
            } else {
                let t = unsafe { p.Anonymous.Mbr }.PartitionType;
                (format!("0x{t:02X}"), String::new(), matches!(t, 0x05 | 0x0F | 0x85))
            };
            out.entries.push(LayoutEntry {
                number: p.PartitionNumber,
                offset: p.StartingOffset as u64,
                length: p.PartitionLength as u64,
                kind,
                id,
                container,
            });
        }
    }
    let style = head.PartitionStyle as i32;
    if style == PARTITION_STYLE_GPT {
        out.style = "GPT".into();
        let g = unsafe { head.Anonymous.Gpt };
        out.id = format_guid(&g.DiskId);
        out.usable_start = g.StartingUsableOffset as u64;
        out.usable_end = (g.StartingUsableOffset + g.UsableLength) as u64;
    } else if style == PARTITION_STYLE_MBR && (unsafe { head.Anonymous.Mbr.Signature } != 0 || !out.parts.is_empty()) {
        out.style = "MBR".into();
        out.id = format!("mbr-{:08x}", unsafe { head.Anonymous.Mbr.Signature });
    } else {
        // Uninitialized (it reads as MBR with no signature and nothing on
        // it): room for a GPT at both ends once it is made one.
        out.style = "RAW".into();
        out.usable_end = size.saturating_sub(MIB);
    }
    Some(out)
}

impl DiskLayout {
    /// Partitions that hold data (not MBR containers), in disk order.
    pub fn data_entries(&self) -> Vec<&LayoutEntry> {
        let mut v: Vec<&LayoutEntry> = self.entries.iter().filter(|e| !e.container && e.number != 0).collect();
        v.sort_by_key(|e| e.offset);
        v
    }
}

/// Disk numbers that answer, in order (gaps in numbering allowed).
pub fn disk_numbers() -> Vec<u32> {
    let mut out = Vec::new();
    let mut misses = 0;
    for n in 0..128u32 {
        if disk(n).is_some() {
            out.push(n);
            misses = 0;
        } else {
            misses += 1;
            if misses > 16 {
                break;
            }
        }
    }
    out
}

/// A whole-disk job source: `disk:<GPT disk GUID>` or `disk:mbr-<signature>`.
pub fn disk_source(id: &str) -> String {
    format!("disk:{id}")
}

/// The disk id in a `disk:...` source.
pub fn parse_disk_source(s: &str) -> Option<&str> {
    let t = s.trim();
    let rest = t.get(..5).filter(|p| p.eq_ignore_ascii_case("disk:")).map(|_| &t[5..])?;
    (!rest.is_empty()).then_some(rest)
}

/// The number of the disk whose id is `id` (needs administrator rights).
pub fn find_disk(id: &str) -> Option<u32> {
    disk_numbers()
        .into_iter()
        .find(|&n| layout(n).is_some_and(|l| !l.id.is_empty() && l.id.eq_ignore_ascii_case(id)))
}

fn bus_label(bus: i32) -> &'static str {
    match bus {
        1 => "SCSI",
        2 => "ATAPI",
        3 => "ATA",
        4 => "1394",
        5 => "SSA",
        6 => "Fibre",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 | 15 => "Virtual",
        16 => "Storage Spaces",
        17 => "NVMe",
        18 => "SCM",
        19 => "UFS",
        _ => "",
    }
}

/// The bus of the disk under a device (`\\.\C:`), and whether its media is
/// removable. `None` when it can't be asked (a share, a subst drive, a
/// volume spread over several disks).
fn bus_of(dev: &str) -> Option<(i32, bool)> {
    let w = wide(dev);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut buf = vec![0u8; 1024];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&query as *const STORAGE_PROPERTY_QUERY).cast::<c_void>(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    unsafe {
        CloseHandle(h);
    }
    (ok != 0 && returned as usize >= std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>()).then(|| {
        let d = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()) };
        (d.BusType, d.RemovableMedia)
    })
}

/// A disk on this bus sits inside the PC: SCSI, ATA, RAID, SAS, SATA,
/// Storage Spaces, NVMe, SCM, UFS. Not USB, FireWire, SD/MMC, iSCSI or
/// Fibre Channel, nor a virtual disk (an attached VHD).
fn internal_bus(bus: i32) -> bool {
    matches!(bus, 1 | 3 | 8 | 10 | 11 | 16 | 17 | 18 | 19)
}

/// Whether `path` is on a physical disk inside this PC: a fixed drive
/// letter on an internal bus, not a network share, nor a drive attached
/// over USB, FireWire, an SD slot, iSCSI, nor a VHD, optical or RAM drive.
/// Unknown counts as not. Each drive is asked once a minute at most.
pub fn internal(path: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static SEEN: Mutex<Option<HashMap<char, (bool, Instant)>>> = Mutex::new(None);

    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let b = path.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
        return false;
    }
    let letter = (b[0] as char).to_ascii_uppercase();
    {
        let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((on, at)) = seen.as_ref().and_then(|m| m.get(&letter))
            && at.elapsed() < Duration::from_secs(60)
        {
            return *on;
        }
    }
    let on = drives::kind(&format!("{letter}:\\")) == DriveKind::Fixed
        && bus_of(&format!(r"\\.\{letter}:")).is_some_and(|(bus, removable)| internal_bus(bus) && !removable);
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(letter, (on, Instant::now()));
    on
}

fn query_volume_guid(root: &str) -> String {
    let w = wide(root);
    let mut buf = [0u16; 128];
    let ok = unsafe { GetVolumeNameForVolumeMountPointW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        return String::new();
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn query_geometry(root: &str) -> (u32, u32) {
    let w = wide(root);
    let (mut spc, mut bps, mut free_c, mut total_c) = (0u32, 0u32, 0u32, 0u32);
    let ok = unsafe { GetDiskFreeSpaceW(w.as_ptr(), &mut spc, &mut bps, &mut free_c, &mut total_c) };
    if ok != 0 {
        (bps, spc.saturating_mul(bps))
    } else {
        (0, 0)
    }
}

fn format_guid(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lettered_internal_disks_are_internal() {
        assert!(!internal(r"\\server\share\folder"));
        assert!(!internal(r"\\?\UNC\server\share"));
        assert!(!internal(""));
        assert!(!internal("relative\\path"));
        assert!(internal_bus(17) && internal_bus(11));
        assert!(!internal_bus(7) && !internal_bus(9) && !internal_bus(14) && !internal_bus(15) && !internal_bus(12));
    }

    #[test]
    fn normalizes_partition_roots() {
        assert_eq!(normalize_root("c:"), Some("C:\\".into()));
        assert_eq!(normalize_root("c:\\"), Some("C:\\".into()));
        assert_eq!(normalize_root("d:/"), Some("D:\\".into()));
        assert_eq!(normalize_root(r"\\?\E:\"), Some("E:\\".into()));
        assert_eq!(normalize_root(r"C:\Users"), None);
        assert_eq!(normalize_root(r"\\server\share"), None);
        assert_eq!(normalize_root(""), None);
        let g = r"\\?\Volume{0A1B2C3D-0000-1111-2222-333344445555}";
        let want = r"\\?\Volume{0a1b2c3d-0000-1111-2222-333344445555}\";
        assert_eq!(normalize_root(g).as_deref(), Some(want));
        assert_eq!(normalize_root(&format!("{g}\\")).as_deref(), Some(want));
        assert_eq!(normalize_root(r"\\?\Volume{nope}\"), None);
    }

    #[test]
    fn roles_for_gpt_and_mbr() {
        assert_eq!(gpt_role("C12A7328-F81F-11D2-BA4B-00A0C93EC93B"), Role::Efi);
        assert_eq!(gpt_role(GPT_RECOVERY), Role::Recovery);
        assert_eq!(gpt_role(GPT_MSR), Role::MsReserved);
        assert_eq!(gpt_role("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7"), Role::Data);
        assert_eq!(mbr_role(0xEF, false, false), Role::Efi);
        assert_eq!(mbr_role(0x27, false, false), Role::Recovery);
        assert_eq!(mbr_role(0x07, true, false), Role::SystemReserved);
        assert_eq!(mbr_role(0x07, true, true), Role::Data);
        assert_eq!(mbr_role(0x07, false, false), Role::Data);
    }

    #[test]
    fn lists_unlettered_partitions_by_volume_path() {
        for p in list().iter().filter(|p| !p.lettered()) {
            assert_eq!(normalize_root(&p.root).as_deref(), Some(p.root.as_str()));
            assert!(p.disk_number.is_some() && p.partition_number.is_some());
            let again = inspect(&p.root).expect("inspect by volume path");
            assert_eq!(again.offset, p.offset);
        }
    }

    #[test]
    fn lists_system_partition() {
        let parts = list();
        assert!(!parts.is_empty(), "expected at least one partition");
        let sys = parts.iter().find(|p| p.is_system).expect("system partition");
        assert!(sys.size > 0);
        assert!(sys.sector_size > 0);
        assert!(sys.cluster_size >= sys.sector_size);
    }
}
