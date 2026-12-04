//! Ignore rules: which files and folders a backup leaves out.
//!
//! One rule per line (or per `--exclude`), case-insensitive, `/` or `\`:
//!
//! ```text
//! node_modules/      a folder with this name, anywhere
//! *.tmp              files (or folders) whose name matches, anywhere
//! Downloads/*.iso    a pattern with a slash is matched against the whole
//!                    path relative to the backup source
//! **/cache/**        `**` matches any number of folders
//! /build             a leading slash anchors to the source root
//! !keep.tmp          a leading `!` re-includes something an earlier rule excluded
//! # comment          blank lines and lines starting with # are ignored
//! ```
//!
//! A size limit and a list of file types (extensions) can be set separately:
//! files larger than the limit, or of one of the types, are skipped.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Rule {
    /// The rule as written, for display and for the snapshot record.
    text: String,
    /// Lowercased, `/`-separated pattern split into path segments.
    segments: Vec<String>,
    /// Match against the whole relative path (else: against any name).
    anchored: bool,
    dir_only: bool,
    negate: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ignore {
    rules: Vec<Rule>,
    /// Files larger than this many bytes are skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<u64>,
    /// Files with these extensions (lowercase, without the dot) are skipped.
    /// Unlike a `*.iso` rule, a folder called `x.iso` is not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<String>,
}

impl Ignore {
    pub const fn new() -> Self {
        Ignore { rules: Vec::new(), max_size: None, types: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.max_size.is_none() && self.types.is_empty()
    }

    /// Skip files of this type: `iso`, `.iso` or `*.iso`.
    pub fn add_type(&mut self, ext: &str) -> Result<()> {
        let e = ext.trim().trim_start_matches('*').trim_start_matches('.');
        if e.is_empty() || e.contains(['/', '\\', '*', '?']) {
            return Err(Error::Invalid(format!("'{ext}' is not a file type")));
        }
        let e = e.to_lowercase();
        if !self.types.contains(&e) {
            self.types.push(e);
        }
        Ok(())
    }

    /// The rules as written.
    pub fn patterns(&self) -> impl Iterator<Item = &str> {
        self.rules.iter().map(|r| r.text.as_str())
    }

    /// Add one rule. Blank lines and `#` comments are accepted and ignored.
    pub fn add(&mut self, line: &str) -> Result<()> {
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            return Ok(());
        }
        let mut p = text.replace('\\', "/").to_lowercase();
        let negate = p.starts_with('!');
        if negate {
            p.remove(0);
        }
        let dir_only = p.ends_with('/');
        let p = p.trim_end_matches('/');
        let anchored = p.contains('/');
        let p = p.trim_start_matches('/');
        if p.is_empty() {
            return Err(Error::Invalid(format!(
                "ignore rule '{text}' matches nothing"
            )));
        }
        let segments: Vec<String> = p.split('/').map(str::to_owned).collect();
        if segments.iter().any(|s| s.is_empty()) {
            return Err(Error::Invalid(format!(
                "ignore rule '{text}' has an empty folder name"
            )));
        }
        self.rules.push(Rule {
            text: text.to_string(),
            segments,
            anchored,
            dir_only,
            negate,
        });
        Ok(())
    }

    /// Take only `names` from the top of the source (files picked one by
    /// one in a folder), ahead of every other rule, which can still leave
    /// them out. Names are taken literally, not as patterns.
    pub fn only(&mut self, names: &[String]) {
        let mut rules = vec![Rule {
            text: "/*".into(),
            segments: vec!["*".into()],
            anchored: true,
            dir_only: false,
            negate: false,
        }];
        for n in names {
            let n = n.replace('\\', "/");
            let n = n.trim_matches('/');
            if n.is_empty() || n.contains('/') {
                continue;
            }
            rules.push(Rule {
                text: format!("!/{n}"),
                segments: vec![n.to_lowercase()],
                anchored: true,
                dir_only: false,
                negate: true,
            });
        }
        rules.append(&mut self.rules);
        self.rules = rules;
    }

    /// The names set by [`Ignore::only`] (lowercase), if it was used.
    pub fn only_names(&self) -> Vec<&str> {
        match self.rules.first() {
            Some(r) if r.text == "/*" && !r.negate => self.rules[1..]
                .iter()
                .take_while(|r| r.negate && r.anchored && r.segments.len() == 1 && r.text.starts_with("!/"))
                .map(|r| r.segments[0].as_str())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Add every rule in a text (the contents of an ignore file).
    pub fn add_lines(&mut self, text: &str) -> Result<()> {
        for line in text.lines() {
            self.add(line)?;
        }
        Ok(())
    }

    /// Should `rel` (`/`-separated, relative to the backup source) be left out?
    /// Folders that are left out are not descended into.
    pub fn excluded(&self, rel: &str, is_dir: bool, size: u64) -> bool {
        let lower = rel.to_lowercase();
        let path: Vec<&str> = lower.split('/').collect();
        let mut out = false;
        for r in &self.rules {
            if r.negate != out {
                // Only rules that could change the current answer matter.
                continue;
            }
            if r.dir_only && !is_dir {
                continue;
            }
            let hit = if r.anchored {
                match_segments(&r.segments, &path)
            } else {
                path.last().is_some_and(|name| glob(&r.segments[0], name))
            };
            if hit {
                out = !r.negate;
            }
        }
        if !out
            && !is_dir
            && let Some(max) = self.max_size
        {
            out = size > max;
        }
        if !out
            && !is_dir
            && let Some(name) = path.last()
        {
            out = self.types.iter().any(|t| {
                name.len() > t.len() + 1
                    && name.ends_with(t.as_str())
                    && name.as_bytes()[name.len() - t.len() - 1] == b'.'
            });
        }
        out
    }
}

/// Match path segments against pattern segments, where a `**` segment
/// matches zero or more path segments.
fn match_segments(pat: &[String], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((p, rest)) if p == "**" => (0..=path.len()).any(|i| match_segments(rest, &path[i..])),
        Some((p, rest)) => match path.split_first() {
            Some((name, tail)) => glob(p, name) && match_segments(rest, tail),
            None => false,
        },
    }
}

/// `*` (any run of characters) and `?` (one character) within one name.
fn glob(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Parse a size like `500M`, `4GiB`, `1.5 GB` or `12345` (bytes).
/// K/M/G/T are binary (1024-based), with or without `B`/`iB`.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return None,
    };
    (num >= 0.0).then_some((num * mult as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ig(rules: &[&str]) -> Ignore {
        let mut i = Ignore::new();
        for r in rules {
            i.add(r).unwrap();
        }
        i
    }

    #[test]
    fn globs() {
        assert!(glob("*.tmp", "a.tmp"));
        assert!(glob("*.tmp", ".tmp"));
        assert!(!glob("*.tmp", "a.tmpx"));
        assert!(glob("a?c", "abc"));
        assert!(glob("*a*b*", "xxaYYbZZ"));
        assert!(!glob("*a*b", "xxaYYbZZ"));
        assert!(glob("*", ""));
    }

    #[test]
    fn names_anywhere() {
        let i = ig(&["*.TMP", "node_modules/", "thumbs.db"]);
        assert!(i.excluded("a/b/x.tmp", false, 0));
        assert!(i.excluded("X.Tmp", false, 0));
        assert!(i.excluded("proj/node_modules", true, 0));
        assert!(!i.excluded("proj/node_modules", false, 0), "dir-only rule");
        assert!(i.excluded("pics/Thumbs.db", false, 0));
        assert!(!i.excluded("pics/thumbs.dbx", false, 0));
    }

    #[test]
    fn anchored_and_double_star() {
        let i = ig(&["/build", "Downloads\\*.iso", "**/cache/**"]);
        assert!(i.excluded("build", true, 0));
        assert!(!i.excluded("src/build", true, 0));
        assert!(i.excluded("downloads/win.iso", false, 0));
        assert!(!i.excluded("x/downloads/win.iso", false, 0));
        assert!(i.excluded("a/cache/b/c", false, 0));
        assert!(i.excluded("cache/z", false, 0));
    }

    #[test]
    fn negation_and_size() {
        let mut i = ig(&["*.log", "!keep.log"]);
        assert!(i.excluded("a.log", false, 0));
        assert!(!i.excluded("dir/keep.log", false, 0));
        i.max_size = Some(100);
        assert!(i.excluded("big.bin", false, 101));
        assert!(!i.excluded("big.bin", false, 100));
        assert!(!i.excluded("bigdir", true, 1000));
        assert!(i.add("/").is_err());
        assert!(i.add("# comment").is_ok());
        assert_eq!(i.patterns().count(), 2);
    }

    #[test]
    fn only_some_names() {
        let mut i = ig(&["*.tmp", "keep/sub"]);
        i.only(&["Notes.md".into(), "keep".into(), "x.tmp".into()]);
        assert!(!i.excluded("notes.md", false, 0));
        assert!(!i.excluded("keep", true, 0));
        assert!(!i.excluded("keep/a.txt", false, 0), "below a picked name: kept");
        assert!(i.excluded("keep/sub", true, 0), "other rules still apply");
        assert!(i.excluded("x.tmp", false, 0), "other rules still apply");
        assert!(i.excluded("other.md", false, 0));
        assert!(i.excluded("otherdir", true, 0));
        assert_eq!(i.only_names(), ["notes.md", "keep", "x.tmp"]);
        assert!(ig(&["/*", "*.tmp"]).only_names().is_empty());
        assert!(ig(&["*.tmp"]).only_names().is_empty());
    }

    #[test]
    fn file_types() {
        let mut i = Ignore::new();
        i.add_type("ISO").unwrap();
        i.add_type("*.tmp").unwrap();
        i.add_type(".iso").unwrap();
        assert_eq!(i.types, ["iso", "tmp"]);
        assert!(i.excluded("a/Win.ISO", false, 0));
        assert!(i.excluded("x.tmp", false, 0));
        assert!(!i.excluded("a/disk.iso", true, 0), "folders are kept");
        assert!(!i.excluded(".iso", false, 0), "a name that is only the extension");
        assert!(!i.excluded("a/isox", false, 0));
        assert!(!i.excluded("a/xiso", false, 0));
        assert!(i.add_type(".").is_err());
        assert!(i.add_type("a/b").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("123"), Some(123));
        assert_eq!(parse_size("4GiB"), Some(4 << 30));
        assert_eq!(parse_size("1.5 g"), Some(3 << 29));
        assert_eq!(parse_size("500M"), Some(500 << 20));
        assert_eq!(parse_size("x"), None);
        assert_eq!(parse_size("5 parsecs"), None);
    }
}
