//! Tags: named, coloured labels put on files and folders, kept in
//! `tags.json` next to the job file.
//!
//! A tag has a fixed id (so a tab showing it, or its view settings, keep
//! working when it is renamed), a name and a colour. Items are kept by
//! path; a path that is gone (deleted, or on a drive not plugged in) keeps
//! its tags until the tag is deleted, so they come back with the drive.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Tag {
    pub id: u32,
    pub name: String,
    pub color: [u8; 3],
}

/// One tagged file or folder: its path as it was given, and its tags' ids.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Default)]
pub struct Tagged {
    pub path: String,
    pub tags: Vec<u32>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct Tags {
    /// In the order they are listed.
    pub tags: Vec<Tag>,
    pub items: Vec<Tagged>,
    /// `items` by [`key`].
    #[serde(skip)]
    index: HashMap<String, usize>,
}

impl PartialEq for Tags {
    fn eq(&self, o: &Tags) -> bool {
        self.tags == o.tags && self.items == o.items
    }
}

/// Colours offered for tags, and given to new ones in turn.
pub const PALETTE: [[u8; 3]; 12] = [
    [239, 68, 68],
    [249, 115, 22],
    [245, 158, 11],
    [234, 179, 8],
    [132, 204, 22],
    [16, 185, 129],
    [20, 184, 166],
    [14, 165, 233],
    [59, 130, 246],
    [139, 92, 246],
    [236, 72, 153],
    [120, 113, 108],
];

/// A path to compare: lowercase, no trailing `\` (but a drive's own).
pub fn key(path: &str) -> String {
    let t = path.trim_end_matches('\\').to_lowercase();
    if t.len() == 2 && t.ends_with(':') { t + "\\" } else { t }
}

/// `path` is `dir` or inside it (both as [`key`]s).
fn within(path: &str, dir: &str) -> bool {
    path == dir || (path.starts_with(dir) && (dir.ends_with('\\') || path[dir.len()..].starts_with('\\')))
}

impl Tags {
    /// The saved tags; none if the file is missing or unreadable.
    pub fn load(path: &Path) -> Tags {
        let mut t: Tags = fs::read(path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default();
        t.tidy();
        t
    }

    /// Save (write a temporary file, then rename it over the old one).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let json = serde_json::to_vec_pretty(self).expect("serializes");
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, json).map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Drop unknown ids, empty items and repeats; rebuild the index.
    fn tidy(&mut self) {
        let known: Vec<u32> = self.tags.iter().map(|t| t.id).collect();
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut items: Vec<Tagged> = Vec::new();
        for mut it in std::mem::take(&mut self.items) {
            it.tags.retain(|id| known.contains(id));
            match seen.get(&key(&it.path)) {
                Some(&k) => {
                    for id in it.tags {
                        if !items[k].tags.contains(&id) {
                            items[k].tags.push(id);
                        }
                    }
                }
                None => {
                    let mut ids = Vec::new();
                    for id in it.tags {
                        if !ids.contains(&id) {
                            ids.push(id);
                        }
                    }
                    it.tags = ids;
                    seen.insert(key(&it.path), items.len());
                    items.push(it);
                }
            }
        }
        items.retain(|it| !it.tags.is_empty());
        self.items = items;
        self.index = self.items.iter().enumerate().map(|(i, it)| (key(&it.path), i)).collect();
    }

    pub fn get(&self, id: u32) -> Option<&Tag> {
        self.tags.iter().find(|t| t.id == id)
    }

    fn name_taken(&self, name: &str, but: Option<u32>) -> bool {
        self.tags.iter().any(|t| Some(t.id) != but && t.name.eq_ignore_ascii_case(name))
    }

    fn clean_name(&self, name: &str, but: Option<u32>) -> Result<String, String> {
        let n = name.trim();
        if n.is_empty() {
            return Err("a tag needs a name".into());
        }
        if self.name_taken(n, but) {
            return Err(format!("there is already a tag called {n}"));
        }
        Ok(n.to_string())
    }

    /// The colour a new tag gets: the first in [`PALETTE`] no tag has yet.
    pub fn next_color(&self) -> [u8; 3] {
        PALETTE
            .iter()
            .copied()
            .find(|c| !self.tags.iter().any(|t| t.color == *c))
            .unwrap_or(PALETTE[self.tags.len() % PALETTE.len()])
    }

    /// A new tag at the end of the list; its id.
    pub fn create(&mut self, name: &str, color: Option<[u8; 3]>) -> Result<u32, String> {
        let name = self.clean_name(name, None)?;
        let id = self.tags.iter().map(|t| t.id).max().unwrap_or(0) + 1;
        let color = color.unwrap_or_else(|| self.next_color());
        self.tags.push(Tag { id, name, color });
        Ok(id)
    }

    /// The tag called `name` (any case), made if there is none.
    pub fn find_or_create(&mut self, name: &str) -> Result<u32, String> {
        match self.tags.iter().find(|t| t.name.eq_ignore_ascii_case(name.trim())) {
            Some(t) => Ok(t.id),
            None => self.create(name, None),
        }
    }

    pub fn rename(&mut self, id: u32, name: &str) -> Result<(), String> {
        let name = self.clean_name(name, Some(id))?;
        let t = self.tags.iter_mut().find(|t| t.id == id).ok_or("that tag is gone")?;
        t.name = name;
        Ok(())
    }

    pub fn recolor(&mut self, id: u32, color: [u8; 3]) {
        if let Some(t) = self.tags.iter_mut().find(|t| t.id == id) {
            t.color = color;
        }
    }

    /// Delete the tag and take it off everything.
    pub fn delete(&mut self, id: u32) {
        self.tags.retain(|t| t.id != id);
        self.tidy();
    }

    /// Move the tag at `from` to `to` in the list.
    pub fn reorder(&mut self, from: usize, to: usize) {
        if from < self.tags.len() && to < self.tags.len() && from != to {
            let t = self.tags.remove(from);
            self.tags.insert(to, t);
        }
    }

    /// `path`'s tags, in list order.
    pub fn of(&self, path: &str) -> Vec<&Tag> {
        let Some(&i) = self.index.get(&key(path)) else { return Vec::new() };
        let ids = &self.items[i].tags;
        self.tags.iter().filter(|t| ids.contains(&t.id)).collect()
    }

    pub fn has(&self, path: &str, id: u32) -> bool {
        self.index.get(&key(path)).is_some_and(|&i| self.items[i].tags.contains(&id))
    }

    /// Put the tag on (or take it off) every path.
    pub fn set(&mut self, paths: &[String], id: u32, on: bool) {
        if self.get(id).is_none() {
            return;
        }
        for p in paths {
            match self.index.get(&key(p)) {
                Some(&i) => {
                    let ids = &mut self.items[i].tags;
                    if on && !ids.contains(&id) {
                        ids.push(id);
                    } else if !on {
                        ids.retain(|x| *x != id);
                    }
                }
                None if on => {
                    self.index.insert(key(p), self.items.len());
                    self.items.push(Tagged { path: p.trim_end_matches('\\').to_string(), tags: vec![id] });
                }
                None => {}
            }
        }
        if !on {
            self.tidy();
        }
    }

    /// Every path with the tag, in the order they were tagged.
    pub fn paths(&self, id: u32) -> Vec<String> {
        self.items.iter().filter(|it| it.tags.contains(&id)).map(|it| it.path.clone()).collect()
    }

    pub fn count(&self, id: u32) -> usize {
        self.items.iter().filter(|it| it.tags.contains(&id)).count()
    }

    /// `from` was renamed or moved to `to`: it, and everything tagged
    /// inside it, keep their tags at the new place.
    pub fn moved(&mut self, from: &str, to: &str) {
        let (f, t) = (key(from), to.trim_end_matches('\\').to_string());
        let n = f.trim_end_matches('\\').chars().count();
        let mut changed = false;
        for it in &mut self.items {
            let k = key(&it.path);
            if within(&k, &f) {
                let rest: String = it.path.chars().skip(n).collect();
                it.path = format!("{t}{rest}");
                changed = true;
            }
        }
        if changed {
            self.tidy();
        }
    }

    /// `path` was deleted: it, and everything inside it, lose their tags.
    pub fn forget(&mut self, path: &str) {
        let f = key(path);
        let before = self.items.len();
        self.items.retain(|it| !within(&key(&it.path), &f));
        if self.items.len() != before {
            self.tidy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn create_rename_and_names_stay_unique() {
        let mut t = Tags::default();
        let work = t.create("Work", None).unwrap();
        let home = t.create("  Home ", Some([1, 2, 3])).unwrap();
        assert_ne!(work, home);
        assert_eq!(t.get(home).unwrap().name, "Home");
        assert_eq!(t.get(home).unwrap().color, [1, 2, 3]);
        assert_ne!(t.get(work).unwrap().color, t.next_color(), "the next colour is a new one");
        assert!(t.create("work", None).is_err());
        assert!(t.create("   ", None).is_err());
        assert!(t.rename(home, "WORK").is_err());
        t.rename(home, "Family").unwrap();
        t.rename(home, "family").unwrap();
        assert_eq!(t.find_or_create("FAMILY").unwrap(), home);
        let new = t.find_or_create("Taxes").unwrap();
        assert_eq!(t.tags.len(), 3);
        t.reorder(2, 0);
        assert_eq!(t.tags[0].id, new);
        t.reorder(0, 9);
        assert_eq!(t.tags[0].id, new);
    }

    #[test]
    fn tag_files_and_folders_any_case() {
        let mut t = Tags::default();
        let a = t.create("A", None).unwrap();
        let b = t.create("B", None).unwrap();
        t.set(&s(&[r"C:\Docs\x.txt", r"D:\Photos\"]), a, true);
        t.set(&s(&[r"c:\docs\X.TXT"]), b, true);
        t.set(&s(&[r"c:\docs\X.TXT"]), b, true);
        assert_eq!(t.of(r"C:\Docs\x.txt").iter().map(|x| x.id).collect::<Vec<_>>(), [a, b]);
        assert!(t.has(r"d:\photos", a));
        assert_eq!(t.paths(a), [r"C:\Docs\x.txt", r"D:\Photos"]);
        assert_eq!(t.count(b), 1);
        // Shown in the list's order, not the order they were put on.
        t.reorder(1, 0);
        assert_eq!(t.of(r"C:\Docs\x.txt")[0].id, b);
        t.set(&s(&[r"C:\Docs\x.txt"]), a, false);
        assert_eq!(t.of(r"C:\Docs\x.txt").len(), 1);
        t.set(&s(&[r"C:\Docs\x.txt"]), b, false);
        assert!(t.of(r"C:\Docs\x.txt").is_empty());
        assert_eq!(t.items.len(), 1, "an item without tags is not kept");
        // An unknown tag does nothing.
        t.set(&s(&[r"C:\y"]), 99, true);
        assert_eq!(t.items.len(), 1);
    }

    #[test]
    fn deleting_a_tag_takes_it_off_everything() {
        let mut t = Tags::default();
        let a = t.create("A", None).unwrap();
        let b = t.create("B", None).unwrap();
        t.set(&s(&[r"C:\1", r"C:\2"]), a, true);
        t.set(&s(&[r"C:\2"]), b, true);
        t.delete(a);
        assert!(t.get(a).is_none());
        assert_eq!(t.items.len(), 1);
        assert_eq!(t.of(r"C:\2")[0].id, b);
        assert!(t.of(r"C:\1").is_empty());
    }

    #[test]
    fn tags_follow_renames_and_moves_and_go_with_deletes() {
        let mut t = Tags::default();
        let a = t.create("A", None).unwrap();
        t.set(&s(&[r"C:\Work", r"C:\Work\Plan.docx", r"C:\Workshop\x", r"C:\Other"]), a, true);
        t.moved(r"c:\work", r"D:\Archive\Work 2024");
        assert!(t.has(r"D:\Archive\Work 2024", a));
        assert!(t.has(r"D:\Archive\Work 2024\Plan.docx", a));
        assert!(t.has(r"C:\Workshop\x", a), "a folder whose name only starts the same stays");
        assert!(!t.has(r"C:\Work", a));
        t.forget(r"D:\Archive");
        assert_eq!(t.paths(a), [r"C:\Workshop\x", r"C:\Other"]);
        // Moved onto a path already tagged: one item with both.
        let b = t.create("B", None).unwrap();
        t.set(&s(&[r"C:\New"]), b, true);
        t.moved(r"C:\Other", r"C:\New");
        assert_eq!(t.of(r"C:\New").len(), 2);
        assert_eq!(t.items.len(), 2);
    }

    #[test]
    fn save_and_load() {
        let dir = std::env::temp_dir().join(format!("btu-tags-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = dir.join("tags.json");
        assert_eq!(Tags::load(&p), Tags::default());
        let mut t = Tags::default();
        let a = t.create("A", None).unwrap();
        t.set(&s(&[r"C:\x"]), a, true);
        t.save(&p).unwrap();
        let back = Tags::load(&p);
        assert_eq!(back, t);
        assert!(back.has(r"c:\X", a), "the index is rebuilt on load");
        // A file with an unknown id and a repeat is tidied.
        fs::write(&p, r#"{"tags":[{"id":1,"name":"A","color":[1,1,1]}],"items":[{"path":"C:\\x","tags":[1,7]},{"path":"c:\\X","tags":[1]},{"path":"C:\\y","tags":[7]}]}"#).unwrap();
        let t = Tags::load(&p);
        assert_eq!(t.items, [Tagged { path: r"C:\x".into(), tags: vec![1] }]);
        fs::write(&p, b"nonsense").unwrap();
        assert_eq!(Tags::load(&p), Tags::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keys() {
        assert_eq!(key(r"C:\A\"), r"c:\a");
        assert_eq!(key("C:"), r"c:\");
        assert!(within(r"c:\a\b", r"c:\"));
        assert!(within(r"c:\a\b", r"c:\a"));
        assert!(!within(r"c:\ab", r"c:\a"));
    }
}
