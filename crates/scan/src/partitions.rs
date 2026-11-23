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
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDiskFreeSpaceW,
    GetVolumeNameForVolumeMountPointW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO, IOCTL_DISK_GET_PARTITION_INFO_EX,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, PARTITION_INFORMATION_EX, PARTITION_STYLE_GPT,
    PARTITION_STYLE_MBR, PARTITION_STYLE_RAW, STORAGE_DEVICE_NUMBER,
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

/// A mounted partition/volume with filesystem and disk-layout details.
#[derive(Debug, Clone)]
pub struct Partition {
    /// Mount root, e.g. `C:\`.
    pub root: String,
    /// Volume GUID path, e.g. `\\?\Volume{...}\`.
    pub volume_guid: String,
    pub kind: DriveKind,
    pub label: String,
    pub filesystem: String,
    pub style: Style,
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

/// List all local mounted partitions (excluding network shares and optical drives).
pub fn list() -> Vec<Partition> {
    drives::list()
        .into_iter()
        .filter(|d| matches!(d.kind, DriveKind::Fixed | DriveKind::Removable))
        .map(from_drive)
        .collect()
}

/// Inspect a single partition by drive root (e.g. `C:\`, `C:`, `c:\`).
pub fn inspect(root: &str) -> Option<Partition> {
    let want = normalize_root(root)?;
    drives::list()
        .into_iter()
        .find(|d| d.root.eq_ignore_ascii_case(&want))
        .map(from_drive)
}

/// Normalize `C:`, `c:/`, `C:\` -> `Some("C:\\")`. Returns `None` for non-root paths.
pub fn normalize_root(path: &str) -> Option<String> {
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

fn from_drive(d: Drive) -> Partition {
    let system_drive = std::env::var("SystemDrive")
        .ok()
        .and_then(|s| normalize_root(&s))
        .unwrap_or_else(|| "C:\\".into());
    let is_system = d.root.eq_ignore_ascii_case(&system_drive);
    let volume_guid = query_volume_guid(&d.root);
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

    // Device path for volume IOCTLs: `\\.\C:` (no trailing backslash).
    let dev = format!(r"\\.\{}", d.root.trim_end_matches('\\'));
    query_device_ioctls(&dev, &mut part);
    part
}

fn query_device_ioctls(dev: &str, out: &mut Partition) {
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
    if ok != 0 {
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
    if ok != 0 {
        out.offset = info.StartingOffset.max(0) as u64;
        if info.PartitionLength > 0 {
            out.size = info.PartitionLength as u64;
        }
        if info.PartitionNumber > 0 {
            out.partition_number = Some(info.PartitionNumber);
        }
        match info.PartitionStyle {
            PARTITION_STYLE_GPT => {
                out.style = Style::Gpt;
                let gpt = unsafe { info.Anonymous.Gpt };
                out.partition_id = format_guid(&gpt.PartitionId);
                out.partition_type = format_guid(&gpt.PartitionType);
            }
            PARTITION_STYLE_MBR => {
                out.style = Style::Mbr;
                let mbr = unsafe { info.Anonymous.Mbr };
                out.partition_id = format!("0x{:02X}", mbr.PartitionType);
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
    fn normalizes_partition_roots() {
        assert_eq!(normalize_root("c:"), Some("C:\\".into()));
        assert_eq!(normalize_root("c:\\"), Some("C:\\".into()));
        assert_eq!(normalize_root("d:/"), Some("D:\\".into()));
        assert_eq!(normalize_root(r"\\?\E:\"), Some("E:\\".into()));
        assert_eq!(normalize_root(r"C:\Users"), None);
        assert_eq!(normalize_root(r"\\server\share"), None);
        assert_eq!(normalize_root(""), None);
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
