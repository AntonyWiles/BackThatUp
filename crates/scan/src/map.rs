//! Map of a drive or folder: a size tree for the treemap, with each node
//! classified as irreplaceable, rebuildable, junk or other.
//!
//! Every folder is kept. Within a folder only the largest files are kept as
//! their own nodes; the rest are lumped into one "smaller files" node, so a
//! drive with millions of files still fits comfortably in memory.

use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILES_KEPT_PER_FOLDER: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    /// Documents, photos, projects, keys, mail: can't be downloaded again.
    Irreplaceable,
    /// Windows, programs, games, package caches, build output.
    Rebuildable,
    /// Temp files, logs, crash dumps, caches.
    Junk,
    Other,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Irreplaceable => "irreplaceable",
            Category::Rebuildable => "rebuildable",
            Category::Junk => "junk",
            Category::Other => "other",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub bytes: u64,
    pub files: u64,
    pub dir: bool,
    /// A lump of several small files rather than one file.
    pub lumped: bool,
    pub category: Category,
    /// Bytes under this node per category (irreplaceable, rebuildable,
    /// junk, other), so a folder can be shown as what mostly fills it.
    pub by_category: [u64; 4],
    /// Newest modification time under this node, unix seconds (0 if unknown).
    pub modified: u64,
    /// Largest first.
    pub children: Vec<Node>,
}

impl Category {
    pub fn index(self) -> usize {
        match self {
            Category::Irreplaceable => 0,
            Category::Rebuildable => 1,
            Category::Junk => 2,
            Category::Other => 3,
        }
    }

    pub const ALL: [Category; 4] = [
        Category::Irreplaceable,
        Category::Rebuildable,
        Category::Junk,
        Category::Other,
    ];
}

impl Node {
    /// The category holding the most bytes under this node.
    pub fn dominant(&self) -> Category {
        let mut best = self.category;
        let mut max = 0;
        for c in Category::ALL {
            if self.by_category[c.index()] > max {
                max = self.by_category[c.index()];
                best = c;
            }
        }
        best
    }
}

/// Live counters a GUI can show while a scan runs.
#[derive(Debug, Default)]
pub struct ScanProgress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub cancel: AtomicBool,
}

/// Build the map of `root`.
pub fn build(root: &Path, progress: &ScanProgress) -> Node {
    let name = root.to_string_lossy().into_owned();
    let cat = classify_dir(&name, Category::Other);
    let mut node = walk(root, name, cat, progress);
    node.category = cat;
    node
}

fn walk(dir: &Path, name: String, parent_cat: Category, progress: &ScanProgress) -> Node {
    let mut node = Node {
        name,
        bytes: 0,
        files: 0,
        dir: true,
        lumped: false,
        category: parent_cat,
        by_category: [0; 4],
        modified: 0,
        children: Vec::new(),
    };
    if progress.cancel.load(Ordering::Relaxed) {
        return node;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return node;
    };
    let mut files: Vec<Node> = Vec::new();
    for ent in rd.flatten() {
        let Ok(md) = ent.metadata() else { continue };
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let child_name = ent.file_name().to_string_lossy().into_owned();
        if md.is_dir() {
            let cat = classify_dir(&child_name, parent_cat);
            let child = walk(&ent.path(), child_name, cat, progress);
            node.bytes += child.bytes;
            node.files += child.files;
            node.modified = node.modified.max(child.modified);
            for i in 0..4 {
                node.by_category[i] += child.by_category[i];
            }
            node.children.push(child);
        } else {
            let size = md.len();
            let modified = mtime(&md);
            node.modified = node.modified.max(modified);
            progress.files.fetch_add(1, Ordering::Relaxed);
            progress.bytes.fetch_add(size, Ordering::Relaxed);
            node.bytes += size;
            node.files += 1;
            let category = classify_file(&child_name, parent_cat);
            node.by_category[category.index()] += size;
            let mut by_category = [0; 4];
            by_category[category.index()] = size;
            files.push(Node {
                category,
                name: child_name,
                bytes: size,
                files: 1,
                dir: false,
                lumped: false,
                by_category,
                modified,
                children: Vec::new(),
            });
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.bytes));
    if files.len() > FILES_KEPT_PER_FOLDER {
        let rest = files.split_off(FILES_KEPT_PER_FOLDER);
        let n = rest.len() as u64;
        let mut by_category = [0; 4];
        for f in &rest {
            by_category[f.category.index()] += f.bytes;
        }
        files.push(Node {
            name: format!("{n} smaller files"),
            bytes: rest.iter().map(|f| f.bytes).sum(),
            files: n,
            dir: false,
            lumped: true,
            category: parent_cat,
            by_category,
            modified: rest.iter().map(|f| f.modified).max().unwrap_or(0),
            children: Vec::new(),
        });
    }
    node.children.extend(files);
    node.children.sort_by_key(|c| std::cmp::Reverse(c.bytes));
    node
}

fn mtime(md: &std::fs::Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Category of a folder from its name; unknown names inherit the parent's.
pub fn classify_dir(name: &str, parent: Category) -> Category {
    let n = name.to_lowercase();
    let n = n.trim_end_matches('\\');
    const JUNK: &[&str] = &[
        "temp",
        "tmp",
        "cache",
        ".cache",
        "caches",
        "cache2",
        "code cache",
        "gpucache",
        "inetcache",
        "crashdumps",
        "crashpad",
        "minidump",
        "logs",
        "$recycle.bin",
        "__pycache__",
        "d3dscache",
        "shadercache",
        "temporary internet files",
        "webcache",
    ];
    const REBUILD: &[&str] = &[
        "windows",
        "program files",
        "program files (x86)",
        "programdata",
        "node_modules",
        "target",
        ".gradle",
        ".m2",
        ".nuget",
        ".cargo",
        ".rustup",
        "packages",
        "steamapps",
        "winsxs",
        "system32",
        "syswow64",
        "obj",
        ".venv",
        "venv",
        "site-packages",
        "package cache",
        "installer",
        "softwaredistribution",
        "windowsapps",
        "programs",
        "epic games",
        "steam",
        "drivers",
        "driverstore",
        ".git",
        "dist",
        "build",
    ];
    const KEEP: &[&str] = &[
        "documents",
        "my documents",
        "pictures",
        "photos",
        "desktop",
        "videos",
        "music",
        "projects",
        "source",
        "repos",
        "src",
        ".ssh",
        ".gnupg",
        "onedrive",
        "dropbox",
        "thunderbird",
        "mail",
        "saved games",
        "contacts",
        "favorites",
        "camera roll",
    ];
    if JUNK.contains(&n) || n.ends_with(".tmp") || parent == Category::Junk {
        Category::Junk
    } else if REBUILD.contains(&n) {
        Category::Rebuildable
    } else if KEEP.contains(&n) && parent != Category::Rebuildable {
        Category::Irreplaceable
    } else {
        parent
    }
}

/// Category of a file from its name and extension.
pub fn classify_file(name: &str, parent: Category) -> Category {
    let n = name.to_lowercase();
    if matches!(n.as_str(), "pagefile.sys" | "hiberfil.sys" | "swapfile.sys") {
        return Category::Rebuildable;
    }
    if n.starts_with("thumbcache_") || n.starts_with("~$") {
        return Category::Junk;
    }
    let ext = n.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    const JUNK: &[&str] = &["tmp", "temp", "log", "dmp", "etl", "old", "bak", "chk"];
    const REBUILD: &[&str] = &[
        "exe", "dll", "sys", "msi", "msp", "cab", "pak", "vpk", "iso", "lib", "pdb", "o", "obj",
        "rlib", "jar", "whl",
    ];
    const KEEP: &[&str] = &[
        "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "pdf", "txt", "md", "rtf",
        "jpg", "jpeg", "png", "gif", "heic", "raw", "cr2", "cr3", "nef", "arw", "dng", "tif",
        "tiff", "psd", "kra", "xcf", "svg", "mp4", "mov", "mkv", "avi", "mp3", "flac", "wav",
        "m4a", "pst", "ost", "eml", "kdbx", "key", "pem", "rs", "py", "js", "ts", "c", "cpp", "h",
        "cs", "java", "go", "blend", "fbx", "sav",
    ];
    if JUNK.contains(&ext) {
        Category::Junk
    } else if parent == Category::Junk || parent == Category::Rebuildable {
        parent
    } else if REBUILD.contains(&ext) {
        Category::Rebuildable
    } else if KEEP.contains(&ext) {
        Category::Irreplaceable
    } else {
        parent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies() {
        use Category::*;
        assert_eq!(classify_dir("node_modules", Irreplaceable), Rebuildable);
        assert_eq!(classify_dir("Temp", Other), Junk);
        assert_eq!(classify_dir("anything", Junk), Junk);
        assert_eq!(classify_dir("Documents", Other), Irreplaceable);
        assert_eq!(classify_dir("Documents", Rebuildable), Rebuildable);
        assert_eq!(classify_file("x.LOG", Irreplaceable), Junk);
        assert_eq!(classify_file("photo.jpg", Other), Irreplaceable);
        assert_eq!(classify_file("photo.jpg", Rebuildable), Rebuildable);
        assert_eq!(classify_file("setup.exe", Other), Rebuildable);
        assert_eq!(classify_file("pagefile.sys", Other), Rebuildable);
    }

    #[test]
    fn builds_and_lumps() {
        let base = std::env::temp_dir().join(format!("btu-map-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("many")).unwrap();
        std::fs::create_dir_all(base.join("Temp")).unwrap();
        for i in 0..30 {
            std::fs::write(base.join(format!("many/f{i}.bin")), vec![0u8; 100 + i]).unwrap();
        }
        std::fs::write(base.join("Temp/x.dat"), vec![0u8; 5]).unwrap();
        let m = build(&base, &ScanProgress::default());
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(m.files, 31);
        let many = m.children.iter().find(|c| c.name == "many").unwrap();
        assert_eq!(many.children.len(), FILES_KEPT_PER_FOLDER + 1);
        assert_eq!(many.children.iter().filter(|c| c.lumped).count(), 1);
        assert_eq!(
            many.children.iter().map(|c| c.bytes).sum::<u64>(),
            many.bytes
        );
        let temp = m.children.iter().find(|c| c.name == "Temp").unwrap();
        assert_eq!(temp.category, Category::Junk);
    }
}
