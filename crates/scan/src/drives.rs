//! Enumerate drive letters with type, label, filesystem and free space.

use std::path::PathBuf;

use windows_sys::Win32::NetworkManagement::WNet::{
    CONNECT_INTERACTIVE, CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection3W,
    WNetGetConnectionW,
};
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
        out.push(info(format!("{}:\\", (b'A' + i as u8) as char)));
    }
    out
}

/// The type of drive at a root (`C:\`), without asking the drive itself.
pub fn kind(root: &str) -> DriveKind {
    let root_w = wide(root);
    // SAFETY: root_w is a valid NUL-terminated wide string.
    match unsafe { GetDriveTypeW(root_w.as_ptr()) } {
        2 => DriveKind::Removable,
        3 => DriveKind::Fixed,
        4 => DriveKind::Network,
        5 => DriveKind::Optical,
        6 => DriveKind::RamDisk,
        _ => DriveKind::Unknown,
    }
}

/// Type, label, filesystem and space for one root: `C:\` or a volume GUID
/// path such as `\\?\Volume{...}\`.
pub fn info(root: String) -> Drive {
    let root_w = wide(&root);

    let kind = kind(&root);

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

    Drive {
        root,
        kind,
        label: if have_info { from_wide(&label) } else { String::new() },
        filesystem: if have_info { from_wide(&fs) } else { String::new() },
        total: have_space.then_some(total),
        free: have_space.then_some(free),
    }
}

/// Free (available to us) and total bytes on the volume holding `path`, or
/// its nearest folder that exists. Works for `\\server\share` paths too.
/// It can be slow on a network share, so keep it off the UI thread.
pub fn space(path: &str) -> Option<(u64, u64)> {
    let mut p = PathBuf::from(path.trim());
    while !p.is_dir() {
        if !p.pop() {
            return None;
        }
    }
    let mut s = p.to_string_lossy().into_owned();
    if !s.ends_with('\\') {
        s.push('\\');
    }
    let w = wide(&s);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `w` is NUL-terminated; outputs reference live u64 locals.
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } != 0;
    ok.then_some((avail, total))
}

/// Mapped network drives: letter and the share it points at, such as
/// `('T', r"\\nas\backups")`.
pub fn network_mappings() -> Vec<(char, String)> {
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let local = wide(&format!("{letter}:"));
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `local` is NUL-terminated; `buf` holds `len` u16s.
        if unsafe { WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len) } == 0 {
            let unc = from_wide(&buf);
            if !unc.is_empty() {
                out.push((letter, unc));
            }
        }
    }
    out
}

/// Map `letter:` to the share `unc` for this logon session (not
/// remembered). Does nothing if the letter is already in use. With no
/// `owner` it only uses saved credentials; with the main window as `owner`
/// Windows asks for a name and password, in front of it, if the share needs
/// them.
pub fn reconnect(letter: char, unc: &str, owner: Option<isize>) -> Result<(), String> {
    let letter = letter.to_ascii_uppercase();
    if !letter.is_ascii_uppercase() || !unc.starts_with("\\\\") {
        return Err(format!("not a network drive: {letter}: = {unc}"));
    }
    // SAFETY: no arguments.
    if unsafe { GetLogicalDrives() } & (1 << (letter as u8 - b'A')) != 0 {
        return Ok(());
    }
    let mut local = wide(&format!("{letter}:"));
    let mut remote = wide(unc);
    // SAFETY: all-zero is a valid empty NETRESOURCEW.
    let mut res: NETRESOURCEW = unsafe { std::mem::zeroed() };
    res.dwType = RESOURCETYPE_DISK;
    res.lpLocalName = local.as_mut_ptr();
    res.lpRemoteName = remote.as_mut_ptr();
    // SAFETY: `res` and the strings it points at outlive the call; null
    // password and user mean "current or saved credentials".
    let err = unsafe {
        WNetAddConnection3W(
            owner.map_or(std::ptr::null_mut(), |h| h as *mut _),
            &res,
            std::ptr::null(),
            std::ptr::null(),
            if owner.is_some() { CONNECT_TEMPORARY | CONNECT_INTERACTIVE } else { CONNECT_TEMPORARY },
        )
    };
    if err == 0 {
        Ok(())
    } else {
        Err(format!(
            "could not connect {letter}: to {unc}: {}",
            std::io::Error::from_raw_os_error(err as i32)
        ))
    }
}
