//! The sidebar's folder tree: which folders are opened, and their
//! subfolders, read on a worker thread the first time a folder is opened
//! (so a slow network drive never stalls the window).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};

type Kids = Vec<(String, String)>;

pub struct Tree {
    open: HashSet<String>,
    /// Subfolders as (name, path); `None` while being read.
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
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Kids = rd
        .flatten()
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            let a = md.file_attributes();
            (a & 0x10 != 0 && a & 0x6 == 0).then(|| {
                (e.file_name().to_string_lossy().into_owned(), e.path().to_string_lossy().into_owned())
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

    pub fn is_open(&self, path: &str) -> bool {
        self.open.contains(&key(path))
    }

    /// Open or close a folder. Opening reads it again, so it is current.
    pub fn toggle(&mut self, path: &str, ctx: &egui::Context) {
        let k = key(path);
        if !self.open.remove(&k) {
            self.open.insert(k.clone());
            self.kids.insert(k.clone(), None);
            let (tx, dir, ctx) = (self.tx.clone(), path.to_string(), ctx.clone());
            std::thread::spawn(move || {
                let v = subfolders(&dir);
                let _ = tx.send((k, v));
                ctx.request_repaint();
            });
        }
    }

    /// The subfolders of an opened folder; `None` while they are read.
    pub fn children(&self, path: &str) -> Option<&Kids> {
        self.kids.get(&key(path)).and_then(|o| o.as_ref())
    }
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
}
