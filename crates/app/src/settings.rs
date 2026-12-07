//! App-wide settings (not about any one job): `settings.json` next to the
//! job file.

use std::fs;
use std::path::PathBuf;

use btu_jobs::Store;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Start the window as administrator (asking Windows first), so backups
    /// can use shadow copies.
    pub always_admin: bool,
    /// Where the window was when it was last closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowPlace>,
    /// Read every restore back afterwards and check it against the backup.
    pub verify_restore: bool,
    /// The Cleanup tab's options.
    pub clean: CleanPrefs,
    /// Folders pinned to the sidebar, after the standard ones.
    pub pins: Vec<String>,
    /// How folder views are sorted and what they show.
    pub explorer: ExplorerPrefs,
    /// The tabs and panes open when the window was last closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
    /// Light colours instead of dark.
    pub light: bool,
}

/// Open tabs, to reopen them next time.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(default)]
pub struct Session {
    pub tabs: Vec<SavedTab>,
    /// The tab in front.
    pub current: usize,
}

/// One tab: its panes' places (a folder path, or `page:<name>`).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(default)]
pub struct SavedTab {
    pub panes: Vec<String>,
    pub active: usize,
    /// How much of the width the left pane takes.
    pub split: f32,
}

/// Which column folder views are sorted by.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum SortCol {
    #[default]
    Name,
    Modified,
    Type,
    Size,
}

/// How every folder view is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ExplorerPrefs {
    pub sort: SortCol,
    pub ascending: bool,
    pub show_hidden: bool,
    /// Rows as tight as File Explorer's (Compact) instead of Comfortable.
    pub compact: bool,
    /// Sidebar folders expand on a double click instead of a single one.
    pub tree_double_click: bool,
    /// Column widths: Name (0 fills the space left), Date modified, Type, Size.
    pub col_w: [u16; 4],
}

impl ExplorerPrefs {
    pub const COL_W: [u16; 4] = [0, 150, 170, 96];
}

impl Default for ExplorerPrefs {
    fn default() -> ExplorerPrefs {
        ExplorerPrefs {
            sort: SortCol::Name,
            ascending: true,
            show_hidden: false,
            compact: false,
            tree_double_click: false,
            col_w: ExplorerPrefs::COL_W,
        }
    }
}

impl ExplorerPrefs {
    /// Height of a file row in folder views.
    pub fn row_height(&self) -> f32 {
        if self.compact { 22.0 } else { 30.0 }
    }

    /// Height of a sidebar row.
    pub fn side_row_height(&self) -> f32 {
        if self.compact { 24.0 } else { 30.0 }
    }
}

/// What the Cleanup tab looks at, kept between runs.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(default)]
pub struct CleanPrefs {
    /// Drives turned off (so a new drive starts turned on).
    pub drives_off: Vec<char>,
    /// Per kind of junk: leave files younger than this many hours.
    pub min_age: std::collections::BTreeMap<String, u64>,
    /// Leave files smaller than this many bytes.
    pub min_size: u64,
    /// File name patterns never to delete.
    pub skip: Vec<String>,
    /// Kinds of junk ticked (true) or not (false) by hand. Without a
    /// choice every kind is ticked after a look but the recycle bin.
    pub ticks: std::collections::BTreeMap<String, bool>,
    /// File types (ids of `btu_clean::FILE_TYPES`) not looked for, so a new
    /// type starts turned on.
    pub types_off: Vec<String>,
    /// More file name patterns to look for everywhere (`*.xyz`).
    pub types_extra: Vec<String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            always_admin: false,
            window: None,
            verify_restore: true,
            clean: CleanPrefs::default(),
            pins: Vec::new(),
            explorer: ExplorerPrefs::default(),
            session: None,
            light: false,
        }
    }
}

/// The window's normal (not maximized) place on screen, in physical
/// pixels, and whether it was maximized.
#[derive(Debug, Default, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct WindowPlace {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

pub fn path(store: &Store) -> PathBuf {
    store.dir().join("settings.json")
}

impl Settings {
    /// The saved settings; defaults if the file is missing or unreadable.
    pub fn load(store: &Store) -> Settings {
        fs::read(path(store))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    /// Save (write a temporary file, then rename it over the old one).
    pub fn save(&self, store: &Store) -> Result<(), String> {
        let p = path(store);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let json = serde_json::to_vec_pretty(self).expect("serializes");
        let tmp = p.with_extension("tmp");
        fs::write(&tmp, json).map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> (PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("btu-settings-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (dir.clone(), Store::new(Some(dir.join("config.json"))))
    }

    #[test]
    fn round_trip() {
        let (dir, st) = store("rt");
        assert_eq!(Settings::load(&st), Settings::default());
        let s = Settings {
            always_admin: true,
            window: Some(WindowPlace { x: 10, y: 20, width: 1600, height: 900, maximized: true }),
            verify_restore: false,
            clean: CleanPrefs {
                drives_off: vec!['D'],
                min_size: 4096,
                skip: vec!["*.iso".into()],
                ..CleanPrefs::default()
            },
            pins: vec!["D:\\Projects".into()],
            session: Some(Session {
                tabs: vec![SavedTab { panes: vec!["page:home".into(), "C:\\Users".into()], active: 1, split: 0.4 }],
                current: 0,
            }),
            ..Settings::default()
        };
        s.save(&st).unwrap();
        assert_eq!(Settings::load(&st), s);
        assert!(dir.join("settings.json").exists());
        Settings::default().save(&st).unwrap();
        assert!(!Settings::load(&st).always_admin);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_or_partial_file_gives_defaults() {
        let (dir, st) = store("bad");
        fs::create_dir_all(&dir).unwrap();
        fs::write(path(&st), b"not json").unwrap();
        assert_eq!(Settings::load(&st), Settings::default());
        fs::write(path(&st), br#"{"always_admin": true, "later_setting": 3}"#).unwrap();
        assert!(Settings::load(&st).always_admin);
        assert!(Settings::load(&st).verify_restore, "on unless turned off");
        fs::write(path(&st), b"{}").unwrap();
        assert!(!Settings::load(&st).always_admin);
        let _ = fs::remove_dir_all(&dir);
    }
}
