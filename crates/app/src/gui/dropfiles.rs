//! Drops from Explorer onto an elevated window.
//!
//! Windows blocks OLE drag and drop from a normal program (Explorer) into an
//! elevated one, so winit's drop target never hears of it. The old
//! `WM_DROPFILES` route still works once the window lets those messages
//! through, so an elevated window uses that instead.

use std::ffi::c_void;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryFileW, HDROP, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, MSGFLT_ALLOW, WM_COPYDATA, WM_DROPFILES,
};

/// WM_COPYGLOBALDATA: carries the dropped file list between processes.
const WM_COPYGLOBALDATA: u32 = 0x0049;

static DROPPED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Accept dropped files on `hwnd` through `WM_DROPFILES`.
pub fn accept(hwnd: isize) {
    let h = hwnd as HWND;
    unsafe {
        for m in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
            ChangeWindowMessageFilterEx(h, m, MSGFLT_ALLOW, std::ptr::null_mut());
        }
        SetWindowSubclass(h, Some(proc), 0xB7D, 0);
        DragAcceptFiles(h, 1);
    }
}

/// Paths dropped since the last call.
pub fn take() -> Vec<String> {
    std::mem::take(&mut *DROPPED.lock().unwrap_or_else(|e| e.into_inner()))
}

unsafe extern "system" fn proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg != WM_DROPFILES {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    let drop = wparam as HDROP;
    let mut paths = Vec::new();
    unsafe {
        let n = DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0);
        for i in 0..n {
            let len = DragQueryFileW(drop, i, std::ptr::null_mut(), 0);
            let mut buf = vec![0u16; len as usize + 1];
            let got = DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32);
            if got > 0 {
                paths.push(String::from_utf16_lossy(&buf[..got as usize]));
            }
        }
        DragFinish(drop);
    }
    DROPPED.lock().unwrap_or_else(|e| e.into_inner()).extend(paths);
    // Paint a frame so the drop is seen now.
    unsafe { InvalidateRect(hwnd, std::ptr::null::<c_void>().cast(), 0) };
    0
}
