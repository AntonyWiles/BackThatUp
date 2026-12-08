//! Drives named by their volume serial number or label instead of a drive
//! letter, so a USB drive still works when Windows gives it another letter.
//!
//! A destination can start with `%SERIAL=1A2B-3C4D%` or `%LABEL=Backup 2%`
//! in place of the drive: `%SERIAL=1A2B-3C4D%\backups\docs` is the
//! `backups\docs` folder on whichever drive has that serial number now.

use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, GetVolumePathNameW,
};

const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;

/// A drive letter and what names its volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// `E:\`, or a share's root for network paths.
    pub root: String,
    /// The volume serial number, as `1A2B-3C4D`; empty if unknown.
    pub serial: String,
    pub label: String,
}

/// How a destination names its drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    Serial(String),
    Label(String),
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// `1A2B-3C4D` from the 32-bit serial number.
pub fn serial_text(n: u32) -> String {
    format!("{:04X}-{:04X}", n >> 16, n & 0xFFFF)
}

/// Serial number and label of the volume whose root is `root` (`E:\`).
fn query(root: &str) -> Option<(String, String)> {
    let w = wide(root);
    let mut label = [0u16; 261];
    let mut serial = 0u32;
    // SAFETY: `w` is NUL-terminated; buffers are sized as passed; unused
    // outputs are null.
    let ok = unsafe {
        GetVolumeInformationW(
            w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    } != 0;
    ok.then(|| (serial_text(serial), from_wide(&label)))
}

/// Every drive letter with a volume in it, network drives and CD drives
/// left out (asking them can take seconds).
pub fn volumes() -> Vec<Volume> {
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 2..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let root = format!("{}:\\", (b'A' + i as u8) as char);
        // SAFETY: NUL-terminated root path.
        let t = unsafe { GetDriveTypeW(wide(&root).as_ptr()) };
        if t == DRIVE_REMOTE || t == DRIVE_CDROM {
            continue;
        }
        if let Some((serial, label)) = query(&root) {
            out.push(Volume { root, serial, label });
        }
    }
    out
}

/// The `%SERIAL=…%` or `%LABEL=…%` a path starts with, and the rest of it
/// (without the leading `\`). None for an ordinary path.
pub fn parse(path: &str) -> Option<(Named, &str)> {
    let p = path.trim();
    let body = p.strip_prefix('%')?;
    let end = body.find('%')?;
    let (tag, rest) = (&body[..end], &body[end + 1..]);
    let (key, value) = tag.split_once('=')?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let named = if key.trim().eq_ignore_ascii_case("serial") {
        Named::Serial(value.to_ascii_uppercase())
    } else if key.trim().eq_ignore_ascii_case("label") {
        Named::Label(value.to_string())
    } else {
        return None;
    };
    Some((named, rest.trim_start_matches(['\\', '/'])))
}

/// Does `path` name its drive by serial number or label?
pub fn is_named(path: &str) -> bool {
    parse(path).is_some()
}

/// The drive `named` is in now, from `vols`.
fn find<'a>(named: &Named, vols: &'a [Volume]) -> Result<&'a Volume, String> {
    let hits: Vec<&Volume> = vols
        .iter()
        .filter(|v| match named {
            Named::Serial(s) => v.serial.eq_ignore_ascii_case(s),
            Named::Label(l) => v.label.eq_ignore_ascii_case(l),
        })
        .collect();
    match (hits.as_slice(), named) {
        ([one], _) => Ok(one),
        ([], Named::Serial(s)) => Err(format!("no drive with the serial number {s} is plugged in")),
        ([], Named::Label(l)) => Err(format!("no drive labelled '{l}' is plugged in")),
        (_, Named::Serial(s)) => Err(format!("more than one drive has the serial number {s}")),
        (_, Named::Label(l)) => Err(format!(
            "more than one drive is labelled '{l}' ({}); name the drive by its serial number instead",
            hits.iter().map(|v| v.root.trim_end_matches('\\')).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// `path` with its `%SERIAL=…%` or `%LABEL=…%` swapped for the drive that
/// has it now, in `vols`. An ordinary path comes back as it is.
pub fn resolve_in(path: &str, vols: &[Volume]) -> Result<String, String> {
    let Some((named, rest)) = parse(path) else {
        return Ok(path.to_string());
    };
    let v = find(&named, vols)?;
    Ok(if rest.is_empty() { v.root.clone() } else { format!("{}{rest}", v.root) })
}

/// [`resolve_in`] with the drives plugged in now.
pub fn resolve(path: &str) -> Result<String, String> {
    if !is_named(path) {
        return Ok(path.to_string());
    }
    resolve_in(path, &volumes())
}

/// [`resolve`], or the path as written if its drive isn't there.
pub fn resolve_or_raw(path: &str) -> String {
    resolve(path).unwrap_or_else(|_| path.to_string())
}

/// The root of the volume `path` is on (`E:\`, `\\server\share\`), found
/// from the path itself or its nearest folder that exists.
pub fn root_of(path: &str) -> Option<String> {
    let mut p = std::path::PathBuf::from(path.trim());
    while !p.exists() {
        if !p.pop() {
            return None;
        }
    }
    let w = wide(&p.to_string_lossy());
    let mut buf = [0u16; 1024];
    // SAFETY: `w` is NUL-terminated; `buf` is as long as passed.
    let ok = unsafe { GetVolumePathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } != 0;
    ok.then(|| from_wide(&buf))
}

/// Volume serial number, label and free bytes for the drive `path` is on.
/// Slow on a network share that is gone: keep it off the UI thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Where {
    pub serial: String,
    pub label: String,
    pub free: Option<u64>,
}

pub fn where_is(path: &str) -> Where {
    let Some(root) = root_of(path) else {
        return Where::default();
    };
    let (serial, label) = query(&root).unwrap_or_default();
    let w = wide(&root);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `w` is NUL-terminated; outputs reference live locals.
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } != 0;
    Where { serial, label, free: ok.then_some(avail) }
}

/// The ways to write `path`: as it is, by its drive's serial number, and by
/// its drive's label (when it has one no other drive shares). A path that
/// already names its drive gives the forms of the drive it is on now.
pub fn alternatives(path: &str) -> Vec<String> {
    alternatives_in(path, &volumes())
}

pub fn alternatives_in(path: &str, vols: &[Volume]) -> Vec<String> {
    let real = resolve_in(path, vols).unwrap_or_else(|_| path.to_string());
    let mut out = vec![real.clone()];
    let Some(v) = vols.iter().find(|v| {
        real.get(..v.root.len()).is_some_and(|h| h.eq_ignore_ascii_case(&v.root))
            || real.eq_ignore_ascii_case(v.root.trim_end_matches('\\'))
    }) else {
        if path != real {
            out.push(path.to_string());
        }
        return out;
    };
    let rest = real.get(v.root.len()..).unwrap_or("");
    let tail = if rest.is_empty() { String::new() } else { format!("\\{rest}") };
    if !v.serial.is_empty() {
        out.push(format!("%SERIAL={}%{tail}", v.serial));
    }
    let unique = vols.iter().filter(|o| o.label.eq_ignore_ascii_case(&v.label)).count() == 1;
    if !v.label.is_empty() && unique && !v.label.contains('%') {
        out.push(format!("%LABEL={}%{tail}", v.label));
    }
    out
}

/// The drive part of `path` in words, for display: "the drive labelled
/// 'Backup' (now E:)".
pub fn describe(path: &str) -> Option<String> {
    let (named, _) = parse(path)?;
    let now = resolve(path).ok().and_then(|p| Path::new(&p).components().next().map(|c| {
        c.as_os_str().to_string_lossy().into_owned()
    }));
    let what = match named {
        Named::Serial(s) => format!("the drive with serial number {s}"),
        Named::Label(l) => format!("the drive labelled '{l}'"),
    };
    Some(match now {
        Some(d) => format!("{what} (now {d})"),
        None => format!("{what} (not plugged in)"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vols() -> Vec<Volume> {
        vec![
            Volume { root: r"C:\".into(), serial: "1111-2222".into(), label: "Windows".into() },
            Volume { root: r"K:\".into(), serial: "1A2B-3C4D".into(), label: "Travel Disk".into() },
            Volume { root: r"F:\".into(), serial: "AAAA-BBBB".into(), label: "Twin".into() },
            Volume { root: r"G:\".into(), serial: "CCCC-DDDD".into(), label: "twin".into() },
        ]
    }

    #[test]
    fn names_resolve_to_the_drive_that_has_them() {
        let v = vols();
        assert_eq!(resolve_in(r"%SERIAL=1A2B-3C4D%\backups\docs", &v).unwrap(), r"K:\backups\docs");
        assert_eq!(resolve_in(r"%LABEL=travel disk%\backups", &v).unwrap(), r"K:\backups");
        assert_eq!(resolve_in(r"%label=Travel Disk%", &v).unwrap(), r"K:\");
        assert_eq!(resolve_in(r"D:\plain", &v).unwrap(), r"D:\plain");
        assert!(resolve_in(r"%SERIAL=0000-0000%\x", &v).unwrap_err().contains("plugged in"));
        assert!(resolve_in(r"%LABEL=Twin%\x", &v).unwrap_err().contains("more than one"));
        assert!(parse(r"%DRIVE=E%\x").is_none());
        assert!(parse(r"%SERIAL=%\x").is_none());
    }

    #[test]
    fn alternatives_for_a_path() {
        let v = vols();
        assert_eq!(
            alternatives_in(r"K:\backups\docs", &v),
            [r"K:\backups\docs", r"%SERIAL=1A2B-3C4D%\backups\docs", r"%LABEL=Travel Disk%\backups\docs"]
        );
        // Labels two drives share are left out.
        assert_eq!(alternatives_in(r"F:\x", &v), [r"F:\x", r"%SERIAL=AAAA-BBBB%\x"]);
        assert_eq!(
            alternatives_in(r"%LABEL=Travel Disk%\a", &v),
            [r"K:\a", r"%SERIAL=1A2B-3C4D%\a", r"%LABEL=Travel Disk%\a"]
        );
        assert_eq!(alternatives_in(r"\\nas\share\x", &v), [r"\\nas\share\x"]);
    }

    #[test]
    fn serials_print_as_windows_does() {
        assert_eq!(serial_text(0x1A2B_3C4D), "1A2B-3C4D");
        assert_eq!(serial_text(0x0001_000A), "0001-000A");
    }
}
