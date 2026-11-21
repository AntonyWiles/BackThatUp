//! Enumerate drive letters with type, label, filesystem and free space.

use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    Unknown,
    Removable,
    Fixed,
    Network,
    Optical,
    RamDisk,
}

impl DriveKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DriveKind::Unknown => "unknown",
            DriveKind::Removable => "removable",
            DriveKind::Fixed => "fixed",
            DriveKind::Network => "network",
            DriveKind::Optical => "optical",
            DriveKind::RamDisk => "ramdisk",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Drive {
    /// Root path, e.g. `C:\`.
    pub root: String,
    pub kind: DriveKind,
    pub label: String,
    pub filesystem: String,
    /// `None` when the drive has no media or can't be queried.
    pub total: Option<u64>,
    pub free: Option<u64>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// List every drive letter currently present.
pub fn list() -> Vec<Drive> {
    // SAFETY: no arguments; returns a bitmask of present drive letters.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();

    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let root = format!("{}:\\", (b'A' + i as u8) as char);
        let root_w = wide(&root);

        // SAFETY: root_w is a valid NUL-terminated wide string.
        let kind = match unsafe { GetDriveTypeW(root_w.as_ptr()) } {
            2 => DriveKind::Removable,
            3 => DriveKind::Fixed,
            4 => DriveKind::Network,
            5 => DriveKind::Optical,
            6 => DriveKind::RamDisk,
            _ => DriveKind::Unknown,
        };

        let mut label = [0u16; 261];
        let mut fs = [0u16; 261];
        // SAFETY: buffers are sized as passed; null pointers are permitted for
        // the outputs we don't need.
        let have_info = unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                label.as_mut_ptr(),
                label.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        } != 0;

        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: output pointers reference live u64 locals.
        let have_space =
            unsafe { GetDiskFreeSpaceExW(root_w.as_ptr(), &mut avail, &mut total, &mut free) } != 0;

        out.push(Drive {
            root,
            kind,
            label: if have_info {
                from_wide(&label)
            } else {
                String::new()
            },
            filesystem: if have_info {
                from_wide(&fs)
            } else {
                String::new()
            },
            total: have_space.then_some(total),
            free: have_space.then_some(free),
        });
    }
    out
}
