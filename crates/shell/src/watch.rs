//! Tells the window when something in a folder changes (a file added,
//! removed, renamed or written), so the open folder stays current without
//! re-reading it on a timer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FindCloseChangeNotification, FindFirstChangeNotificationW,
    FindNextChangeNotification,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::wide;

/// Watches one folder until dropped.
pub struct Watch {
    stop: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
}

impl Watch {
    /// Start watching `dir`; `wake` is called (from another thread) after
    /// each change.
    pub fn new(dir: &str, wake: impl Fn() + Send + 'static) -> Option<Watch> {
        let path = wide(dir);
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: a null-terminated path; the handle is closed by the thread.
        let h = unsafe { FindFirstChangeNotificationW(path.as_ptr(), 0, filter) };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return None;
        }
        let h = h as usize;
        let stop = Arc::new(AtomicBool::new(false));
        let changed = Arc::new(AtomicBool::new(false));
        let (s, c) = (stop.clone(), changed.clone());
        let dir = dir.to_string();
        std::thread::spawn(move || {
            let h = h as *mut std::ffi::c_void;
            while !s.load(Ordering::Relaxed) {
                // SAFETY: `h` stays open until this thread closes it below.
                let r = unsafe { WaitForSingleObject(h, 250) };
                if r == WAIT_OBJECT_0 {
                    c.store(true, Ordering::Relaxed);
                    wake();
                    // A deleted folder's handle keeps signalling: report
                    // it once and stop.
                    if !std::path::Path::new(&dir).exists() {
                        break;
                    }
                    // SAFETY: as above.
                    if unsafe { FindNextChangeNotification(h) } == 0 {
                        break;
                    }
                }
            }
            // SAFETY: opened by FindFirstChangeNotificationW, closed once.
            unsafe {
                FindCloseChangeNotification(h);
            }
        });
        Some(Watch { stop, changed })
    }

    /// Has anything changed since the last call?
    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::Relaxed)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_a_new_file() {
        let dir = std::env::temp_dir().join(format!("btu-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let w = Watch::new(&dir.to_string_lossy(), || {}).expect("watch");
        std::fs::write(dir.join("x.txt"), "x").unwrap();
        let t = std::time::Instant::now();
        while !w.take_changed() {
            assert!(t.elapsed().as_secs() < 5, "no change seen");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(w);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
