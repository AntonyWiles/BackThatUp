//! Files on the clipboard in Explorer's format: `CF_HDROP` with the
//! "Preferred DropEffect" that tells a paste whether it was cut or copied.
//! Copy here and paste in Explorer, or the other way round.

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{GlobalFree, POINT};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_HDROP;
use windows_sys::Win32::UI::Shell::{DROPFILES, DragQueryFileW};

use crate::{owner, wide};

const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;
const DROPEFFECT_LINK: u32 = 4;

fn drop_effect_format() -> u32 {
    let name = wide("Preferred DropEffect");
    // SAFETY: a null-terminated name; the format id is the same every call.
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

/// Holds the clipboard open until dropped.
struct Open;

impl Open {
    fn new() -> Result<Open, String> {
        // The clipboard can be briefly held by another program.
        for _ in 0..10 {
            // SAFETY: plain call; paired with CloseClipboard in Drop.
            if unsafe { OpenClipboard(owner()) } != 0 {
                return Ok(Open);
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        Err("the clipboard is in use by another program".into())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: we opened it in `new`.
        unsafe {
            CloseClipboard();
        }
    }
}

/// Copy `bytes` into a new movable global block for the clipboard.
fn global(bytes: &[u8]) -> Result<*mut c_void, String> {
    // SAFETY: we allocate, fill exactly `bytes.len()` bytes and unlock.
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if h.is_null() {
            return Err("out of memory for the clipboard".into());
        }
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            GlobalFree(h);
            return Err("can't lock clipboard memory".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        GlobalUnlock(h);
        Ok(h)
    }
}

/// The bytes of a `CF_HDROP` block for `paths`.
fn hdrop_bytes(paths: &[String]) -> Vec<u8> {
    let header = DROPFILES {
        pFiles: std::mem::size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: 0,
        fWide: 1,
    };
    let mut out = Vec::new();
    // SAFETY: DROPFILES is plain data; we copy its bytes.
    out.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            &header as *const DROPFILES as *const u8,
            std::mem::size_of::<DROPFILES>(),
        )
    });
    for p in paths {
        for c in p.encode_utf16().chain(std::iter::once(0)) {
            out.extend_from_slice(&c.to_le_bytes());
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// Put `paths` on the clipboard, as cut (to be moved) or copied.
pub fn set_files(paths: &[String], cut: bool) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let drop = global(&hdrop_bytes(paths))?;
    let effect = if cut {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY | DROPEFFECT_LINK
    };
    let fx = global(&effect.to_le_bytes())?;
    let _open = Open::new()?;
    // SAFETY: the clipboard is open; once set, it owns the memory blocks.
    unsafe {
        EmptyClipboard();
        if SetClipboardData(CF_HDROP as u32, drop).is_null() {
            GlobalFree(drop);
            GlobalFree(fx);
            return Err(format!("can't set the clipboard: {}", std::io::Error::last_os_error()));
        }
        if SetClipboardData(drop_effect_format(), fx).is_null() {
            GlobalFree(fx);
        }
    }
    Ok(())
}

/// Are there files on the clipboard?
pub fn has_files() -> bool {
    // SAFETY: plain query.
    unsafe { IsClipboardFormatAvailable(CF_HDROP as u32) != 0 }
}

/// Are there files on the clipboard that only exist as contents, with no
/// path: copied out of a remote desktop or Hyper-V session, a zip, a mail.
/// Only Windows' own paste can write these out.
pub fn has_virtual_files() -> bool {
    let name = wide("FileGroupDescriptorW");
    // SAFETY: a null-terminated name, then a plain query.
    unsafe { IsClipboardFormatAvailable(RegisterClipboardFormatW(name.as_ptr())) != 0 }
}

/// Is there anything on the clipboard a paste can turn into files?
pub fn can_paste() -> bool {
    has_files() || has_virtual_files()
}

/// The files on the clipboard, and whether they were cut.
pub fn get_files() -> Option<(Vec<String>, bool)> {
    if !has_files() {
        return None;
    }
    let _open = Open::new().ok()?;
    // SAFETY: the clipboard is open; its handles stay valid until it is
    // closed, and we only read through them.
    unsafe {
        let h = GetClipboardData(CF_HDROP as u32);
        if h.is_null() {
            return None;
        }
        let count = DragQueryFileW(h, u32::MAX, std::ptr::null_mut(), 0);
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(h, i, std::ptr::null_mut(), 0) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(h, i, buf.as_mut_ptr(), buf.len() as u32);
            paths.push(String::from_utf16_lossy(&buf[..len]));
        }
        let mut cut = false;
        let fx = GetClipboardData(drop_effect_format());
        if !fx.is_null() {
            let p = GlobalLock(fx) as *const u32;
            if !p.is_null() {
                cut = std::ptr::read_unaligned(p) & DROPEFFECT_MOVE != 0;
                GlobalUnlock(fx);
            }
        }
        Some((paths, cut))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdrop_layout() {
        let b = hdrop_bytes(&["C:\\a".to_string()]);
        let head = std::mem::size_of::<DROPFILES>();
        assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()) as usize, head);
        // "C:\a" + null, then the list's closing null, as UTF-16.
        assert_eq!(b.len(), head + (4 + 1 + 1) * 2);
    }
}
