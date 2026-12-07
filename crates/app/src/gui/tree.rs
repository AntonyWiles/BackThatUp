//! A folder tree (the sidebar's, and the Backup commander's): which folders
//! are opened, and their subfolders, read on a worker thread the first time
//! a folder is opened (so a slow network drive never stalls the window).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

type Kids = Vec<(String, String)>;

pub struct Tree {
    /// Opened folders: lowercased key, and the path as shown.
    open: HashMap<String, String>,
    /// Subfolders as (name, path); `None` while first being read. A folder
    /// read again keeps its old list until the new one is in.
    kids: HashMap<String, Option<Kids>>,
    /// Lists to read again the next time they are shown.
    stale: HashSet<String>,
    /// Hidden and system folders are listed too.
    hidden: bool,
    /// Just opened down to a folder: scroll its row into view once it shows.
    scroll: Option<Instant>,
    tx: Sender<(String, Kids)>,
    rx: Receiver<(String, Kids)>,
}

fn key(p: &str) -> String {
    p.trim_end_matches('\\').to_lowercase()
}

/// Subfolders of `dir` in Explorer's order, hidden and system ones only
/// with `hidden`.
pub fn subfolders(dir: &str, hidden: bool) -> Kids {
    use std::os::windows::fs::MetadataExt;
    if btu_jobs::vdisk::is_virtual(dir) {
        return super::files::dirs_of(dir);
    }
    let Ok(rd) = std::fs::read_dir(btu_shell::disk_path(dir)) else {
        return Vec::new();
    };
    let mut v: Kids = rd
        .flatten()
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            let a = md.file_attributes();
            (a & 0x10 != 0 && (hidden || a & 0x6 == 0)).then(|| {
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
        Tree::build(false)
    }

    /// A tree that lists hidden and system folders too.
    pub fn with_hidden() -> Tree {
        Tree::build(true)
    }

    fn build(hidden: bool) -> Tree {
        let (tx, rx) = mpsc::channel();
        Tree {
            open: HashMap::new(),
            kids: HashMap::new(),
            stale: HashSet::new(),
            hidden,
            scroll: None,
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

    /// Read every list again as it is next shown.
    pub fn refresh_all(&mut self) {
        self.stale = self.kids.keys().cloned().collect();
    }

    pub fn is_open(&self, path: &str) -> bool {
        self.open.contains_key(&key(path))
    }

    /// The opened folders, as shown, to save. Those known to be empty (or
    /// gone) are left out.
    pub fn open_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .open
            .iter()
            .filter(|(k, _)| !matches!(self.kids.get(*k), Some(Some(v)) if v.is_empty()))
            .map(|(_, p)| p.clone())
            .collect();
        v.sort_by_key(|p| key(p));
        v
    }

    /// Open these folders again (as saved). Each is read when it first
    /// shows, so folders under closed ones cost nothing.
    pub fn set_open(&mut self, paths: &[String]) {
        self.open = paths.iter().map(|p| (key(p), p.clone())).collect();
    }

    /// Open or close a folder. Opening reads it again, so it is current.
    pub fn toggle(&mut self, path: &str, ctx: &egui::Context) {
        if self.open.remove(&key(path)).is_none() {
            self.expand(path, ctx);
        }
    }

    fn expand(&mut self, path: &str, ctx: &egui::Context) {
        self.open.insert(key(path), path.to_string());
        self.read(path, ctx);
    }

    fn read(&mut self, path: &str, ctx: &egui::Context) {
        let k = key(path);
        if !matches!(self.kids.get(&k), Some(Some(_))) {
            self.kids.insert(k.clone(), None);
        }
        let (tx, dir, ctx, hidden) = (self.tx.clone(), path.to_string(), ctx.clone(), self.hidden);
        std::thread::spawn(move || {
            let v = subfolders(&dir, hidden);
            let _ = tx.send((k, v));
            ctx.request_repaint();
        });
    }

    /// Open the tree down to `dir` so its row shows: under `prefer` (the
    /// root the user is browsing under) when it holds `dir`, else under the
    /// deepest of `roots` (pinned folders and drives) that does. Folders
    /// already open are left as they are, and its row is scrolled into view
    /// once it shows (see [`Tree::take_scroll`]). Returns the root used.
    pub fn reveal(&mut self, dir: &str, prefer: &str, roots: &[String], ctx: &egui::Context) -> Option<String> {
        let root = pick_root(dir, prefer, roots)?;
        for p in path_down(&root, dir) {
            if !self.is_open(&p) {
                self.expand(&p, ctx);
            }
        }
        self.scroll = Some(Instant::now());
        Some(root)
    }

    /// The row of the folder revealed last is drawn: whether to scroll it
    /// into view (only once, and not after it took too long to show).
    pub fn take_scroll(&mut self) -> bool {
        self.scroll.take().is_some_and(|t| t.elapsed().as_secs() < 3)
    }

    /// The subfolders of an opened folder; `None` while they are read.
    pub fn children(&mut self, path: &str, ctx: &egui::Context) -> Option<&Kids> {
        // Read when stale, or opened from the saved layout and not read yet.
        if self.stale.remove(&key(path)) || !self.kids.contains_key(&key(path)) {
            self.read(path, ctx);
        }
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

/// The root to show `dir` under: `prefer` if it is still one of `roots`
/// and holds `dir`, else the deepest that does.
fn pick_root(dir: &str, prefer: &str, roots: &[String]) -> Option<String> {
    let mine = roots.iter().find(|r| key(r) == key(prefer));
    mine.and_then(|r| deepest_root(dir, std::slice::from_ref(r))).or_else(|| deepest_root(dir, roots))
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
        let names: Vec<_> = subfolders(&d.to_string_lossy(), false).into_iter().map(|x| x.0).collect();
        assert_eq!(names, ["a", "b9", "b10"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn open_folders_are_kept_as_shown() {
        let mut t = Tree::new();
        t.set_open(&[r"D:\Work".to_string(), r"C:\".to_string()]);
        assert!(t.is_open(r"d:\work\"));
        assert_eq!(t.open_paths(), [r"C:\", r"D:\Work"]);
        // A folder read and found empty (or gone) is not kept.
        t.kids.insert(key(r"D:\Work"), Some(Vec::new()));
        assert_eq!(t.open_paths(), [r"C:\"]);
    }

    #[test]
    fn reveal_opens_from_the_deepest_root() {
        let roots = [r"C:\".to_string(), r"C:\Users\me\Documents".to_string(), r"D:\".to_string()];
        assert_eq!(deepest_root(r"C:\Users\me\Documents\a\b", &roots).as_deref(), Some(r"C:\Users\me\Documents"));
        assert_eq!(deepest_root(r"C:\Windows", &roots).as_deref(), Some(r"C:\"));
        assert_eq!(deepest_root(r"C:\Users\me\Documents2", &roots).as_deref(), Some(r"C:\"));
        assert_eq!(deepest_root(r"E:\x", &roots), None);
        // Browsing under C:\ stays under it, even into a pinned folder.
        assert_eq!(pick_root(r"C:\Users\me\Documents\a", r"C:\", &roots).as_deref(), Some(r"C:\"));
        assert_eq!(pick_root(r"D:\x", r"C:\", &roots).as_deref(), Some(r"D:\"));
        assert_eq!(pick_root(r"C:\Users\me\Documents\a", "", &roots).as_deref(), Some(r"C:\Users\me\Documents"));
        assert_eq!(path_down(r"C:\Users\me\Documents", r"C:\Users\me\Documents\a\b"), [r"C:\Users\me\Documents", r"C:\Users\me\Documents\a"]);
        assert_eq!(path_down(r"C:\", r"C:\Windows\System32"), [r"C:\", r"C:\Windows"]);
        assert!(path_down(r"C:\", r"C:\").is_empty());
        assert_eq!(path_down(r"D:\", r"D:\x"), [r"D:\"]);
    }
}
