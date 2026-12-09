//! Windows shell glue for the explorer: the user's known folders, opening
//! things, the properties dialog, Explorer's own file operations (with their
//! progress, conflict and recycle bin handling), the file clipboard in
//! Explorer's format, file icons and the window's title bar colours.
//!
//! Nothing here knows about egui; the GUI calls in with plain paths.

pub mod caption;
pub mod clipboard;
pub mod drag;
pub mod everything;
pub mod fileop;
pub use fileop::{disk_path, verbatim};
pub mod icons;
pub mod menu;
pub mod watch;

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
    FOLDERID_Profile, FOLDERID_Videos, SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
    SHGetKnownFolderPath, ShellExecuteExW,
};
use windows_sys::core::GUID;

static OWNER: AtomicIsize = AtomicIsize::new(0);

/// The main window, which owns the clipboard and parents the shell's dialogs.
pub fn set_owner(hwnd: isize) {
    OWNER.store(hwnd, Ordering::Relaxed);
}

/// The main window's handle (0 before it is made).
pub fn main_window() -> isize {
    OWNER.load(Ordering::Relaxed)
}

pub(crate) fn owner() -> *mut c_void {
    OWNER.load(Ordering::Relaxed) as *mut c_void
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// The shell needs COM on the calling thread. Safe to call again.
pub fn com_init() {
    // SAFETY: plain initialisation; a second call or a different apartment
    // already set up on this thread just returns an error code we ignore.
    unsafe {
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
    }
}

/// Which of the user's standard folders a known folder is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Known {
    Desktop,
    Downloads,
    Documents,
    Pictures,
    Music,
    Videos,
    Profile,
}

impl Known {
    pub const PINNED: [Known; 6] = [
        Known::Desktop,
        Known::Downloads,
        Known::Documents,
        Known::Pictures,
        Known::Music,
        Known::Videos,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Known::Desktop => "Desktop",
            Known::Downloads => "Downloads",
            Known::Documents => "Documents",
            Known::Pictures => "Pictures",
            Known::Music => "Music",
            Known::Videos => "Videos",
            Known::Profile => "Home folder",
        }
    }

    fn id(self) -> GUID {
        match self {
            Known::Desktop => FOLDERID_Desktop,
            Known::Downloads => FOLDERID_Downloads,
            Known::Documents => FOLDERID_Documents,
            Known::Pictures => FOLDERID_Pictures,
            Known::Music => FOLDERID_Music,
            Known::Videos => FOLDERID_Videos,
            Known::Profile => FOLDERID_Profile,
        }
    }

    /// Where it is on this PC (it may have been moved to another drive).
    pub fn path(self) -> Option<String> {
        let id = self.id();
        let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: `id` outlives the call; on success the shell allocates a
        // null-terminated string we read and then free with CoTaskMemFree.
        unsafe {
            let hr = SHGetKnownFolderPath(&id, 0, std::ptr::null_mut(), &mut p);
            if hr < 0 || p.is_null() {
                if !p.is_null() {
                    CoTaskMemFree(p as *const c_void);
                }
                return None;
            }
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            CoTaskMemFree(p as *const c_void);
            Some(s)
        }
    }
}

fn execute(verb: Option<&str>, path: &str, mask: u32) -> Result<(), String> {
    com_init();
    let file = wide(path);
    let verb_w = verb.map(wide);
    // SAFETY: zeroed is a valid empty SHELLEXECUTEINFOW; the strings it
    // points at live until the call returns.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = mask;
        info.hwnd = owner();
        info.lpVerb = verb_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
        info.lpFile = file.as_ptr();
        info.nShow = 1; // SW_SHOWNORMAL
        if ShellExecuteExW(&mut info) == 0 {
            return Err(format!("{path}: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Open a file with its default app (or a folder in the default handler).
pub fn open(path: &str) -> Result<(), String> {
    execute(None, path, SEE_MASK_NOASYNC)
}

/// Windows' "Open with" chooser.
pub fn open_with(path: &str) -> Result<(), String> {
    execute(Some("openas"), path, SEE_MASK_NOASYNC)
}

/// The shell's properties dialog for a file, folder or drive.
pub fn properties(path: &str) -> Result<(), String> {
    execute(Some("properties"), path, SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC)
}

/// A terminal in `dir`: Windows Terminal when it is there, else PowerShell.
pub fn open_terminal(dir: &str) -> Result<(), String> {
    use std::process::Command;
    if Command::new("wt.exe").args(["-d", dir]).spawn().is_ok() {
        return Ok(());
    }
    Command::new("powershell.exe")
        .current_dir(dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("can't start a terminal: {e}"))
}

/// Dark title bar in the given colours (Windows 11; Windows 10 takes the
/// dark mode and ignores the colours).
pub fn style_title_bar(hwnd: isize, caption: [u8; 3], text: [u8; 3]) {
    let h = hwnd as *mut c_void;
    let rgb = |c: [u8; 3]| c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16;
    let set = |attr: u32, v: u32| {
        // SAFETY: `v` is a 4-byte value the call only reads.
        unsafe {
            DwmSetWindowAttribute(h, attr, &v as *const u32 as *const c_void, 4);
        }
    };
    set(20, 1); // DWMWA_USE_IMMERSIVE_DARK_MODE
    set(35, rgb(caption)); // DWMWA_CAPTION_COLOR
    set(34, rgb(caption)); // DWMWA_BORDER_COLOR
    set(36, rgb(text)); // DWMWA_TEXT_COLOR
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_folders_resolve() {
        com_init();
        let p = Known::Profile.path().expect("profile folder");
        assert!(std::path::Path::new(&p).is_dir(), "{p}");
    }

    #[test]
    fn wide_round_trips() {
        assert_eq!(from_wide(&wide("C:\\ÃœnÃ¯")), "C:\\ÃœnÃ¯");
    }
}
