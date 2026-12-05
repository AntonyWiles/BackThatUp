//! How much a job backs up: files and bytes under its folders after its
//! exclusions, counted on a background thread and shown while it counts.
//! Changing what is ticked or left out starts the count again.

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btu_core::Ignore;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// The count so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Count {
    pub files: u64,
    pub bytes: u64,
    pub folders: u64,
    /// Files left out by the rules (inside folders that are looked into).
    pub left_files: u64,
    pub left_bytes: u64,
    /// Folders that could not be read.
    pub unreadable: u64,
    pub done: bool,
}

#[derive(Default)]
pub struct Sizer {
    key: Option<u64>,
    count: Arc<Mutex<Count>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Sizer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Sizer {
    /// Count `roots` unless they are what is being (or was) counted
    /// already, as told by `key`. `repaint` is called as the count grows.
    pub fn update(
        &mut self,
        key: u64,
        roots: impl FnOnce() -> Vec<(PathBuf, Ignore)>,
        repaint: impl Fn() + Send + 'static,
    ) {
        if self.key == Some(key) {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.key = Some(key);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.count = Arc::new(Mutex::new(Count::default()));
        let roots = roots();
        let (count, cancel) = (self.count.clone(), self.cancel.clone());
        std::thread::spawn(move || {
            count_into(&roots, &cancel, &count, &repaint);
            if !cancel.load(Ordering::Relaxed) {
                count.lock().expect("size count").done = true;
            }
            repaint();
        });
    }

    pub fn count(&self) -> Count {
        self.count.lock().expect("size count").clone()
    }
}

/// Count files and bytes under each root, leaving out what its rules leave
/// out; folders left out are not looked into and links are not followed.
pub fn count_into(
    roots: &[(PathBuf, Ignore)],
    cancel: &AtomicBool,
    out: &Mutex<Count>,
    repaint: &dyn Fn(),
) {
    let mut c = Count::default();
    let mut shown = Instant::now();
    for (root, ignore) in roots {
        // A ticked file is its own root.
        if let Ok(md) = fs::metadata(btu_shell::disk_path(&root.to_string_lossy()))
            && md.is_file()
        {
            c.files += 1;
            c.bytes += md.len();
            continue;
        }
        // Inside a virtual disk: read through the disk's own file system.
        let rs = root.to_string_lossy().into_owned();
        if btu_jobs::vdisk::is_virtual(&rs) {
            // A ticked file in the disk: found in its folder's listing.
            if let Some((parent, name)) = rs.trim_end_matches('\\').rsplit_once('\\')
                && let Ok(list) = btu_jobs::vdisk::list(parent)
                && let Some(e) = list.iter().find(|e| !e.dir && e.name.eq_ignore_ascii_case(name))
            {
                c.files += 1;
                c.bytes += e.size;
                continue;
            }
            let mut stack = vec![(rs, String::new())];
            while let Some((dir, rel_dir)) = stack.pop() {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(list) = btu_jobs::vdisk::list(&dir) else {
                    c.unreadable += 1;
                    continue;
                };
                c.folders += 1;
                for e in list {
                    let rel = if rel_dir.is_empty() { e.name.clone() } else { format!("{rel_dir}/{}", e.name) };
                    let excluded = ignore.excluded(&rel, e.dir, e.size);
                    if e.dir {
                        if !excluded {
                            stack.push((format!("{}\\{}", dir.trim_end_matches('\\'), e.name), rel));
                        }
                    } else if excluded {
                        c.left_files += 1;
                        c.left_bytes += e.size;
                    } else {
                        c.files += 1;
                        c.bytes += e.size;
                    }
                }
                if shown.elapsed() > Duration::from_millis(150) {
                    *out.lock().expect("size count") = c.clone();
                    repaint();
                    shown = Instant::now();
                }
            }
            continue;
        }
        // From `\\?\`, so folders below whose names end in a space or a
        // dot are read as they are, not trimmed to a name that isn't there.
        let mut stack = vec![(btu_shell::verbatim(&rs), String::new())];
        while let Some((dir, rel_dir)) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                c.unreadable += 1;
                continue;
            };
            c.folders += 1;
            for ent in rd {
                let Ok(ent) = ent else { continue };
                let Ok(md) = ent.metadata() else { continue };
                if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    continue;
                }
                let name = ent.file_name().to_string_lossy().into_owned();
                if rel_dir.is_empty() && btu_jobs::fsutil::RESERVED.iter().any(|r| name.eq_ignore_ascii_case(r)) {
                    continue;
                }
                let rel = if rel_dir.is_empty() {
                    name
                } else {
                    format!("{rel_dir}/{name}")
                };
                let excluded = ignore.excluded(&rel, md.is_dir(), md.len());
                if md.is_dir() {
                    if !excluded {
                        stack.push((ent.path(), rel));
                    }
                } else if excluded {
                    c.left_files += 1;
                    c.left_bytes += md.len();
                } else {
                    c.files += 1;
                    c.bytes += md.len();
                }
            }
            if shown.elapsed() > Duration::from_millis(150) {
                *out.lock().expect("size count") = c.clone();
                repaint();
                shown = Instant::now();
            }
        }
    }
    *out.lock().expect("size count") = c;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("btu-sizer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub/node_modules")).unwrap();
        fs::write(d.join("a.txt"), vec![0u8; 100]).unwrap();
        fs::write(d.join("b.tmp"), vec![0u8; 50]).unwrap();
        fs::write(d.join("sub/c.txt"), vec![0u8; 10]).unwrap();
        fs::write(d.join("sub/node_modules/d.js"), vec![0u8; 1000]).unwrap();
        d
    }

    #[test]
    fn counts_what_the_rules_keep() {
        let d = tmp("rules");
        let mut ig = Ignore::new();
        ig.add("*.tmp").unwrap();
        ig.add("node_modules/").unwrap();
        let out = Mutex::new(Count::default());
        count_into(&[(d.clone(), ig)], &AtomicBool::new(false), &out, &|| {});
        let c = out.into_inner().unwrap();
        assert_eq!((c.files, c.bytes), (2, 110));
        assert_eq!((c.left_files, c.left_bytes), (1, 50));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn everything_without_rules_and_single_files() {
        let d = tmp("all");
        let out = Mutex::new(Count::default());
        count_into(
            &[(d.clone(), Ignore::new()), (d.join("a.txt"), Ignore::new())],
            &AtomicBool::new(false),
            &out,
            &|| {},
        );
        let c = out.into_inner().unwrap();
        assert_eq!((c.files, c.bytes), (5, 1260));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn sizer_restarts_only_when_the_key_changes() {
        let d = tmp("key");
        let mut s = Sizer::default();
        s.update(1, || vec![(d.clone(), Ignore::new())], || {});
        let t = Instant::now();
        while !s.count().done && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(s.count().bytes, 1160);
        // Same key: the finished count stays.
        s.update(1, || panic!("must not recount"), || {});
        assert!(s.count().done);
        let mut ig = Ignore::new();
        ig.add("*.txt").unwrap();
        s.update(2, || vec![(d.clone(), ig)], || {});
        let t = Instant::now();
        while !s.count().done && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(s.count().bytes, 1050);
        let _ = fs::remove_dir_all(d);
    }
}
