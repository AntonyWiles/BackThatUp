//! How many files and bytes of each file type some folders hold, so the job
//! editor can offer the big types to leave out.

use std::collections::HashMap;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use btu_core::Ignore;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// Report progress after about this many files.
const PROGRESS_EVERY: u64 = 2000;

/// Files of one type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeStat {
    /// Extension, lowercase, without the dot; "" for files without one.
    pub ext: String,
    pub files: u64,
    pub bytes: u64,
}

/// The extension of a file name the way file-type skips see it: after the
/// last dot, if that dot isn't the first character (`.gitignore` has none).
fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

/// Tally the files under each root by type, leaving out what the root's
/// rules leave out (folders that are left out are not looked into), and
/// not following junctions or links. Unreadable folders are skipped.
/// Sorted by bytes, largest first. Stops early, with what it has so far,
/// once `cancel` is set. `progress` gets the number of files seen so far,
/// every couple of thousand files.
pub fn scan_types(
    roots: &[(PathBuf, Ignore)],
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Vec<TypeStat> {
    let mut tally: HashMap<String, (u64, u64)> = HashMap::new();
    let mut seen = 0u64;
    'roots: for (root, ignore) in roots {
        let mut stack = vec![(root.clone(), String::new())];
        while let Some((dir, rel_dir)) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                break 'roots;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for ent in rd {
                let Ok(ent) = ent else { continue };
                let Ok(md) = ent.metadata() else { continue };
                if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    continue;
                }
                let name = ent.file_name();
                let name = name.to_string_lossy();
                let rel = if rel_dir.is_empty() {
                    name.to_string()
                } else {
                    format!("{rel_dir}/{name}")
                };
                if ignore.excluded(&rel, md.is_dir(), md.len()) {
                    continue;
                }
                if md.is_dir() {
                    stack.push((ent.path(), rel));
                    continue;
                }
                let t = tally.entry(ext_of(&name)).or_default();
                t.0 += 1;
                t.1 += md.len();
                seen += 1;
                if seen.is_multiple_of(PROGRESS_EVERY) {
                    progress(seen);
                    if cancel.load(Ordering::Relaxed) {
                        break 'roots;
                    }
                }
            }
        }
    }
    let mut out: Vec<TypeStat> = tally
        .into_iter()
        .map(|(ext, (files, bytes))| TypeStat { ext, files, bytes })
        .collect();
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.ext.cmp(&b.ext)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        assert_eq!(ext_of("a.TXT"), "txt");
        assert_eq!(ext_of("a.tar.gz"), "gz");
        assert_eq!(ext_of(".gitignore"), "");
        assert_eq!(ext_of("Makefile"), "");
        assert_eq!(ext_of("odd."), "");
    }

    #[test]
    fn tallies_types() {
        let root = std::env::temp_dir().join(format!("btu-typescan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let w = |rel: &str, n: usize| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![b'x'; n]).unwrap();
        };
        w("a.iso", 1000);
        w("sub/b.ISO", 500);
        w("sub/c.txt", 10);
        w("sub/deep/d.txt", 20);
        w("README", 5);
        w("node_modules/x.js", 9999);
        w("skipme/y.iso", 9999);

        let mut ig = Ignore::new();
        ig.add("node_modules/").unwrap();
        ig.add("/skipme").unwrap();
        let cancel = AtomicBool::new(false);
        let mut calls = 0;
        let stats = scan_types(&[(root.clone(), ig)], &cancel, &mut |_| calls += 1);
        assert_eq!(
            stats,
            [
                TypeStat {
                    ext: "iso".into(),
                    files: 2,
                    bytes: 1500
                },
                TypeStat {
                    ext: "txt".into(),
                    files: 2,
                    bytes: 30
                },
                TypeStat {
                    ext: "".into(),
                    files: 1,
                    bytes: 5
                },
            ]
        );
        assert_eq!(calls, 0, "fewer files than one progress step");

        // Cancelled before it starts: nothing.
        cancel.store(true, Ordering::Relaxed);
        assert!(scan_types(&[(root.clone(), Ignore::new())], &cancel, &mut |_| {}).is_empty());
        // A missing root is skipped quietly.
        let none = AtomicBool::new(false);
        assert!(scan_types(&[(root.join("missing"), Ignore::new())], &none, &mut |_| {}).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
