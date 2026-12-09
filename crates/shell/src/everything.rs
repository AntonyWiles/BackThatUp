//! Searching with Everything (voidtools), when it is running.
//!
//! Everything 1.4 answers queries sent to its window with `WM_COPYDATA`
//! (`EVERYTHING_IPC_COPYDATA_QUERY2W` in its SDK's `everything_ipc.h`), and
//! sends the results back the same way to a window we name. That window is
//! a message-only one made on the calling thread for each query, so
//! `query` blocks: call it from a worker thread.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Once;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    FindWindowW, HWND_MESSAGE, MSG, MSGFLT_ALLOW, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
    QS_ALLINPUT, RegisterClassW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, TranslateMessage,
    WM_COPYDATA, WM_USER, WNDCLASSW,
};

use crate::wide;

const EVERYTHING_CLASS: &str = "EVERYTHING_TASKBAR_NOTIFICATION";
const QUERY2W: usize = 18;
const IS_DB_LOADED: usize = 401;
const REQUEST_FULL_PATH_AND_NAME: u32 = 0x4;
const SORT_NAME_ASCENDING: u32 = 1;
const ITEM_FOLDER: u32 = 0x1;
/// Our tag on the reply, so a stray `WM_COPYDATA` isn't taken for it.
const REPLY_TAG: u32 = 0x4254_5531;
const OUR_CLASS: &str = "BTU_EVERYTHING_REPLY";

/// One result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub folder: bool,
}

/// What a query found: the first `max` hits, and how many there are in all.
#[derive(Clone, Debug, Default)]
pub struct Found {
    pub hits: Vec<Hit>,
    pub total: u32,
}

fn everything_window() -> HWND {
    let class = wide(EVERYTHING_CLASS);
    // SAFETY: a null-terminated class name and no window title.
    unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) }
}

/// Everything is running and has its index loaded.
pub fn available() -> bool {
    let w = everything_window();
    if w.is_null() {
        return false;
    }
    let mut r = 0usize;
    // SAFETY: a plain message to a window that may go away; the timeout
    // keeps a hung Everything from hanging us.
    let ok = unsafe { SendMessageTimeoutW(w, WM_USER, IS_DB_LOADED, 0, SMTO_ABORTIFHUNG | SMTO_BLOCK, 500, &mut r) };
    ok != 0 && r != 0
}

/// The search for everything under `dir` matching `text` (Everything's own
/// syntax, so `*.jpg`, `ext:`, `size:` and `|` all work).
pub fn under(dir: &str, text: &str) -> String {
    let mut d = dir.trim_end_matches('\\').to_string();
    d.push('\\');
    format!("\"{d}\" <{text}>")
}

thread_local! {
    static REPLY: RefCell<Option<Found>> = const { RefCell::new(None) };
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if m == WM_COPYDATA && lp != 0 {
        // SAFETY: WM_COPYDATA's lParam is a COPYDATASTRUCT that lives for the
        // length of this call.
        let cds = unsafe { &*(lp as *const COPYDATASTRUCT) };
        if cds.dwData == REPLY_TAG as usize && !cds.lpData.is_null() {
            // SAFETY: Everything sent `cbData` bytes at `lpData`.
            let data = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
            let found = parse(data);
            REPLY.with(|r| *r.borrow_mut() = Some(found.unwrap_or_default()));
            return 1;
        }
    }
    // SAFETY: everything else goes to the default handler.
    unsafe { DefWindowProcW(h, m, wp, lp) }
}

fn dword(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Read an `EVERYTHING_IPC_LIST2` holding full paths.
fn parse(d: &[u8]) -> Option<Found> {
    let total = dword(d, 0)?;
    let n = dword(d, 4)? as usize;
    let mut hits = Vec::with_capacity(n);
    for i in 0..n {
        let item = 20 + i * 8;
        let flags = dword(d, item)?;
        let at = dword(d, item + 4)? as usize;
        let len = dword(d, at)? as usize;
        let chars = d.get(at + 4..at + 4 + len * 2)?;
        let w: Vec<u16> = chars.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        hits.push(Hit {
            path: String::from_utf16_lossy(&w),
            folder: flags & ITEM_FOLDER != 0,
        });
    }
    Some(Found { hits, total })
}

fn reply_class() -> Vec<u16> {
    static REG: Once = Once::new();
    let name = wide(OUR_CLASS);
    REG.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            lpszClassName: name.as_ptr(),
            // SAFETY: an all-zero WNDCLASSW is valid apart from the fields set.
            ..unsafe { std::mem::zeroed() }
        };
        // SAFETY: the class name outlives the call (Windows copies it).
        unsafe { RegisterClassW(&wc) };
    });
    name
}

/// Search with Everything, sorted by name, the first `max` results.
/// `None` if Everything isn't running or didn't answer within `timeout`.
pub fn query(search: &str, max: u32, timeout: Duration) -> Option<Found> {
    let target = everything_window();
    if target.is_null() {
        return None;
    }
    let class = reply_class();
    // SAFETY: a message-only window of our registered class, no title.
    let me = unsafe {
        CreateWindowExW(0, class.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null())
    };
    if me.is_null() {
        return None;
    }
    // When BTU runs elevated and Everything doesn't, Windows drops its
    // reply unless we let WM_COPYDATA in.
    // SAFETY: our own window.
    unsafe { ChangeWindowMessageFilterEx(me, WM_COPYDATA, MSGFLT_ALLOW, std::ptr::null_mut()) };
    REPLY.with(|r| *r.borrow_mut() = None);

    // EVERYTHING_IPC_QUERY2: seven DWORDs, then the search, null-terminated.
    let mut req: Vec<u8> = Vec::new();
    for v in [me as usize as u32, REPLY_TAG, 0, 0, max, REQUEST_FULL_PATH_AND_NAME, SORT_NAME_ASCENDING] {
        req.extend_from_slice(&v.to_le_bytes());
    }
    for c in wide(search) {
        req.extend_from_slice(&c.to_le_bytes());
    }
    let cds = COPYDATASTRUCT {
        dwData: QUERY2W,
        cbData: req.len() as u32,
        lpData: req.as_mut_ptr() as *mut c_void,
    };
    let mut sent = 0usize;
    // SAFETY: `cds` and `req` live across the call; Everything copies them.
    let ok = unsafe {
        SendMessageTimeoutW(target, WM_COPYDATA, me as usize, &cds as *const _ as isize, SMTO_ABORTIFHUNG | SMTO_BLOCK, 2000, &mut sent)
    };
    let mut out = None;
    if ok != 0 && sent != 0 {
        let end = Instant::now() + timeout;
        loop {
            if let Some(f) = REPLY.with(|r| r.borrow_mut().take()) {
                out = Some(f);
                break;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            // SAFETY: wait for any message to this thread, then pump them.
            unsafe {
                MsgWaitForMultipleObjects(0, std::ptr::null(), 0, left.as_millis().min(u32::MAX as u128) as u32, QS_ALLINPUT);
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
    // SAFETY: the window made above, on this thread.
    unsafe { DestroyWindow(me) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[(&str, u32)], total: u32) -> Vec<u8> {
        let mut head = Vec::new();
        let mut data = Vec::new();
        let base = 20 + items.len() * 8;
        for (p, flags) in items {
            head.extend_from_slice(&flags.to_le_bytes());
            head.extend_from_slice(&((base + data.len()) as u32).to_le_bytes());
            let w: Vec<u16> = p.encode_utf16().collect();
            data.extend_from_slice(&(w.len() as u32).to_le_bytes());
            for c in w.iter().chain(std::iter::once(&0)) {
                data.extend_from_slice(&c.to_le_bytes());
            }
        }
        let mut d = Vec::new();
        for v in [total, items.len() as u32, 0, REQUEST_FULL_PATH_AND_NAME, SORT_NAME_ASCENDING] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend(head);
        d.extend(data);
        d
    }

    #[test]
    fn parses_a_reply() {
        let d = list(&[("C:\\a\\b.txt", 0), ("C:\\a\\Ünï", ITEM_FOLDER)], 7);
        let f = parse(&d).unwrap();
        assert_eq!(f.total, 7);
        assert_eq!(
            f.hits,
            vec![Hit { path: "C:\\a\\b.txt".into(), folder: false }, Hit { path: "C:\\a\\Ünï".into(), folder: true }]
        );
    }

    #[test]
    fn short_reply_is_rejected() {
        let mut d = list(&[("C:\\x", 0)], 1);
        d.truncate(d.len() - 6);
        assert!(parse(&d).is_none());
    }

    /// Needs Everything running: `cargo test -p btu-shell -- --ignored live`.
    #[test]
    #[ignore]
    fn live_query() {
        assert!(available());
        let f = query(&under("C:\\Windows\\System32", "notepad.exe"), 50, Duration::from_secs(5)).unwrap();
        assert!(f.hits.iter().any(|h| h.path.eq_ignore_ascii_case("C:\\Windows\\System32\\notepad.exe") && !h.folder));
        assert!(f.hits.iter().all(|h| h.path.to_lowercase().starts_with("c:\\windows\\system32\\")));
    }

    #[test]
    fn under_a_folder() {
        assert_eq!(under("C:\\Users\\me\\", "*.jpg"), "\"C:\\Users\\me\\\" <*.jpg>");
        assert_eq!(under("D:\\", "a | b"), "\"D:\\\" <a | b>");
    }
}
