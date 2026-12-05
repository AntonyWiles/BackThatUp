//! The sidebar's folder tree: which folders are opened, and their
//! subfolders, read on a worker thread the first time a folder is opened
//! (so a slow network drive never stalls the window).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};

type Kids = Vec<(String, String)>;

pub struct Tree {
    open: HashSet<String>,
    /// Subfolders as (name, path); `None` while first being read. A folder
    /// read again keeps its old list until the new one is in.
    kids: HashMap<String, Option<Kids>>,
    tx: Sender<(String, Kids)>,
    rx: Receiver<(String, Kids)>,
}

fn key(p: &str) -> String {
    p.trim_end_matches('\\').to_lowercase()
}

/// Subfolders of `dir`, hidden and system ones left out, in Explorer's order.
pub fn subfolders(dir: &str) -> Kids {
    use std::os::windows::fs::MetadataExt;
    let Ok(rd) = std::fs::read_dir(btu_shell::disk_path(dir)) else {
        return Vec::new();
    };
    let mut v: Kids = rd
        .flatten()
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            let a = md.file_attributes();
            (a & 0x10 != 0 && a & 0x6 == 0).then(|| {
                let name = e.file_name().to_string_lossy().into_owned();
                // From `dir`: `e.path()` would carry `\\?\` for odd names.
                let full = std::path::Path::new(dir).join(&name).to_string_lossy().into_owned();
                (name, full)
            })
        })
        .collect();
    v.sort_by(|a, b| super::explorer::natural(&a.0, &b.0));
    v
}

impl Tree {
    pub fn new() -> Tree {
        let (tx, rx) = mpsc::channel();
        Tree {
            open: HashSet::new(),
            kids: HashMap::new(),
            tx,
            rx,
        }
    }

    pub fn poll(&mut self) {
        while let Ok((k, v)) = self.rx.try_recv() {
            self.kids.insert(k, Some(v));
        }
    }

    /// Whether `path` has been read and has no subfolders (so its row needs
    /// no arrow).
    pub fn known_empty(&self, path: &str) -> bool {
        matches!(self.kids.get(&key(path)), Some(Some(v)) if v.is_empty())
    }

    /// Read `path`'s subfolders again if the tree has read them before
    /// (something in it was added, removed or renamed).
    pub fn refresh(&mut self, path: &str, ctx: &egui::Context) {
        if matches!(self.kids.get(&key(path)), Some(Some(_))) {
            self.read(path, ctx);
        }
    }

    pub fn is_open(&self, path: &str) -> bool {
        self.open.contains(&key(path))
    }

    /// Open or close a folder. Opening reads it again, so it is current.
    pub fn toggle(&mut self, path: &str, ctx: &egui::Context) {
        if !self.open.remove(&key(path)) {
            self.expand(path, ctx);
        }
    }

    fn expand(&mut self, path: &str, ctx: &egui::Context) {
        self.open.insert(key(path));
        self.read(path, ctx);
    }

    fn read(&mut self, path: &str, ctx: &egui::Context) {
        let k = key(path);
        if !matches!(self.kids.get(&k), Some(Some(_))) {
            self.kids.insert(k.clone(), None);
        }
        let (tx, dir, ctx) = (self.tx.clone(), path.to_string(), ctx.clone());
        std::thread::spawn(move || {
            let v = subfolders(&dir);
            let _ = tx.send((k, v));
            ctx.request_repaint();
        });
    }

    /// Open the tree down to `dir`, under the deepest of `roots` (pinned
    /// folders and drives) that holds it, so its row shows. Folders
    /// already open are left as they are. False when no root holds it.
    pub fn reveal(&mut self, dir: &str, roots: &[String], ctx: &egui::Context) -> bool {
        let Some(root) = deepest_root(dir, roots) else {
            return false;
        };
        for p in path_down(&root, dir) {
            if !self.is_open(&p) {
                self.expand(&p, ctx);
            }
        }
        true
    }

    /// The subfolders of an opened folder; `None` while they are read.
    pub fn children(&self, path: &str) -> Option<&Kids> {
        self.kids.get(&key(path)).and_then(|o| o.as_ref())
    }
}

/// The deepest of `roots` that is `dir` or holds it.
fn deepest_root(dir: &str, roots: &[String]) -> Option<String> {
    let d = key(dir);
    roots
        .iter()
        .filter(|r| {
            let r = key(r);
            d == r || d.starts_with(&format!("{r}\\"))
        })
        .max_by_key(|r| key(r).len())
        .cloned()
}

/// The folders to open to show `dir` under `root`: `root` and every folder
/// below it down to `dir`'s parent.
fn path_down(root: &str, dir: &str) -> Vec<String> {
    let r = key(root);
    let mut v: Vec<String> = std::path::Path::new(dir)
        .ancestors()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .take_while(|a| key(a).len() >= r.len())
        .collect();
    v.reverse();
    if let Some(first) = v.first_mut() {
        // Keep the root as the sidebar names it (a drive is `C:\`).
        *first = root.to_string();
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subfolders_only_in_order() {
        let d = std::env::temp_dir().join(format!("btu-tree-{}", std::process::id()));
        for s in ["b10", "b9", "a"] {
            std::fs::create_dir_all(d.join(s)).unwrap();
        }
        std::fs::write(d.join("file.txt"), "x").unwrap();
        let names: Vec<_> = subfolders(&d.to_string_lossy()).into_iter().map(|x| x.0).collect();
        assert_eq!(names, ["a", "b9", "b10"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reveal_opens_from_the_deepest_root() {
        let roots = [r"C:\".to_string(), r"C:\Users\me\Documents".to_string(), r"D:\".to_string()];
        assert_eq!(deepest_root(r"C:\Users\me\Documents\a\b", &roots).as_deref(), Some(r"C:\Users\me\Documents"));
        assert_eq!(deepest_root(r"C:\Windows", &roots).as_deref(), Some(r"C:\"));
        assert_eq!(deepest_root(r"C:\Users\me\Documents2", &roots).as_deref(), Some(r"C:\"));
        assert_eq!(deepest_root(r"E:\x", &roots), None);
        assert_eq!(path_down(r"C:\Users\me\Documents", r"C:\Users\me\Documents\a\b"), [r"C:\Users\me\Documents", r"C:\Users\me\Documents\a"]);
        assert_eq!(path_down(r"C:\", r"C:\Windows\System32"), [r"C:\", r"C:\Windows"]);
        assert!(path_down(r"C:\", r"C:\").is_empty());
        assert_eq!(path_down(r"D:\", r"D:\x"), [r"D:\"]);
    }
}
