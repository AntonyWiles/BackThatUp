//! What a job backs up, as a tree of tick boxes: the job's sources are the
//! ticked folders (each with everything below it), and `skip` lists the
//! files and folders below a source that are unticked again.
//!
//! The tree is drawn from these two lists; ticking or unticking a box edits
//! them so that they stay minimal: sources never contain each other, every
//! skipped path is inside a source, and no skipped path is inside another.

use std::path::Path;

/// A tick box: the whole thing, part of it, or none of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    On,
    Partial,
    Off,
}

/// The sources and skipped paths of a job, edited through tick boxes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub sources: Vec<String>,
    pub skip: Vec<String>,
}

/// `C:/Users/x/` -> `C:\Users\x`; a drive stays `C:\`.
pub fn norm(p: &str) -> String {
    // A trailing space can be part of a name ("Mazda "), so only line
    // breaks and tabs come off the end.
    let mut s = p.trim_start().trim_end_matches(['\r', '\n', '\t']).replace('/', "\\");
    while s.ends_with('\\') && s.len() > 3 {
        s.pop();
    }
    if s.len() == 2 && s.ends_with(':') {
        s.push('\\');
    }
    s
}

/// Is `p` the same as `root` or inside it? Case-insensitive, normalized.
pub fn within(p: &str, root: &str) -> bool {
    let (p, root) = (norm(p).to_lowercase(), norm(root).to_lowercase());
    if p == root {
        return true;
    }
    let prefix = if root.ends_with('\\') {
        root
    } else {
        format!("{root}\\")
    };
    p.starts_with(&prefix)
}

/// Inside `root` and not `root` itself.
fn strictly_within(p: &str, root: &str) -> bool {
    within(p, root) && !same(p, root)
}

fn same(a: &str, b: &str) -> bool {
    norm(a).eq_ignore_ascii_case(&norm(b))
}

/// `p` relative to `root` (which contains it), `\`-separated, "" for itself.
fn relative(p: &str, root: &str) -> String {
    let (p, root) = (norm(p), norm(root));
    p.get(root.len()..)
        .unwrap_or("")
        .trim_start_matches('\\')
        .to_string()
}

/// `p` relative to `root`, `/`-separated (empty for `root` itself), if it
/// is inside it.
pub fn rel_within(root: &str, p: &str) -> Option<String> {
    within(p, root).then(|| relative(p, root).replace('\\', "/"))
}

impl Selection {
    pub fn new(sources: &[String], skip: &[String]) -> Selection {
        Selection {
            sources: sources.iter().map(|s| norm(s)).collect(),
            skip: skip.iter().map(|s| norm(s)).collect(),
        }
    }

    /// The source `p` is in, if any.
    pub fn source_of(&self, p: &str) -> Option<&str> {
        self.sources
            .iter()
            .find(|s| within(p, s))
            .map(String::as_str)
    }

    /// Is `p` backed up as a whole, in part, or not at all?
    pub fn check(&self, p: &str) -> Check {
        if self.source_of(p).is_some() {
            if self.skip.iter().any(|k| within(p, k)) {
                Check::Off
            } else if self.skip.iter().any(|k| strictly_within(k, p)) {
                Check::Partial
            } else {
                Check::On
            }
        } else if self.sources.iter().any(|s| strictly_within(s, p)) {
            Check::Partial
        } else {
            Check::Off
        }
    }

    /// Tick (`on`) or untick `p` with everything below it. `list` gives the
    /// full paths of a folder's children; it is needed to tick something
    /// inside an unticked folder of a source, whose other children then
    /// stay unticked.
    pub fn set(&mut self, p: &str, on: bool, list: &dyn Fn(&str) -> Vec<String>) {
        let p = norm(p);
        let below = |x: &String| within(x, &p);
        match (self.source_of(&p).map(str::to_owned), on) {
            (Some(src), false) => {
                self.skip.retain(|k| !below(k));
                if same(&src, &p) {
                    self.sources.retain(|s| !same(s, &src));
                } else {
                    self.skip.push(p);
                }
            }
            (Some(_), true) => {
                let cover = self.skip.iter().find(|k| within(&p, k)).cloned();
                self.skip.retain(|k| !below(k));
                if let Some(k) = cover.filter(|k| !same(k, &p)) {
                    // Untick everything along the way except the path to `p`.
                    self.skip.retain(|x| !same(x, &k));
                    let mut cur = k;
                    for part in relative(&p, &cur).split('\\') {
                        for child in list(&cur) {
                            let name = Path::new(&child)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            if !name.eq_ignore_ascii_case(part) {
                                self.skip.push(norm(&child));
                            }
                        }
                        cur = norm(&Path::new(&cur).join(part).to_string_lossy());
                    }
                }
            }
            (None, false) => {
                self.sources.retain(|s| !below(s));
                self.skip.retain(|k| !below(k));
            }
            (None, true) => {
                self.sources.retain(|s| !below(s));
                self.skip.retain(|k| !below(k));
                self.sources.push(p);
            }
        }
        self.sources.sort_by_key(|s| s.to_lowercase());
        self.skip.sort_by_key(|s| s.to_lowercase());
    }

    /// Tick the file `p`. Sources are folders, so a file outside every
    /// source makes its folder one, with the folder's other children
    /// unticked (as they were: ticked sources below it stay ticked).
    pub fn tick_file(&mut self, p: &str, list: &dyn Fn(&str) -> Vec<String>) {
        let p = norm(p);
        let parent = Path::new(&p).parent().map(|d| norm(&d.to_string_lossy()));
        let Some(parent) = parent.filter(|d| !same(d, &p) && self.source_of(&p).is_none()) else {
            return self.set(&p, true, list);
        };
        let old = self.clone();
        self.set(&parent, true, list);
        for child in list(&parent) {
            if same(&child, &p) {
                continue;
            }
            match old.check(&child) {
                Check::On => {}
                Check::Off => self.set(&child, false, list),
                Check::Partial => {
                    self.set(&child, false, list);
                    for s in old.sources.iter().filter(|s| within(s, &child)) {
                        self.set(s, true, list);
                        for k in old.skip.iter().filter(|k| strictly_within(k, s)) {
                            self.set(k, false, list);
                        }
                    }
                }
            }
        }
    }

    /// A source with more of its contents left out than kept becomes the
    /// kept things themselves: four files picked in a folder of sixty are
    /// four sources, not the folder and fifty-six exclusions (which would
    /// also take in anything new that turns up there). Repeats down the
    /// tree. Only for jobs that take several sources.
    pub fn fold(&mut self, list: &dyn Fn(&str) -> Vec<String>) {
        let mut i = 0;
        while i < self.sources.len() {
            let src = self.sources[i].clone();
            let direct: Vec<String> = self
                .skip
                .iter()
                .filter(|k| strictly_within(k, &src) && !relative(k, &src).contains('\\'))
                .cloned()
                .collect();
            if direct.is_empty() {
                i += 1;
                continue;
            }
            let kids = list(&src);
            let kept: Vec<String> = kids
                .iter()
                .map(|c| norm(c))
                .filter(|c| !direct.iter().any(|k| same(k, c)))
                .collect();
            // Only when every exclusion is one of what is listed now, so
            // nothing left out is lost by the change.
            let known = direct.iter().all(|k| kids.iter().any(|c| same(k, c)));
            if !known || kept.is_empty() || kept.len() >= direct.len() {
                i += 1;
                continue;
            }
            self.skip.retain(|k| !direct.iter().any(|d| same(d, k)));
            self.sources.remove(i);
            self.sources.extend(kept);
            // Look at the new sources too (they were pushed to the end).
        }
        self.sources.sort_by_key(|s| s.to_lowercase());
        self.skip.sort_by_key(|s| s.to_lowercase());
    }

    /// Ignore rules for one source: its skipped paths, anchored to it
    /// (`/Users/x/AppData`).
    pub fn rules_for(&self, source: &str) -> Vec<String> {
        self.skip
            .iter()
            .filter(|k| strictly_within(k, source))
            .map(|k| format!("/{}", relative(k, source).replace('\\', "/")))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A pretend disk: folder -> children.
    fn disk() -> impl Fn(&str) -> Vec<String> {
        let tree: HashMap<&str, Vec<&str>> = HashMap::from([
            ("c:\\", vec!["Users", "Windows"]),
            ("c:\\users", vec!["a", "b", "Public"]),
            ("c:\\users\\a", vec!["Docs", "AppData", "notes.txt"]),
            ("c:\\users\\a\\appdata", vec!["Local", "Roaming"]),
        ]);
        move |p: &str| {
            let key = norm(p).to_lowercase();
            tree.get(key.as_str())
                .map(|c| {
                    c.iter()
                        .map(|n| norm(&Path::new(&norm(p)).join(n).to_string_lossy()))
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    #[test]
    fn paths() {
        assert_eq!(norm("c:/users/"), "c:\\users");
        assert_eq!(norm("C:"), "C:\\");
        assert_eq!(norm("C:\\"), "C:\\");
        assert_eq!(norm("D:\\x\\Mazda \\"), "D:\\x\\Mazda ");
        assert_eq!(norm("  D:\\x\r\n"), "D:\\x");
        assert!(within("C:\\Users\\A", "c:\\users"));
        assert!(within("C:\\Users", "C:\\"));
        assert!(!within("C:\\Users2", "C:\\Users"));
        assert_eq!(relative("C:\\Users\\a\\b", "c:\\users"), "a\\b");
        assert_eq!(relative("C:\\Users", "C:\\"), "Users");
    }

    #[test]
    fn tick_and_untick() {
        let ls = disk();
        let mut s = Selection::default();
        s.set("C:\\Users\\a", true, &ls);
        assert_eq!(s.sources, ["C:\\Users\\a"]);
        assert_eq!(s.check("C:\\Users\\a\\Docs"), Check::On);
        assert_eq!(s.check("C:\\Users"), Check::Partial);
        assert_eq!(s.check("C:\\"), Check::Partial);
        assert_eq!(s.check("C:\\Users\\b"), Check::Off);

        s.set("C:\\Users\\a\\AppData", false, &ls);
        assert_eq!(s.skip, ["C:\\Users\\a\\AppData"]);
        assert_eq!(s.check("C:\\Users\\a"), Check::Partial);
        assert_eq!(s.check("C:\\Users\\a\\AppData\\Local"), Check::Off);
        assert_eq!(s.rules_for("C:\\Users\\a"), ["/AppData"]);

        // Ticking a parent takes the whole parent, skips and all.
        s.set("C:\\Users", true, &ls);
        assert_eq!(s.sources, ["C:\\Users"]);
        assert!(s.skip.is_empty());

        // Unticking a source removes it.
        s.set("C:\\Users", false, &ls);
        assert_eq!(s, Selection::default());
    }

    #[test]
    fn tick_inside_an_unticked_folder() {
        let ls = disk();
        let mut s = Selection::new(&["C:\\".into()], &["C:\\Users".into()]);
        s.set("C:\\Users\\a\\AppData\\Roaming", true, &ls);
        assert_eq!(
            s.skip,
            [
                "C:\\Users\\a\\AppData\\Local",
                "C:\\Users\\a\\Docs",
                "C:\\Users\\a\\notes.txt",
                "C:\\Users\\b",
                "C:\\Users\\Public",
            ]
        );
        assert_eq!(s.check("C:\\Users\\a\\AppData\\Roaming"), Check::On);
        assert_eq!(s.check("C:\\Users\\a"), Check::Partial);
        assert_eq!(s.check("C:\\Users\\b"), Check::Off);
        assert_eq!(s.check("C:\\Windows"), Check::On);
        assert_eq!(s.rules_for("C:\\")[0], "/Users/a/AppData/Local");

        // Ticking a skipped path itself just removes it.
        s.set("C:\\Users\\b", true, &ls);
        assert!(!s.skip.iter().any(|k| k == "C:\\Users\\b"));
        // Unticking a folder folds the skips below it into one.
        s.set("C:\\Users", false, &ls);
        assert_eq!(s.skip, ["C:\\Users"]);
    }

    #[test]
    fn tick_a_file_outside_every_source() {
        let ls = disk();
        let mut s = Selection::default();
        s.tick_file("C:\\Users\\a\\notes.txt", &ls);
        assert_eq!(s.sources, ["C:\\Users\\a"]);
        assert_eq!(s.skip, ["C:\\Users\\a\\AppData", "C:\\Users\\a\\Docs"]);
        assert_eq!(s.check("C:\\Users\\a\\notes.txt"), Check::On);
        assert_eq!(s.check("C:\\Users\\a"), Check::Partial);

        // Inside a source it is an ordinary tick.
        s.tick_file("C:\\Users\\a\\notes.txt", &ls);
        assert_eq!(s.sources, ["C:\\Users\\a"]);

        // What was ticked below the folder stays ticked, skips and all.
        let mut s = Selection::new(&["C:\\Users\\a\\AppData".into()], &["C:\\Users\\a\\AppData\\Local".into()]);
        s.tick_file("C:\\Users\\a\\notes.txt", &ls);
        assert_eq!(s.sources, ["C:\\Users\\a"]);
        assert_eq!(s.skip, ["C:\\Users\\a\\AppData\\Local", "C:\\Users\\a\\Docs"]);
        assert_eq!(s.check("C:\\Users\\a\\AppData\\Roaming"), Check::On);
    }

    #[test]
    fn mostly_left_out_folds_into_what_is_kept() {
        let ls = disk();
        // Tick the folder, untick all but one file: the file is the source.
        let mut s = Selection::default();
        s.set("C:\\Users\\a", true, &ls);
        s.set("C:\\Users\\a\\Docs", false, &ls);
        s.fold(&ls);
        assert_eq!(s.sources, ["C:\\Users\\a"], "one of three left out: stays");
        s.set("C:\\Users\\a\\AppData", false, &ls);
        s.fold(&ls);
        assert_eq!(s.sources, ["C:\\Users\\a\\notes.txt"]);
        assert!(s.skip.is_empty());
        assert_eq!(s.check("C:\\Users\\a"), Check::Partial);
        assert_eq!(s.check("C:\\Users\\a\\notes.txt"), Check::On);

        // Down the tree, keeping deeper exclusions with what they belong to.
        let mut s = Selection::new(
            &["C:\\Users".into()],
            &["C:\\Users\\b".into(), "C:\\Users\\Public".into(), "C:\\Users\\a\\Docs".into(), "C:\\Users\\a\\AppData\\Local".into()],
        );
        s.fold(&ls);
        assert_eq!(s.sources, ["C:\\Users\\a"]);
        assert_eq!(s.skip, ["C:\\Users\\a\\AppData\\Local", "C:\\Users\\a\\Docs"]);
        s.set("C:\\Users\\a\\notes.txt", false, &ls);
        s.fold(&ls);
        // AppData keeps one of two: no fewer kept than left out, so it stays.
        assert_eq!(s.sources, ["C:\\Users\\a\\AppData"]);
        assert_eq!(s.skip, ["C:\\Users\\a\\AppData\\Local"]);

        // An exclusion the listing doesn't show (gone, or unreadable): left alone.
        let mut s = Selection::new(&["C:\\Users\\a".into()], &["C:\\Users\\a\\Docs".into(), "C:\\Users\\a\\Old".into()]);
        s.fold(&ls);
        assert_eq!(s.sources, ["C:\\Users\\a"]);
    }

    #[test]
    fn untick_a_parent_of_sources() {
        let ls = disk();
        let mut s = Selection::new(&["C:\\Users\\a".into(), "C:\\Users\\b".into()], &[]);
        s.set("C:\\Users\\a\\Docs", false, &ls);
        s.set("C:\\Users", false, &ls);
        assert_eq!(s, Selection::default());
    }
}
