//! Walk a folder tree: total size, size per top-level entry, largest files.
//!
//! Reparse points (junctions, symlinks, OneDrive placeholders) are not
//! followed. That avoids loops like `C:\Users\x\AppData\Local\Application Data`
//! pointing back at itself, and avoids counting the same data twice.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Debug, Default)]
pub struct Report {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// Entries that could not be read (access denied, vanished mid-scan...).
    pub errors: u64,
    /// Reparse points that were skipped rather than followed.
    pub skipped_links: u64,
    /// Immediate children of the root, largest first. Files at the root are
    /// each their own entry.
    pub children: Vec<Entry>,
    /// Largest individual files, largest first.
    pub largest: Vec<(u64, PathBuf)>,
}

/// Scan `root`, keeping the `top` largest files.
pub fn scan(root: &Path, top: usize) -> Report {
    let mut report = Report::default();
    let mut heap: BinaryHeap<Reverse<(u64, PathBuf)>> = BinaryHeap::with_capacity(top + 1);

    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(_) => {
            report.errors += 1;
            return report;
        }
    };

    for ent in rd {
        let Ok(ent) = ent else {
            report.errors += 1;
            continue;
        };
        // DirEntry::metadata on Windows comes from the directory listing
        // itself and does not traverse links: no extra syscall per file.
        let Ok(md) = ent.metadata() else {
            report.errors += 1;
            continue;
        };
        let path = ent.path();
        let mut child = Entry {
            path: path.clone(),
            bytes: 0,
            files: 0,
        };

        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            report.skipped_links += 1;
        } else if md.is_dir() {
            report.dirs += 1;
            walk(&path, &mut child, &mut report, &mut heap, top);
        } else {
            child.bytes = md.len();
            child.files = 1;
            push_top(&mut heap, top, md.len(), path);
        }

        report.bytes += child.bytes;
        report.files += child.files;
        report.children.push(child);
    }

    report.children.sort_by_key(|c| Reverse(c.bytes));
    report.largest = heap
        .into_sorted_vec()
        .into_iter()
        .map(|Reverse(x)| x)
        .collect();
    report
}

fn walk(
    dir: &Path,
    acc: &mut Entry,
    report: &mut Report,
    heap: &mut BinaryHeap<Reverse<(u64, PathBuf)>>,
    top: usize,
) {
    // Explicit stack: deep trees (node_modules...) must not overflow ours.
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            report.errors += 1;
            continue;
        };
        for ent in rd {
            let Ok(ent) = ent else {
                report.errors += 1;
                continue;
            };
            let Ok(md) = ent.metadata() else {
                report.errors += 1;
                continue;
            };
            if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                report.skipped_links += 1;
            } else if md.is_dir() {
                report.dirs += 1;
                stack.push(ent.path());
            } else {
                acc.bytes += md.len();
                acc.files += 1;
                push_top(heap, top, md.len(), ent.path());
            }
        }
    }
}

fn push_top(heap: &mut BinaryHeap<Reverse<(u64, PathBuf)>>, top: usize, bytes: u64, path: PathBuf) {
    if top == 0 {
        return;
    }
    if heap.len() < top {
        heap.push(Reverse((bytes, path)));
    } else if heap.peek().is_some_and(|Reverse((min, _))| bytes > *min) {
        heap.pop();
        heap.push(Reverse((bytes, path)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sums_sizes_and_finds_largest() {
        let base = std::env::temp_dir().join(format!("btu-scan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a/deep/er")).unwrap();
        fs::create_dir_all(base.join("b")).unwrap();
        fs::write(base.join("a/deep/er/big.bin"), vec![0u8; 5000]).unwrap();
        fs::write(base.join("a/small.txt"), b"hi").unwrap();
        fs::write(base.join("b/mid.bin"), vec![0u8; 300]).unwrap();
        fs::write(base.join("root.txt"), b"x").unwrap();

        let r = scan(&base, 2);
        fs::remove_dir_all(&base).unwrap();

        assert_eq!(r.bytes, 5000 + 2 + 300 + 1);
        assert_eq!(r.files, 4);
        assert_eq!(r.errors, 0);
        assert_eq!(r.children[0].path.file_name().unwrap(), "a");
        assert_eq!(r.children[0].bytes, 5002);
        assert_eq!(r.largest.len(), 2);
        assert_eq!(r.largest[0].0, 5000);
        assert_eq!(r.largest[1].0, 300);
    }
}
