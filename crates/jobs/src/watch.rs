//! File watcher: notices changes under a folder (ReadDirectoryChangesW) so a
//! job can run soon after files change instead of waiting for its schedule.
//!
//! Each watched folder gets a thread that blocks in ReadDirectoryChangesW and
//! sends the folder's index down a channel whenever something changes. The
//! caller debounces: it waits for things to go quiet before running a job.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::CancelIoEx;

/// A running watch on one folder. Dropping it stops the thread.
pub struct Watch {
    pub path: PathBuf,
    handle: Arc<Mutex<Option<usize>>>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    /// Watch `path` and everything under it. Sends `tag` on `tx` for every
    /// batch of changes.
    pub fn start<T: Clone + Send + 'static>(
        path: &Path,
        tag: T,
        tx: Sender<T>,
    ) -> Result<Watch, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: valid NUL-terminated path; other arguments are constants.
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(format!(
                "can't watch {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let handle = Arc::new(Mutex::new(Some(h as usize)));
        let shared = handle.clone();
        let thread = std::thread::spawn(move || {
            // DWORD-aligned buffer, as the API requires.
            let mut buf = vec![0u32; 16 * 1024];
            loop {
                let Some(h) = *shared.lock().expect("watch lock") else {
                    break;
                };
                let mut returned = 0u32;
                // SAFETY: `h` is an open directory handle (closed only after
                // this loop ends); `buf` outlives the synchronous call.
                let ok = unsafe {
                    ReadDirectoryChangesW(
                        h as HANDLE,
                        buf.as_mut_ptr().cast(),
                        (buf.len() * 4) as u32,
                        1,
                        FILE_NOTIFY_CHANGE_FILE_NAME
                            | FILE_NOTIFY_CHANGE_DIR_NAME
                            | FILE_NOTIFY_CHANGE_SIZE
                            | FILE_NOTIFY_CHANGE_LAST_WRITE,
                        &mut returned,
                        std::ptr::null_mut(),
                        None,
                    )
                };
                if ok == 0 {
                    break; // cancelled, or the folder went away
                }
                // returned == 0 means the buffer overflowed: still a change.
                if tx.send(tag.clone()).is_err() {
                    break;
                }
            }
        });
        Ok(Watch {
            path: path.to_path_buf(),
            handle,
            thread: Some(thread),
        })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let h = self.handle.lock().expect("watch lock").take();
        if let Some(h) = h {
            // SAFETY: `h` is the handle opened in `start`; cancelling wakes
            // the thread's blocking call, then it is closed exactly once.
            // Cancel repeatedly: the thread may be just about to start a new
            // call when the first cancel lands.
            let Some(t) = self.thread.take() else { return };
            for _ in 0..300 {
                unsafe {
                    CancelIoEx(h as HANDLE, std::ptr::null());
                }
                if t.is_finished() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if t.is_finished() {
                let _ = t.join();
                unsafe {
                    CloseHandle(h as HANDLE);
                }
            }
            // Otherwise leak the handle rather than close it under a
            // thread that might still use it.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn sees_a_new_file() {
        let dir = std::env::temp_dir().join(format!("btu-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let (tx, rx) = channel();
        let w = Watch::start(&dir, 7u8, tx).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(dir.join("sub/new.txt"), b"x").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(7));
        drop(w); // must not hang
        let _ = std::fs::remove_dir_all(&dir);
    }
}
