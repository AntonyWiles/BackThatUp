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
    /// Win+E opens BTU instead of File Explorer (see `winkey.rs`).
    pub win_e: bool,
    /// Where a tab opened by Win+E (`btu open`) goes.
    pub win_e_tab: NewTabPlace,
    /// Where the window was when it was last closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowPlace>,
    /// Read every restore back afterwards and check it against the backup.
    pub verify_restore: bool,
    /// The Cleanup tab's options.
    pub clean: CleanPrefs,
    /// Folders pinned to the sidebar, in order. The standard folders are
    /// put here once ([`Settings::pins_set`]); after that every pin is the
    /// user's to keep or remove.
    pub pins: Vec<String>,
    /// The standard folders have been pinned (once, on the first run).
    pub pins_set: bool,
    /// How folder views are sorted and what they show.
    pub explorer: ExplorerPrefs,
    /// The tabs and panes open when the window was last closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
    /// Light colours instead of dark.
    pub light: bool,
    /// Folders shown differently from the default view (`explorer`), by
    /// [`folder_key`].
    pub folders: std::collections::BTreeMap<String, FolderView>,
    /// The sidebar's width, the panes' split and the sidebar tree.
    pub layout: Layout,
    /// What the Home page's history records, and for how long.
    pub history: crate::history::Prefs,
    /// Colours of the drive-letter badges on pinned folders, by drive
    /// letter (`C`); a drive without one gets [`default_drive_color`].
    pub drive_colors: std::collections::BTreeMap<String, [u8; 3]>,
    /// Tabs showing a folder name its drive too: "Documents (C:)".
    pub tab_drive: bool,
    /// Saved sets of tabs, to open again later.
    pub snapshots: Vec<TabSnapshot>,
    /// The sidebar's sections, in order, and whether each is shown (see
    /// [`Settings::sidebar_items`]).
    pub sidebar: Vec<SideItem>,
    /// The toolbar's buttons, in order, and whether each is shown (see
    /// [`Settings::toolbar_items`]).
    pub toolbar: Vec<ToolItem>,
}

/// A button on the toolbar, right of the snapshot button.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolButton {
    Home,
    Backups,
    Jobs,
    Commander,
    Map,
    Cleanup,
    CollapseAll,
}

impl ToolButton {
    /// Every button, in the order they start in.
    pub const ALL: [ToolButton; 7] =
        [ToolButton::Home, ToolButton::Backups, ToolButton::Jobs, ToolButton::Commander, ToolButton::Map, ToolButton::Cleanup, ToolButton::CollapseAll];

    pub fn title(self) -> &'static str {
        match self {
            ToolButton::Home => "Home",
            ToolButton::Backups => "Backups",
            ToolButton::Jobs => "Jobs",
            ToolButton::Commander => "Backup commander",
            ToolButton::Map => "PC map",
            ToolButton::Cleanup => "Cleanup",
            ToolButton::CollapseAll => "Collapse all",
        }
    }
}

/// A toolbar button and whether it is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ToolItem {
    pub button: ToolButton,
    pub shown: bool,
}

/// A section of the sidebar.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideSection {
    Home,
    Pinned,
    Drives,
    Tags,
    Backup,
    Tools,
}

impl SideSection {
    /// Every section, in the order they start in.
    pub const ALL: [SideSection; 6] = [SideSection::Home, SideSection::Pinned, SideSection::Drives, SideSection::Tags, SideSection::Backup, SideSection::Tools];

    pub fn title(self) -> &'static str {
        match self {
            SideSection::Home => "Home",
            SideSection::Pinned => "Pinned",
            SideSection::Drives => "Drives",
            SideSection::Tags => "Tags",
            SideSection::Backup => "Backup",
            SideSection::Tools => "Tools",
        }
    }

    /// Its name in [`Layout::closed`] when folded away.
    pub fn key(self) -> &'static str {
        match self {
            SideSection::Home => "home",
            SideSection::Pinned => "pinned",
            SideSection::Drives => "drives",
            SideSection::Tags => "tags",
            SideSection::Backup => "backup",
            SideSection::Tools => "tools",
        }
    }
}

/// A sidebar section and whether it is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SideItem {
    pub section: SideSection,
    pub shown: bool,
}

/// A named set of tabs and their panes, saved to open again.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(default)]
pub struct TabSnapshot {
    pub name: String,
    /// When it was saved (Unix seconds).
    pub saved: u64,
    pub session: Session,
}

/// A drive letter's badge colour when none was picked: one of a set of
/// colours that tell drives apart, by letter.
pub fn default_drive_color(letter: char) -> [u8; 3] {
    const PALETTE: [[u8; 3]; 8] = [
        [59, 130, 246],
        [16, 185, 129],
        [245, 158, 11],
        [239, 68, 68],
        [168, 85, 247],
        [236, 72, 153],
        [20, 184, 166],
        [132, 204, 22],
    ];
    let i = (letter.to_ascii_uppercase() as u32).wrapping_sub('C' as u32) as usize;
    PALETTE[i % PALETTE.len()]
}

impl Settings {
    /// The sidebar's sections in order: as saved, with any section not
    /// saved yet (new in this version) shown, after the one it starts
    /// after.
    pub fn sidebar_items(&self) -> Vec<SideItem> {
        let mut out: Vec<SideItem> = Vec::new();
        for i in &self.sidebar {
            if !out.iter().any(|o| o.section == i.section) {
                out.push(*i);
            }
        }
        for (k, s) in SideSection::ALL.iter().enumerate() {
            if out.iter().any(|o| o.section == *s) {
                continue;
            }
            let at = SideSection::ALL[..k]
                .iter()
                .rev()
                .find_map(|prev| out.iter().position(|o| o.section == *prev))
                .map_or(0, |p| p + 1);
            out.insert(at, SideItem { section: *s, shown: true });
        }
        out
    }

    /// The toolbar's buttons in order: as saved, with any button not saved
    /// yet (new in this version) shown, after the one it starts after.
    pub fn toolbar_items(&self) -> Vec<ToolItem> {
        let mut out: Vec<ToolItem> = Vec::new();
        for i in &self.toolbar {
            if !out.iter().any(|o| o.button == i.button) {
                out.push(*i);
            }
        }
        for (k, b) in ToolButton::ALL.iter().enumerate() {
            if out.iter().any(|o| o.button == *b) {
                continue;
            }
            let at = ToolButton::ALL[..k]
                .iter()
                .rev()
                .find_map(|prev| out.iter().position(|o| o.button == *prev))
                .map_or(0, |p| p + 1);
            out.insert(at, ToolItem { button: *b, shown: true });
        }
        out
    }

    /// The badge colour for drive `letter`.
    pub fn drive_color(&self, letter: char) -> [u8; 3] {
        let l = letter.to_ascii_uppercase();
        self.drive_colors.get(&l.to_string()).copied().unwrap_or_else(|| default_drive_color(l))
    }
}

/// Where a new tab goes in the tab strip.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NewTabPlace {
    /// Just right of the tab in use.
    #[default]
    NextToCurrent,
    /// After all the others.
    End,
}

/// How one folder is shown: its sort, hidden items, layout and columns.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct FolderView {
    pub sort: SortCol,
    pub ascending: bool,
    pub show_hidden: bool,
    /// Column widths: Name (0 fills the space left), Date modified, Type, Size.
    pub col_w: [u16; 4],
    /// Width of the Date created column.
    pub created_w: u16,
    /// Widths of the Tags, Drive and Path columns.
    pub extra_w: [u16; 3],
    /// The columns shown besides Name ([`cols`] bits).
    pub cols: u8,
    /// Details, list, tiles or icons.
    pub mode: ViewMode,
}

/// The columns a folder view can show besides Name, as bits of
/// [`FolderView::cols`].
pub mod cols {
    pub const MODIFIED: u8 = 1;
    pub const CREATED: u8 = 2;
    pub const TYPE: u8 = 4;
    pub const SIZE: u8 = 8;
    /// The item's tags.
    pub const TAGS: u8 = 16;
    /// The drive it is on.
    pub const DRIVE: u8 = 32;
    /// Its full path.
    pub const PATH: u8 = 64;
    /// As File Explorer starts: everything but Date created.
    pub const DEFAULT: u8 = MODIFIED | TYPE | SIZE;
}

/// How a folder view lays out its items, smallest first (Ctrl+wheel steps
/// through them).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    #[default]
    Details,
    List,
    Tiles,
    MediumIcons,
    LargeIcons,
    ExtraLargeIcons,
}

impl ViewMode {
    pub const ALL: [ViewMode; 6] = [
        ViewMode::Details,
        ViewMode::List,
        ViewMode::Tiles,
        ViewMode::MediumIcons,
        ViewMode::LargeIcons,
        ViewMode::ExtraLargeIcons,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ViewMode::Details => "Details",
            ViewMode::List => "List",
            ViewMode::Tiles => "Tiles",
            ViewMode::MediumIcons => "Medium icons",
            ViewMode::LargeIcons => "Large icons",
            ViewMode::ExtraLargeIcons => "Extra large icons",
        }
    }

    /// The next layout up (`bigger`) or down, stopping at the ends.
    pub fn step(self, bigger: bool) -> ViewMode {
        let i = ViewMode::ALL.iter().position(|m| *m == self).unwrap_or(0);
        let j = if bigger { (i + 1).min(ViewMode::ALL.len() - 1) } else { i.saturating_sub(1) };
        ViewMode::ALL[j]
    }
}

impl Default for FolderView {
    fn default() -> FolderView {
        ExplorerPrefs::default().view()
    }
}

/// Where things sit in the window, kept between runs.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Layout {
    /// The sidebar's width; 0 for the starting width.
    pub sidebar_w: f32,
    /// How much of the width the left pane takes in a newly split tab.
    pub split: f32,
    /// Sidebar folders opened (as shown, not lowercased).
    pub tree_open: Vec<String>,
    /// Sidebar sections folded away (`pinned`, `drives`, `backup`, `tools`),
    /// and Home's (`home_quick`, `home_drives`).
    pub closed: Vec<String>,
}

impl Default for Layout {
    fn default() -> Layout {
        Layout { sidebar_w: 0.0, split: 0.5, tree_open: Vec::new(), closed: Vec::new() }
    }
}

impl Layout {
    pub const SIDEBAR_W: f32 = 240.0;
}

/// How a tag's list of items is named where a folder's path would be:
/// `tag:<id>`.
pub const TAG_VIEW: &str = "tag:";

/// A folder's key in [`Settings::folders`]: lowercased, without a trailing
/// backslash but for a drive's (`c:` alone is another place).
pub fn folder_key(dir: &str) -> String {
    let t = dir.trim_end_matches('\\').to_lowercase();
    if t.len() == 2 && t.ends_with(':') { t + "\\" } else { t }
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
    /// The sidebar root each pane is browsed under ("" for none yet).
    pub roots: Vec<String>,
    /// Pinned to the left of the strip.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// A name given to it (pinned tabs can be renamed); "" for none.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// Which column folder views are sorted by.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum SortCol {
    #[default]
    Name,
    Modified,
    Type,
    Size,
    Created,
    Tags,
    Drive,
    Path,
}

/// When something shown is kept up to date with changes on disk.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Live {
    /// Only when asked (F5).
    Off,
    /// While the window is in front; what changed meanwhile shows when it
    /// comes back to the front.
    Front,
    /// In the background too.
    #[default]
    Always,
}

impl Live {
    /// Whether changes are taken now, with the window `focused` or not.
    pub fn now(self, focused: bool) -> bool {
        match self {
            Live::Off => false,
            Live::Front => focused,
            Live::Always => true,
        }
    }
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
    /// Click a selected item again (not a double click) to rename it.
    pub rename_click: bool,
    /// How long that second click waits before the name opens for
    /// editing, in milliseconds (a double click in that time opens instead).
    pub rename_delay: u16,
    /// A strip of drive buttons above each folder pane.
    pub drive_strip: bool,
    /// Folder lists and the sidebar follow items added, removed and
    /// renamed by other programs.
    pub live_list: Live,
    /// The size and date of files being written are kept current.
    pub live_file_sizes: Live,
    /// Scanned folder sizes are corrected as things change inside them.
    pub live_folder_sizes: Live,
    /// Column widths: Name (0 fills the space left), Date modified, Type, Size.
    pub col_w: [u16; 4],
    /// Width of the Date created column.
    pub created_w: u16,
    /// Widths of the Tags, Drive and Path columns.
    pub extra_w: [u16; 3],
    /// The columns shown besides Name ([`cols`] bits).
    pub cols: u8,
    pub mode: ViewMode,
}

impl ExplorerPrefs {
    pub const COL_W: [u16; 4] = [0, 150, 170, 96];
    pub const CREATED_W: u16 = 150;
    pub const EXTRA_W: [u16; 3] = [180, 70, 360];

    /// The view part (what can differ per folder).
    pub fn view(&self) -> FolderView {
        FolderView {
            sort: self.sort,
            ascending: self.ascending,
            show_hidden: self.show_hidden,
            col_w: self.col_w,
            created_w: self.created_w,
            extra_w: self.extra_w,
            cols: self.cols,
            mode: self.mode,
        }
    }

    pub fn with_view(self, v: FolderView) -> ExplorerPrefs {
        ExplorerPrefs {
            sort: v.sort,
            ascending: v.ascending,
            show_hidden: v.show_hidden,
            col_w: v.col_w,
            created_w: v.created_w,
            extra_w: v.extra_w,
            cols: v.cols,
            mode: v.mode,
            ..self
        }
    }
}

impl Default for ExplorerPrefs {
    fn default() -> ExplorerPrefs {
        ExplorerPrefs {
            sort: SortCol::Name,
            ascending: true,
            show_hidden: false,
            compact: false,
            tree_double_click: false,
            rename_click: true,
            rename_delay: 500,
            drive_strip: true,
            live_list: Live::Always,
            live_file_sizes: Live::Always,
            live_folder_sizes: Live::Always,
            col_w: ExplorerPrefs::COL_W,
            created_w: ExplorerPrefs::CREATED_W,
            extra_w: ExplorerPrefs::EXTRA_W,
            cols: cols::DEFAULT,
            mode: ViewMode::Details,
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
            win_e: false,
            win_e_tab: NewTabPlace::default(),
            window: None,
            verify_restore: true,
            clean: CleanPrefs::default(),
            pins: Vec::new(),
            pins_set: false,
            explorer: ExplorerPrefs::default(),
            session: None,
            light: false,
            folders: Default::default(),
            layout: Layout::default(),
            history: crate::history::Prefs::default(),
            drive_colors: Default::default(),
            tab_drive: false,
            snapshots: Vec::new(),
            sidebar: Vec::new(),
            toolbar: Vec::new(),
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
    /// How `dir` is shown when it has no view of its own: the default
    /// view, and a tag's list (`tag:<id>`) with each item's path too.
    fn base_view(&self, dir: &str) -> FolderView {
        let mut v = self.explorer.view();
        if dir.starts_with(TAG_VIEW) {
            v.cols |= cols::PATH;
        }
        v
    }

    /// How `dir` is shown: its own view, else the default one.
    pub fn prefs_for(&self, dir: &str) -> ExplorerPrefs {
        self.explorer.with_view(self.folders.get(&folder_key(dir)).copied().unwrap_or_else(|| self.base_view(dir)))
    }

    /// Show `dir` this way from now on. A view like the default one is not
    /// kept, so the folder follows the default when that changes.
    pub fn set_view(&mut self, dir: &str, v: FolderView) {
        if dir.is_empty() {
            return;
        }
        if v == self.base_view(dir) {
            self.folders.remove(&folder_key(dir));
        } else {
            self.folders.insert(folder_key(dir), v);
        }
    }

    /// Make `dir`'s view the default for every folder without its own.
    pub fn make_default(&mut self, dir: &str) {
        let v = self.prefs_for(dir).view();
        self.explorer = self.explorer.with_view(v);
        // Folders now set the same way as the default need no entry.
        self.folders.retain(|_, f| *f != v);
    }

    /// Every folder view and the layout back to how they start. The
    /// options set on the Settings page (compact rows, double click) stay.
    pub fn reset_views(&mut self) {
        self.explorer = self.explorer.with_view(FolderView::default());
        self.folders.clear();
        self.layout = Layout::default();
    }

    /// Pin the standard folders `defaults`, ahead of any pinned already,
    /// the first time only: a pin removed later stays removed. True if the
    /// pins changed.
    pub fn seed_pins(&mut self, defaults: Vec<String>) -> bool {
        if self.pins_set {
            return false;
        }
        self.pins_set = true;
        let mut pins: Vec<String> = defaults.into_iter().filter(|d| !self.pins.iter().any(|p| p.eq_ignore_ascii_case(d))).collect();
        pins.append(&mut self.pins);
        self.pins = pins;
        true
    }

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
            win_e: true,
            win_e_tab: NewTabPlace::End,
            window: Some(WindowPlace { x: 10, y: 20, width: 1600, height: 900, maximized: true }),
            verify_restore: false,
            clean: CleanPrefs {
                drives_off: vec!['D'],
                min_size: 4096,
                skip: vec!["*.iso".into()],
                ..CleanPrefs::default()
            },
            pins: vec!["D:\\Projects".into()],
            folders: [(folder_key("D:\\Projects"), FolderView { show_hidden: true, ..FolderView::default() })].into(),
            layout: Layout { sidebar_w: 300.0, split: 0.3, tree_open: vec!["C:\\".into()], closed: vec!["tools".into()] },
            session: Some(Session {
                tabs: vec![SavedTab {
                    panes: vec!["page:home".into(), "C:\\Users".into()],
                    active: 1,
                    split: 0.4,
                    roots: vec![String::new(), "C:\\".into()],
                    pinned: true,
                    name: "Work".into(),
                }],
                current: 0,
            }),
            drive_colors: [("D".to_string(), [1, 2, 3])].into(),
            tab_drive: true,
            snapshots: vec![TabSnapshot { name: "Evening".into(), saved: 5, session: Session::default() }],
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
    fn settings_from_before_columns_and_layouts_still_load() {
        let old = r#"{"pins":["D:\\Projects"],"explorer":{"sort":"Size","ascending":false,"col_w":[0,150,170,96]},
            "folders":{"d:\\projects":{"sort":"Name","ascending":true,"show_hidden":true,"col_w":[300,150,170,96]}}}"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.pins, ["D:\\Projects"]);
        assert_eq!(s.explorer.sort, SortCol::Size);
        assert_eq!(s.explorer.cols, cols::DEFAULT);
        assert_eq!(s.explorer.mode, ViewMode::Details);
        let f = s.folders["d:\\projects"];
        assert_eq!((f.col_w[0], f.created_w, f.cols, f.mode), (300, ExplorerPrefs::CREATED_W, cols::DEFAULT, ViewMode::Details));
    }

    #[test]
    fn layouts_step_and_stop_at_the_ends() {
        assert_eq!(ViewMode::Details.step(false), ViewMode::Details);
        assert_eq!(ViewMode::Details.step(true), ViewMode::List);
        assert_eq!(ViewMode::LargeIcons.step(true), ViewMode::ExtraLargeIcons);
        assert_eq!(ViewMode::ExtraLargeIcons.step(true), ViewMode::ExtraLargeIcons);
    }

    #[test]
    fn drive_colours_default_by_letter() {
        let mut s = Settings::default();
        assert_eq!(s.drive_color('c'), default_drive_color('C'));
        assert_ne!(s.drive_color('C'), s.drive_color('D'));
        s.drive_colors.insert("E".into(), [9, 9, 9]);
        assert_eq!(s.drive_color('e'), [9, 9, 9]);
    }

    #[test]
    fn folder_views() {
        let mut s = Settings::default();
        let d = r"C:\Users\me\Documents";
        assert_eq!(s.prefs_for(d), s.explorer);
        let by_size = FolderView { sort: SortCol::Size, ascending: false, ..FolderView::default() };
        s.set_view(d, by_size);
        assert_eq!(s.prefs_for(r"c:\users\me\documents\").view(), by_size);
        assert_eq!(s.prefs_for(r"C:\Users").view(), FolderView::default());
        // The same as the default: nothing kept.
        s.set_view(r"C:\Users", FolderView::default());
        assert_eq!(s.folders.len(), 1);
        // Made the default: every folder shows it, and no entry is needed.
        s.make_default(d);
        assert!(s.folders.is_empty());
        assert_eq!(s.prefs_for(r"D:\").view(), by_size);
        s.set_view(r"D:\", FolderView::default());
        assert_eq!(s.folders.len(), 1);
        s.explorer.compact = true;
        s.layout.sidebar_w = 300.0;
        s.reset_views();
        assert!(s.folders.is_empty());
        assert_eq!(s.explorer.view(), FolderView::default());
        assert!(s.explorer.compact, "Settings-page options stay");
        assert_eq!(s.layout, Layout::default());
        assert_eq!(folder_key("C:"), folder_key(r"c:\"));
        assert_eq!(folder_key(r"C:\X\"), "c:\\x");
    }

    #[test]
    fn toolbar_buttons_keep_their_order_and_survive_a_reload() {
        let s = Settings::default();
        let all: Vec<ToolButton> = s.toolbar_items().iter().map(|i| i.button).collect();
        assert_eq!(all, ToolButton::ALL);
        assert!(s.toolbar_items().iter().all(|i| i.shown));
        // Saved reordered, one hidden, one repeated and some missing.
        let saved = r#"{"toolbar":[{"button":"cleanup","shown":true},{"button":"home","shown":false},{"button":"cleanup","shown":false}]}"#;
        let s: Settings = serde_json::from_str(saved).unwrap();
        let items = s.toolbar_items();
        let order: Vec<ToolButton> = items.iter().map(|i| i.button).collect();
        use ToolButton::*;
        assert_eq!(order, [Cleanup, CollapseAll, Home, Backups, Jobs, Commander, Map]);
        assert!(items[0].shown && !items[2].shown && items[1].shown);
        let mut t = s.clone();
        t.toolbar = items.clone();
        let back: Settings = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back.toolbar_items(), items);
    }

    #[test]
    fn sidebar_sections_keep_their_order_and_new_ones_join_in_place() {
        let s = Settings::default();
        let all: Vec<SideSection> = s.sidebar_items().iter().map(|i| i.section).collect();
        assert_eq!(all, SideSection::ALL);
        assert!(s.sidebar_items().iter().all(|i| i.shown));
        // Saved before Tags existed, reordered, one hidden and one repeated.
        let saved = r#"{"sidebar":[{"section":"tools","shown":true},{"section":"home","shown":true},{"section":"pinned","shown":false},
            {"section":"drives","shown":true},{"section":"backup","shown":true},{"section":"tools","shown":false}]}"#;
        let s: Settings = serde_json::from_str(saved).unwrap();
        let items = s.sidebar_items();
        let order: Vec<SideSection> = items.iter().map(|i| i.section).collect();
        use SideSection::*;
        assert_eq!(order, [Tools, Home, Pinned, Drives, Tags, Backup]);
        assert!(!items[2].shown && items[0].shown && items[4].shown);
    }

    #[test]
    fn tag_lists_show_paths_unless_set_otherwise() {
        let mut s = Settings::default();
        let t = "tag:3";
        assert_ne!(s.prefs_for(t).cols & cols::PATH, 0);
        assert_eq!(s.prefs_for(r"C:\x").cols & cols::PATH, 0);
        // Its own view without the path column is kept, and one like the
        // tag default is not.
        let mut v = s.prefs_for(t).view();
        v.cols &= !cols::PATH;
        s.set_view(t, v);
        assert_eq!(s.prefs_for(t).cols & cols::PATH, 0);
        v.cols |= cols::PATH;
        s.set_view(t, v);
        assert!(s.folders.is_empty());
        let old: FolderView = serde_json::from_str(r#"{"cols":3}"#).unwrap();
        assert_eq!(old.extra_w, ExplorerPrefs::EXTRA_W);
    }

    #[test]
    fn standard_pins_come_once() {
        let mut s = Settings { pins: vec![r"D:\Projects".into(), r"C:\Users\me\Music".into()], ..Settings::default() };
        let std = || vec![r"C:\Users\me\Desktop".to_string(), r"C:\Users\me\Music".to_string()];
        assert!(s.seed_pins(std()));
        assert_eq!(s.pins, [r"C:\Users\me\Desktop", r"D:\Projects", r"C:\Users\me\Music"]);
        // Removed by the user: not put back.
        s.pins.retain(|p| !p.ends_with("Desktop"));
        assert!(!s.seed_pins(std()));
        assert_eq!(s.pins, [r"D:\Projects", r"C:\Users\me\Music"]);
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
