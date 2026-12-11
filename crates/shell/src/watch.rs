//! Tells the window what changes in a folder (a file added, removed,
//! renamed or written), so what is shown stays current without reading it
//! again on a timer.
//!
//! Each watch is one thread waiting in `ReadDirectoryChangesW`: it costs
//! nothing while nothing changes, and it says which items changed, so a
//! file being written can have just its size looked up again.

use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NOTIFY_ENUM_DIR, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME,
    FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects};

use crate::wide;

/// Items added, removed or renamed (files and folders).
pub const NAMES: u32 = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
/// Folders added, removed or renamed (not files).
pub const DIRS: u32 = FILE_NOTIFY_CHANGE_DIR_NAME;
/// Files written to (their size or time changed).
pub const WRITES: u32 = FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;

/// One change, with full paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Added(String),
    Removed(String),
    /// Written to: its size or time changed.
    Modified(String),
    /// Renamed or moved, from and to (both inside the folder watched).
    Renamed(String, String),
}

/// What has changed since it was last asked.
#[derive(Default, Debug)]
pub struct Batch {
    pub changes: Vec<Change>,
    /// More changed than could be told one by one: read it all again.
    pub overflow: bool,
    /// The folder can't be watched any more (deleted, or its drive gone).
    pub gone: bool,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && !self.overflow && !self.gone
    }
}

/// More changes than this waiting count as an overflow.
const MAX_WAITING: usize = 20_000;

/// An event handle, closed when the last holder lets go.
struct Event(usize);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: made by CreateEventW, closed once, here.
        unsafe {
            CloseHandle(self.0 as HANDLE);
        }
    }
}

/// Watches one folder until dropped.
pub struct Watch {
    stop: Arc<Event>,
    found: Arc<Mutex<Batch>>,
}

impl Watch {
    /// Watch `dir` (and every folder under it if `subtree`) for the changes
    /// in `filter` ([`NAMES`], [`DIRS`], [`WRITES`], or'd together).
    /// `wake` is called, from another thread, after each batch of changes.
    pub fn new(dir: &str, subtree: bool, filter: u32, wake: impl Fn() + Send + 'static) -> Option<Watch> {
        let path = wide(&crate::fileop::verbatim(dir).to_string_lossy());
        // SAFETY: a null-terminated path; the other arguments are constants.
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return None;
        }
        // SAFETY: plain manual-reset events, unnamed.
        let (io, stop) = unsafe { (CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()), CreateEventW(std::ptr::null(), 1, 0, std::ptr::null())) };
        if io.is_null() || stop.is_null() {
            // SAFETY: each closed once, only if it was made.
            unsafe {
                CloseHandle(h);
                if !io.is_null() {
                    CloseHandle(io);
                }
                if !stop.is_null() {
                    CloseHandle(stop);
                }
            }
            return None;
        }
        let (io, stop) = (Event(io as usize), Arc::new(Event(stop as usize)));
        let found = Arc::new(Mutex::new(Batch::default()));
        let (f, s, root, h) = (found.clone(), stop.clone(), dir.trim_end_matches('\\').to_string(), h as usize);
        // Changes count from the first read: wait until it is asked, so
        // nothing made just after this returns is missed.
        let (armed, is_armed) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("watch".into()).spawn(move || {
            run(h as HANDLE, &io, &s, subtree, filter, &root, &f, &wake, armed);
            // SAFETY: opened above; nothing else uses it once `run` is done.
            unsafe {
                CloseHandle(h as HANDLE);
            }
        });
        if spawned.is_err() {
            // SAFETY: the thread never started, so the handle is ours.
            unsafe {
                CloseHandle(h as HANDLE);
            }
            return None;
        }
        let _ = is_armed.recv_timeout(std::time::Duration::from_secs(2));
        Some(Watch { stop, found })
    }

    /// Everything seen since the last call.
    pub fn take(&self) -> Batch {
        std::mem::take(&mut *self.found.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Whether anything is waiting to be taken.
    pub fn waiting(&self) -> bool {
        !self.found.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // The thread cancels its read, closes the folder and ends.
        // SAFETY: the event stays open while `self.stop` holds it.
        unsafe {
            SetEvent(self.stop.0 as HANDLE);
        }
    }
}

/// The watch thread: read changes until told to stop or the folder goes.
#[allow(clippy::too_many_arguments)]
fn run(h: HANDLE, io: &Event, stop: &Event, subtree: bool, filter: u32, root: &str, found: &Mutex<Batch>, wake: &dyn Fn(), armed: std::sync::mpsc::Sender<()>) {
    // DWORD-aligned, and no more than 64 KB (the most a network share takes).
    let mut buf = vec![0u32; 16 * 1024];
    let note = |f: &dyn Fn(&mut Batch)| {
        f(&mut found.lock().unwrap_or_else(|e| e.into_inner()));
        wake();
    };
    loop {
        // SAFETY: an all-zero OVERLAPPED is valid; the event is ours.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = io.0 as HANDLE;
        unsafe {
            ResetEvent(io.0 as HANDLE);
        }
        // SAFETY: `h` is an open folder handle made for overlapped reads;
        // `buf` and `ov` outlive the read (it is finished or cancelled and
        // waited for before either goes).
        let ok = unsafe { ReadDirectoryChangesW(h, buf.as_mut_ptr().cast(), (buf.len() * 4) as u32, subtree as i32, filter, std::ptr::null_mut(), &mut ov, None) };
        let _ = armed.send(());
        if ok == 0 {
            note(&|b| b.gone = true);
            return;
        }
        let waits = [io.0 as HANDLE, stop.0 as HANDLE];
        // SAFETY: two open events.
        let r = unsafe { WaitForMultipleObjects(2, waits.as_ptr(), 0, INFINITE) };
        let mut n = 0u32;
        if r != WAIT_OBJECT_0 {
            // Told to stop (or the wait failed): cancel the read and wait
            // for it to end before `buf` and `ov` go.
            // SAFETY: as above.
            unsafe {
                CancelIoEx(h, &ov);
                GetOverlappedResult(h, &ov, &mut n, 1);
            }
            return;
        }
        // SAFETY: the read has finished (its event is set).
        if unsafe { GetOverlappedResult(h, &ov, &mut n, 0) } == 0 {
            // SAFETY: no arguments.
            if unsafe { GetLastError() } == ERROR_NOTIFY_ENUM_DIR {
                note(&|b| b.overflow = true);
                continue;
            }
            note(&|b| b.gone = true);
            return;
        }
        if n == 0 {
            // Too much at once for the buffer.
            note(&|b| b.overflow = true);
            continue;
        }
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), (n as usize).min(buf.len() * 4)) };
        let changes = parse(bytes, root);
        // A folder deleted while watched reports its own removal (or
        // nothing) and then stops: say so rather than wait on it.
        let gone = !root.starts_with(r"\\") && !crate::fileop::disk_path(&format!("{root}\\")).exists();
        note(&|b| {
            if b.changes.len() + changes.len() > MAX_WAITING {
                b.changes.clear();
                b.overflow = true;
            } else if !b.overflow {
                b.changes.extend(changes.iter().cloned());
            }
            b.gone |= gone;
        });
        if gone {
            return;
        }
    }
}

/// FILE_NOTIFY_INFORMATION records to changes, under `root`.
fn parse(bytes: &[u8], root: &str) -> Vec<Change> {
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut old: Option<String> = None;
    let u32_at = |i: usize| bytes.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    while let (Some(next), Some(action), Some(len)) = (u32_at(at), u32_at(at + 4), u32_at(at + 8)) {
        let start = at + 12;
        let Some(name) = bytes.get(start..start + len as usize) else { break };
        let units: Vec<u16> = name.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let path = format!("{root}\\{}", String::from_utf16_lossy(&units));
        match action {
            FILE_ACTION_ADDED => out.push(Change::Added(path)),
            FILE_ACTION_REMOVED => out.push(Change::Removed(path)),
            FILE_ACTION_MODIFIED => out.push(Change::Modified(path)),
            FILE_ACTION_RENAMED_OLD_NAME => old = Some(path),
            FILE_ACTION_RENAMED_NEW_NAME => match old.take() {
                Some(o) => out.push(Change::Renamed(o, path)),
                None => out.push(Change::Added(path)),
            },
            _ => {}
        }
        if next == 0 {
            break;
        }
        at += next as usize;
    }
    // Moved out of the folder watched: gone from it.
    if let Some(o) = old {
        out.push(Change::Removed(o));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_for(w: &Watch, want: impl Fn(&[Change]) -> bool) -> Vec<Change> {
        let t = Instant::now();
        let mut all = Vec::new();
        loop {
            all.extend(w.take().changes);
            if want(&all) {
                return all;
            }
            assert!(t.elapsed().as_secs() < 5, "not seen: {all:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn sees_adds_writes_renames_and_removals() {
        let dir = std::env::temp_dir().join(format!("btu-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = dir.to_string_lossy().into_owned();
        let w = Watch::new(&root, true, NAMES | WRITES, || {}).expect("watch");
        let x = format!("{root}\\sub\\x.txt");
        std::fs::write(&x, "x").unwrap();
        wait_for(&w, |c| c.contains(&Change::Added(x.clone())));
        std::fs::write(&x, "longer").unwrap();
        wait_for(&w, |c| c.contains(&Change::Modified(x.clone())));
        let y = format!("{root}\\sub\\y.txt");
        std::fs::rename(&x, &y).unwrap();
        wait_for(&w, |c| c.contains(&Change::Renamed(x.clone(), y.clone())));
        std::fs::remove_file(&y).unwrap();
        wait_for(&w, |c| c.contains(&Change::Removed(y.clone())));
        drop(w); // must not hang
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stops_when_dropped_and_lets_the_folder_go() {
        let dir = std::env::temp_dir().join(format!("btu-watch-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let w = Watch::new(&dir.to_string_lossy(), false, NAMES, || {}).expect("watch");
        drop(w);
        // The handle is closed by the thread soon after.
        let t = Instant::now();
        while std::fs::remove_dir(&dir).is_err() {
            assert!(t.elapsed().as_secs() < 5, "folder still held");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
