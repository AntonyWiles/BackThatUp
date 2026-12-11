//! Folder sizes: walk a folder and total every folder under it, so a tree
//! or list can show how big each folder is.
//!
//! Several threads read folders at once (a drive with a million files takes
//! a minute or two rather than many). Each folder's own files are counted as
//! it is read; the totals are rolled up from the deepest folders afterwards.
//!
//! Like [`crate::tree`], reparse points (junctions, symlinks, mounted
//! volumes) are not followed. Files that live only in the cloud (OneDrive
//! placeholders) count as files but not as bytes: they take no room here.

use std::collections::HashMap;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x40000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

/// The totals for one folder and everything inside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub bytes: u64,
    pub files: u64,
    /// Folders inside it (at any depth), not counting itself.
    pub dirs: u64,
}

/// How far a scan has got; shared with the thread that shows it.
#[derive(Debug, Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub dirs: AtomicU64,
    /// Folders that could not be read (access denied, gone).
    pub errors: AtomicU64,
    /// Set to stop the scan.
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// One folder as read: its own files, and its folders.
struct Read {
    path: PathBuf,
    bytes: u64,
    files: u64,
    subdirs: u64,
}

struct Queue {
    todo: Vec<PathBuf>,
    /// Folders handed out and not yet finished.
    busy: usize,
}

/// Scan `root` with `threads` threads. Returns the totals of `root` and of
/// every folder under it, keyed by full path (`root` joined with the names,
/// as given), or `None` when cancelled.
pub fn scan(root: &Path, threads: usize, p: &Progress) -> Option<HashMap<PathBuf, Totals>> {
    let queue = Mutex::new(Queue {
        todo: vec![root.to_path_buf()],
        busy: 0,
    });
    let wake = Condvar::new();
    let reads: Mutex<Vec<Read>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| {
                let mut mine = Vec::new();
                loop {
                    let dir = {
                        let mut q = queue.lock().expect("size queue");
                        loop {
                            if p.cancelled() {
                                break None;
                            }
                            if let Some(d) = q.todo.pop() {
                                q.busy += 1;
                                break Some(d);
                            }
                            if q.busy == 0 {
                                break None;
                            }
                            q = wake.wait(q).expect("size queue");
                        }
                    };
                    let Some(dir) = dir else {
                        wake.notify_all();
                        break;
                    };
                    let (r, found) = read_one(dir, p);
                    mine.push(r);
                    let mut q = queue.lock().expect("size queue");
                    q.todo.extend(found);
                    q.busy -= 1;
                    drop(q);
                    wake.notify_all();
                }
                reads.lock().expect("size reads").append(&mut mine);
            });
        }
    });
    if p.cancelled() {
        return None;
    }
    Some(roll_up(reads.into_inner().expect("size reads")))
}

/// One folder's own files (bytes and count) and its subfolders, as a scan
/// counts them; `None` if it can't be read.
pub fn own(dir: &Path) -> Option<(u64, u64, Vec<PathBuf>)> {
    let p = Progress::default();
    let (r, found) = read_one(dir.to_path_buf(), &p);
    (p.errors.load(Ordering::Relaxed) == 0).then_some((r.bytes, r.files, found))
}

/// Read one folder: count its files, list its folders.
fn read_one(dir: PathBuf, p: &Progress) -> (Read, Vec<PathBuf>) {
    let mut r = Read {
        path: dir,
        bytes: 0,
        files: 0,
        subdirs: 0,
    };
    let mut found = Vec::new();
    let Ok(rd) = std::fs::read_dir(&r.path) else {
        p.errors.fetch_add(1, Ordering::Relaxed);
        return (r, found);
    };
    for ent in rd {
        let Ok(ent) = ent else { continue };
        // From the listing itself: no extra call per file.
        let Ok(md) = ent.metadata() else { continue };
        let attrs = md.file_attributes();
        if md.is_dir() {
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                r.subdirs += 1;
                found.push(ent.path());
            }
            continue;
        }
        r.files += 1;
        let cloud = attrs & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0;
        if !cloud {
            r.bytes += md.len();
        }
    }
    p.files.fetch_add(r.files, Ordering::Relaxed);
    p.bytes.fetch_add(r.bytes, Ordering::Relaxed);
    p.dirs.fetch_add(1, Ordering::Relaxed);
    (r, found)
}

/// Add each folder's totals into its parent's, deepest first.
fn roll_up(mut reads: Vec<Read>) -> HashMap<PathBuf, Totals> {
    reads.sort_by_key(|r| std::cmp::Reverse(r.path.components().count()));
    let mut out: HashMap<PathBuf, Totals> = HashMap::with_capacity(reads.len());
    for r in &reads {
        let t = out.entry(r.path.clone()).or_default();
        t.bytes += r.bytes;
        t.files += r.files;
        t.dirs += r.subdirs;
    }
    // Deepest first, so a folder's total is complete before it is added
    // to its parent's.
    for r in &reads {
        let Some(parent) = r.path.parent() else { continue };
        let t = out[&r.path];
        if let Some(pt) = out.get_mut(parent) {
            pt.bytes += t.bytes;
            pt.files += t.files;
            pt.dirs += t.dirs;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn totals_every_folder() {
        let base = std::env::temp_dir().join(format!("btu-sizes-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a/deep/er")).unwrap();
        fs::create_dir_all(base.join("b/empty")).unwrap();
        fs::write(base.join("a/deep/er/big.bin"), vec![0u8; 5000]).unwrap();
        fs::write(base.join("a/small.txt"), b"hi").unwrap();
        fs::write(base.join("b/mid.bin"), vec![0u8; 300]).unwrap();
        fs::write(base.join("root.txt"), b"x").unwrap();

        for threads in [1, 4] {
            let p = Progress::default();
            let t = scan(&base, threads, &p).unwrap();
            assert_eq!(t[&base], Totals { bytes: 5303, files: 4, dirs: 5 });
            assert_eq!(t[&base.join("a")], Totals { bytes: 5002, files: 2, dirs: 2 });
            assert_eq!(t[&base.join("a").join("deep")], Totals { bytes: 5000, files: 1, dirs: 1 });
            assert_eq!(t[&base.join("b")], Totals { bytes: 300, files: 1, dirs: 1 });
            assert_eq!(t[&base.join("b").join("empty")], Totals::default());
            assert_eq!(t.len(), 6);
            assert_eq!(p.files.load(Ordering::Relaxed), 4);
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_cancelled_scan_gives_nothing() {
        let p = Progress::default();
        p.cancel.store(true, Ordering::Relaxed);
        assert!(scan(&std::env::temp_dir(), 2, &p).is_none());
    }
}
