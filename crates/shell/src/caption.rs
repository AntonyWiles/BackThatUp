//! The tab strip as the window's title bar, as Explorer and the Files app
//! have it. The window keeps its normal frame (so it still snaps, resizes,
//! shows its shadow and system menu), but the caption is turned into client
//! area and drawn by the app. Hit tests on the strip then decide what is
//! title bar (drag, double-click, right-click menu) and what is the app's.
//!
//! The maximize button answers as one (`HTMAXBUTTON`), so Windows 11 shows
//! its snap layouts over it; its hover and click are handled here.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{InvalidateRect, ScreenToClient};
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTMAXBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, GetClientRect, IsZoomed, NCCALCSIZE_PARAMS,
    SM_CXPADDEDBORDER, SM_CYSIZEFRAME, SW_MAXIMIZE, SW_RESTORE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, WM_NCCALCSIZE, WM_NCHITTEST,
    WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
};

/// The strip's layout in client pixels, from the last frame drawn.
struct Layout {
    /// Height of the strip; below it everything is the app's.
    height: i32,
    /// The maximize button.
    max: [i32; 4],
    /// Tabs and buttons on the strip: the app's, not title bar.
    hot: Vec<[i32; 4]>,
}

static LAYOUT: Mutex<Layout> = Mutex::new(Layout { height: 0, max: [0; 4], hot: Vec::new() });
static MAX_HOVER: AtomicBool = AtomicBool::new(false);
static MAX_DOWN: AtomicBool = AtomicBool::new(false);
/// Top edge, in client pixels at 96 dpi, that resizes the window.
const TOP_EDGE: i32 = 5;
static DPI: AtomicI32 = AtomicI32::new(96);

/// Turn `hwnd`'s caption into client area. Call once, right after the
/// window is made.
pub fn install(hwnd: isize) {
    let h = hwnd as HWND;
    // SAFETY: `h` is a live window of this thread; the subclass procedure
    // only forwards or answers its messages.
    unsafe {
        SetWindowSubclass(h, Some(proc_), 0xB7C0, 0);
        DPI.store(GetDpiForWindow(h) as i32, Ordering::Relaxed);
        SetWindowPos(h, std::ptr::null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Where the strip and its parts are, in client pixels (`[left, top,
/// right, bottom]`). Called every frame the strip is drawn.
pub fn set_layout(height: i32, max: [i32; 4], hot: Vec<[i32; 4]>) {
    let mut l = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
    l.height = height;
    l.max = max;
    l.hot = hot;
}

/// The pointer is over the maximize button.
pub fn max_hovered() -> bool {
    MAX_HOVER.load(Ordering::Relaxed)
}

/// The maximize button is held down.
pub fn max_pressed() -> bool {
    MAX_DOWN.load(Ordering::Relaxed) && max_hovered()
}

fn inside(r: &[i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
}

fn set_hover(h: HWND, on: bool) {
    if MAX_HOVER.swap(on, Ordering::Relaxed) != on {
        if !on {
            MAX_DOWN.store(false, Ordering::Relaxed);
        }
        // SAFETY: repaint request for our own window.
        unsafe {
            InvalidateRect(h, std::ptr::null(), 0);
        }
    }
}

/// What part of the window client point (`x`, `y`) is.
fn hit(h: HWND, x: i32, y: i32, width: i32) -> u32 {
    let dpi = DPI.load(Ordering::Relaxed);
    // SAFETY: plain query of our own window.
    let zoomed = unsafe { IsZoomed(h) } != 0;
    if !zoomed && y >= 0 && y < TOP_EDGE * dpi / 96 {
        let corner = 16 * dpi / 96;
        return if x < corner {
            HTTOPLEFT
        } else if x >= width - corner {
            HTTOPRIGHT
        } else {
            HTTOP
        };
    }
    let l = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
    if y >= l.height {
        HTCLIENT
    } else if inside(&l.max, x, y) {
        HTMAXBUTTON
    } else if l.hot.iter().any(|r| inside(r, x, y)) {
        HTCLIENT
    } else {
        HTCAPTION
    }
}

fn lo(l: LPARAM) -> i32 {
    (l & 0xFFFF) as i16 as i32
}

fn hi(l: LPARAM) -> i32 {
    ((l >> 16) & 0xFFFF) as i16 as i32
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    // SAFETY: called by Windows with a valid window and message parameters.
    unsafe {
        match msg {
            WM_NCCALCSIZE if wp != 0 => {
                let p = lp as *mut NCCALCSIZE_PARAMS;
                let top = (*p).rgrc[0].top;
                let r = DefSubclassProc(h, msg, wp, lp);
                if r != 0 {
                    return r;
                }
                // Keep the side and bottom frame, drop the caption.
                (*p).rgrc[0].top = top;
                if IsZoomed(h) != 0 {
                    // Maximized windows hang over the screen's edge by their frame.
                    let dpi = GetDpiForWindow(h);
                    (*p).rgrc[0].top += GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                }
                0
            }
            WM_NCHITTEST => {
                let r = DefSubclassProc(h, msg, wp, lp);
                if matches!(r as u32, HTLEFT | HTRIGHT | HTBOTTOM | HTBOTTOMLEFT | HTBOTTOMRIGHT) {
                    set_hover(h, false);
                    return r;
                }
                DPI.store(GetDpiForWindow(h) as i32, Ordering::Relaxed);
                let mut pt = POINT { x: lo(lp), y: hi(lp) };
                ScreenToClient(h, &mut pt);
                let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                GetClientRect(h, &mut wr);
                let ht = hit(h, pt.x, pt.y, wr.right);
                set_hover(h, ht == HTMAXBUTTON);
                ht as LRESULT
            }
            WM_NCMOUSEMOVE if wp == HTMAXBUTTON as usize => {
                let mut t = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: h,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut t);
                set_hover(h, true);
                0
            }
            WM_NCMOUSELEAVE => {
                set_hover(h, false);
                DefSubclassProc(h, msg, wp, lp)
            }
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wp == HTMAXBUTTON as usize => {
                MAX_DOWN.store(true, Ordering::Relaxed);
                InvalidateRect(h, std::ptr::null(), 0);
                0
            }
            WM_NCLBUTTONUP if wp == HTMAXBUTTON as usize => {
                if MAX_DOWN.swap(false, Ordering::Relaxed) {
                    ShowWindow(h, if IsZoomed(h) != 0 { SW_RESTORE } else { SW_MAXIMIZE });
                }
                0
            }
            WM_NCLBUTTONUP => {
                MAX_DOWN.store(false, Ordering::Relaxed);
                DefSubclassProc(h, msg, wp, lp)
            }
            _ => DefSubclassProc(h, msg, wp, lp),
        }
    }
}

/// Move and size the whole window (frame included).
pub fn place(hwnd: isize, x: i32, y: i32, w: i32, h: i32) {
    // SAFETY: plain positioning of our own window.
    unsafe {
        SetWindowPos(hwnd as HWND, std::ptr::null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}
