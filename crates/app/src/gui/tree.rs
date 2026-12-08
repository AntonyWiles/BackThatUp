//! A folder tree (the sidebar's, and the Backup commander's): which folders
//! are opened, and their subfolders, read on a worker thread the first time
//! a folder is opened (so a slow network drive never stalls the window).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

type Kids = Vec<(String, String)>;

pub struct Tree {
    /// Opened folders: [`open_key`], and (root, path) as shown.
    open: HashMap<String, (String, String)>,
    /// Subfolders as (name, path); `None` while first being read. A folder
    /// read again keeps its old list until the new one is in.
    kids: HashMap<String, Option<Kids>>,
    /// Lists to read again the next time they are shown.
    stale: HashSet<String>,
    /// Hidden and system folders are listed too.
    hidden: bool,
    /// Just opened down to a folder: scroll its row into view once it shows.
    scroll: Option<Instant>,
    /// "Expand all" at work: (root, folder) whose every subfolder opens as
    /// it is read, and how many more folders may still open.
    grow: Vec<(String, String)>,
    grow_left: usize,
    /// Folders (as [`open_key`]) whose subfolders "Expand all" has opened
    /// already: one closed by hand afterwards stays closed.
    grown: HashSet<String>,
    tx: Sender<(String, Kids)>,
    rx: Receiver<(String, Kids)>,
}

fn key(p: &str) -> String {
    p.trim_end_matches('\\').to_lowercase()
}

/// `path` as opened under `root` (`|` can't be in a path).
fn open_key(root: &str, path: &str) -> String {
    format!("{}|{}", key(root), key(path))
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
            grow: Vec::new(),
            grow_left: 0,
            grown: HashSet::new(),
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

    /// Read the folder `path` is in again as it is next shown (`path` was
    /// deleted, moved or made by a file operation).
    pub fn parent_changed(&mut self, path: &str) {
        if let Some(parent) = std::path::Path::new(path.trim_end_matches('\\')).parent() {
            let k = key(&parent.to_string_lossy());
            if self.kids.contains_key(&k) {
                self.stale.insert(k);
            }
        }
    }

    /// Read every list again as it is next shown.
    pub fn refresh_all(&mut self) {
        self.stale = self.kids.keys().cloned().collect();
    }

    /// Whether `path` is open in the copy of it under `root` (a folder can
    /// show under more than one root, e.g. a pinned folder and its drive,
    /// and each copy opens on its own). The Backup tree's roots never
    /// overlap and pass "".
    pub fn is_open(&self, root: &str, path: &str) -> bool {
        self.open.contains_key(&open_key(root, path))
    }

    /// The opened folders to save, as `root|path` (just `path` with no
    /// root). Those known to be empty (or gone) are left out.
    pub fn open_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .open
            .values()
            .filter(|(_, p)| !matches!(self.kids.get(&key(p)), Some(Some(v)) if v.is_empty()))
            .map(|(r, p)| if r.is_empty() { p.clone() } else { format!("{r}|{p}") })
            .collect();
        v.sort_by_key(|p| p.to_lowercase());
        v
    }

    /// Open these folders again (as saved by [`Tree::open_paths`]). Each is
    /// read when it first shows, so folders under closed ones cost nothing.
    pub fn set_open(&mut self, saved: &[String]) {
        self.open = saved
            .iter()
            .map(|s| {
                let (r, p) = s.split_once('|').unwrap_or(("", s));
                (open_key(r, p), (r.to_string(), p.to_string()))
            })
            .collect();
    }

    /// Folders saved before each root kept its own: put each under the
    /// deepest of `roots` that holds it, as it showed opened there.
    pub fn adopt(&mut self, roots: &[String]) {
        let loose: Vec<String> = self.open.iter().filter(|(_, (r, _))| r.is_empty()).map(|(k, _)| k.clone()).collect();
        for k in loose {
            let (_, p) = self.open.remove(&k).unwrap_or_default();
            if let Some(r) = deepest_root(&p, roots) {
                self.open.insert(open_key(&r, &p), (r, p));
            }
        }
    }

    /// Open or close a folder. Opening reads it again, so it is current.
    /// Closing also closes every folder opened below it (in the same root),
    /// so it opens again with only its own subfolders showing.
    pub fn toggle(&mut self, root: &str, path: &str, ctx: &egui::Context) {
        if self.open.remove(&open_key(root, path)).is_none() {
            self.expand(root, path, ctx);
        } else {
            self.close_below(root, path);
        }
    }

    /// Open `path` (under `root`) and every folder below it, as each is
    /// read. Stops after [`Tree::EXPAND_MAX`] folders, so a whole drive
    /// can't flood the window.
    pub fn expand_all(&mut self, root: &str, path: &str, ctx: &egui::Context) {
        self.grow.push((root.to_string(), path.to_string()));
        self.grow_left = Tree::EXPAND_MAX;
        self.grown.clear();
        if !self.is_open(root, path) {
            self.expand(root, path, ctx);
        }
    }

    pub const EXPAND_MAX: usize = 2000;

    /// Close `path` (under `root`) and every folder opened below it.
    pub fn collapse_all(&mut self, root: &str, path: &str) {
        let (r, p) = (key(root), key(path));
        self.grow.retain(|(gr, gp)| key(gr) != r || !(key(gp) == p || key(gp).starts_with(&format!("{p}\\"))));
        self.close_below(root, path);
        self.open.remove(&open_key(root, path));
    }

    /// Forget the folders opened below `path` under `root`.
    fn close_below(&mut self, root: &str, path: &str) {
        let (r, under) = (key(root), format!("{}\\", key(path)));
        self.open.retain(|_, (or, op)| key(or) != r || !key(op).starts_with(&under));
    }

    fn expand(&mut self, root: &str, path: &str, ctx: &egui::Context) {
        self.open.insert(open_key(root, path), (root.to_string(), path.to_string()));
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
    /// `scoped`: each root keeps its own open folders (the sidebar); else
    /// they are shared (the Backup tree).
    pub fn reveal(&mut self, dir: &str, prefer: &str, roots: &[String], scoped: bool, ctx: &egui::Context) -> Option<String> {
        let root = pick_root(dir, prefer, roots)?;
        let scope = if scoped { root.as_str() } else { "" };
        for p in path_down(&root, dir) {
            if !self.is_open(scope, &p) {
                self.expand(scope, &p, ctx);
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
        self.grow_from(path, ctx);
        self.kids.get(&key(path)).and_then(|o| o.as_ref())
    }

    /// "Expand all": open the subfolders of `path` once they are read, if it
    /// is open in a copy being expanded.
    fn grow_from(&mut self, path: &str, ctx: &egui::Context) {
        if self.grow.is_empty() {
            return;
        }
        let Some(Some(kids)) = self.kids.get(&key(path)) else { return };
        let k = key(path);
        let roots: Vec<String> = self
            .grow
            .iter()
            .filter(|(r, base)| {
                let b = key(base);
                (k == b || k.starts_with(&format!("{b}\\"))) && self.is_open(r, path)
            })
            .map(|(r, _)| r.clone())
            .collect();
        let roots: Vec<String> = roots.into_iter().filter(|r| !self.grown.contains(&open_key(r, path))).collect();
        if roots.is_empty() {
            return;
        }
        let kids = kids.clone();
        for r in roots {
            self.grown.insert(open_key(&r, path));
            for (_, p) in &kids {
                if self.grow_left == 0 {
                    self.grow.clear();
                    return;
                }
                if !self.is_open(&r, p) {
                    self.grow_left -= 1;
                    self.expand(&r, p, ctx);
                }
            }
        }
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
    fn closing_forgets_folders_opened_below() {
        let mut t = Tree::new();
        t.set_open(&[
            r"C:\|C:\".into(),
            r"C:\|C:\a".into(),
            r"C:\|C:\a\b".into(),
            r"C:\|C:\ab".into(),
            r"C:\a|C:\a\b".into(),
        ]);
        t.toggle(r"C:\", r"C:\a", &egui::Context::default());
        assert!(!t.is_open(r"C:\", r"C:\a"));
        assert!(!t.is_open(r"C:\", r"C:\a\b"));
        // A sibling sharing the prefix, the parent and another root's copy stay.
        assert!(t.is_open(r"C:\", r"C:\ab"));
        assert!(t.is_open(r"C:\", r"C:\"));
        assert!(t.is_open(r"C:\a", r"C:\a\b"));
    }

    #[test]
    fn a_deleted_folder_reads_its_parent_again() {
        let d = std::env::temp_dir().join(format!("btu-tree-del-{}", std::process::id()));
        let sub = d.join("gone");
        std::fs::create_dir_all(&sub).unwrap();
        let ctx = egui::Context::default();
        let mut t = Tree::new();
        let dir = d.to_string_lossy().into_owned();
        let wait = |t: &mut Tree| {
            let start = Instant::now();
            loop {
                t.poll();
                if let Some(k) = t.children(&dir, &ctx) {
                    return k.clone();
                }
                assert!(start.elapsed().as_secs() < 10, "never read");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        assert_eq!(wait(&mut t).len(), 1);
        std::fs::remove_dir(&sub).unwrap();
        t.parent_changed(&format!("{}\\", sub.to_string_lossy()));
        // Read again on the next look: empty once the new list is in.
        let start = Instant::now();
        while !wait(&mut t).is_empty() {
            assert!(start.elapsed().as_secs() < 10, "parent never read again");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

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
        assert!(t.is_open("", r"d:\work\"));
        assert_eq!(t.open_paths(), [r"C:\", r"D:\Work"]);
        // A folder read and found empty (or gone) is not kept.
        t.kids.insert(key(r"D:\Work"), Some(Vec::new()));
        assert_eq!(t.open_paths(), [r"C:\"]);
    }

    #[test]
    fn each_root_opens_its_own_copy() {
        let dl = r"C:\Users\me\Downloads";
        let mut t = Tree::new();
        t.set_open(&[format!(r"C:\|{dl}"), r"C:\|C:\".to_string()]);
        assert!(t.is_open(r"C:\", dl));
        // The pinned copy stays closed.
        assert!(!t.is_open(dl, dl));
        assert_eq!(t.open_paths(), [r"C:\|C:\".to_string(), format!(r"C:\|{dl}")]);
    }

    #[test]
    fn saved_folders_go_under_their_deepest_root() {
        let dl = r"C:\Users\me\Downloads";
        let mut t = Tree::new();
        t.set_open(&[dl.to_string(), r"C:\Users".to_string(), r"Z:\gone".to_string()]);
        t.adopt(&[r"C:\".to_string(), dl.to_string()]);
        assert!(t.is_open(dl, dl));
        assert!(!t.is_open(r"C:\", dl));
        assert!(t.is_open(r"C:\", r"C:\Users"));
        assert_eq!(t.open.len(), 2);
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
