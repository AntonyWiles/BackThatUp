//! Disk cleanup: find junk in a fixed list of known locations, show it with
//! sizes, then delete exactly what was shown and nothing else.
//!
//! Safety rules:
//! - Only the locations in [`known_rules`] are ever looked at. A location
//!   that is a junction or symlink, or that is too close to a drive root to
//!   be a junk folder, is refused.
//! - Junctions and symlinks inside a location are never followed.
//! - Deleting works from the preview, not a fresh scan. Each file is opened
//!   exclusively first: if anything else has it open it is left alone
//!   ("in use"). Through that handle its real path is checked to still be
//!   inside the location, and its size and time to be what the preview
//!   showed; otherwise it is left alone too.
//! - Files newer than a rule's minimum age (by creation or modification,
//!   whichever is later) are not offered: a running installer may still
//!   need them.

use std::collections::{HashMap, HashSet};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY, ERROR_FILE_NOT_FOUND,
    ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_NOT_SUPPORTED, ERROR_PATH_NOT_FOUND,
    ERROR_SHARING_VIOLATION, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FileDispositionInfo,
    FileDispositionInfoEx, GetFileInformationByHandle, GetFinalPathNameByHandleW, OPEN_EXISTING,
    SetFileInformationByHandle,
};

/// 100-nanosecond FILETIME ticks per hour.
const TICKS_PER_HOUR: u64 = 36_000_000_000;

/// One place a rule looks: a folder (or several, through `*` components).
#[derive(Debug, Clone)]
pub struct Location {
    /// Folder path. A component that is exactly `*` stands for every
    /// subfolder there (user profiles, browser profiles, recycle bin SIDs).
    pub pattern: PathBuf,
    /// File name patterns to take (`*` and `?`, any case). Empty: every file.
    pub names: Vec<String>,
    /// File name patterns never to take.
    pub skip: Vec<String>,
    /// Also look in subfolders.
    pub recurse: bool,
}

impl Location {
    fn new(pattern: impl Into<PathBuf>) -> Location {
        Location {
            pattern: pattern.into(),
            names: Vec::new(),
            skip: Vec::new(),
            recurse: true,
        }
    }

    fn only(mut self, names: &[&str]) -> Location {
        self.names = names.iter().map(|n| n.to_lowercase()).collect();
        self
    }

    fn flat(mut self) -> Location {
        self.recurse = false;
        self
    }
}

/// A kind of junk, such as temp files or browser caches.
#[derive(Debug, Clone)]
pub struct Rule {
    pub id: String,
    pub name: String,
    pub about: String,
    pub locations: Vec<Location>,
    /// Leave files younger than this alone.
    pub min_age_hours: u64,
    /// Whether file age means anything here (it doesn't in the recycle bin,
    /// where files keep the time they had before they were deleted).
    pub age_applies: bool,
    /// Remove folders left empty (never the location itself).
    pub remove_empty_dirs: bool,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The cleanup rules for this machine. These are the only places cleanup
/// ever deletes from.
pub fn known_rules() -> Vec<Rule> {
    let drive = env_path("SystemDrive").unwrap_or_else(|| PathBuf::from("C:"));
    let drive_root = {
        let mut d = drive.clone().into_os_string();
        d.push("\\");
        PathBuf::from(d)
    };
    let windows = env_path("SystemRoot").unwrap_or_else(|| drive_root.join("Windows"));
    let program_data = env_path("ProgramData").unwrap_or_else(|| drive_root.join("ProgramData"));
    // Every user's AppData\Local, through the folder that holds the profiles.
    let profiles = env_path("USERPROFILE")
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| drive_root.join("Users"));
    let local = profiles.join("*").join("AppData").join("Local");
    let roaming = profiles.join("*").join("AppData").join("Roaming");

    let mut user_temp = vec![Location::new(local.join("Temp"))];
    if let Some(t) = env_path("TEMP") {
        user_temp.push(Location::new(t));
    }

    let mut browser = Vec::new();
    for base in [
        local.join("Google").join("Chrome").join("User Data"),
        local.join("Microsoft").join("Edge").join("User Data"),
        local.join("BraveSoftware").join("Brave-Browser").join("User Data"),
        local.join("Vivaldi").join("User Data"),
    ] {
        for cache in ["Cache", "Code Cache", "GPUCache"] {
            browser.push(Location::new(base.join("*").join(cache)));
        }
    }
    browser.push(Location::new(
        local
            .join("Mozilla")
            .join("Firefox")
            .join("Profiles")
            .join("*")
            .join("cache2"),
    ));
    for opera in ["Opera Stable", "Opera GX Stable"] {
        browser.push(Location::new(local.join("Opera Software").join(opera).join("Cache")));
    }

    let mut apps = Vec::new();
    for app in [
        roaming.join("discord"),
        roaming.join("Slack"),
        roaming.join("Microsoft").join("Teams"),
        roaming.join("Code"),
    ] {
        for cache in ["Cache", "Code Cache", "GPUCache"] {
            apps.push(Location::new(app.join(cache)));
        }
    }
    apps.push(Location::new(roaming.join("Code").join("CachedData")));
    apps.push(Location::new(local.join("Spotify").join("Data")));

    let shaders = vec![
        Location::new(local.join("D3DSCache")),
        Location::new(local.join("NVIDIA").join("DXCache")),
        Location::new(local.join("NVIDIA").join("GLCache")),
        Location::new(local.join("AMD").join("DxCache")),
        Location::new(local.join("AMD").join("DxcCache")),
        Location::new(local.join("AMD").join("GLCache")),
        Location::new(local.join("Intel").join("ShaderCache")),
    ];

    let mut recycle = Vec::new();
    for letter in b'A'..=b'Z' {
        let bin = PathBuf::from(format!("{}:\\$Recycle.Bin", letter as char));
        if bin.is_dir() {
            let mut l = Location::new(bin.join("*"));
            l.skip = vec!["desktop.ini".into()];
            recycle.push(l);
        }
    }

    let wer = |base: &Path| {
        let w = base.join("Microsoft").join("Windows").join("WER");
        [
            Location::new(w.join("ReportArchive")),
            Location::new(w.join("ReportQueue")),
        ]
    };

    let rule = |id: &str, name: &str, about: &str, locations: Vec<Location>, hours: u64| Rule {
        id: id.into(),
        name: name.into(),
        about: about.into(),
        locations,
        min_age_hours: hours,
        age_applies: true,
        remove_empty_dirs: true,
    };

    let mut crash = vec![
        Location::new(local.join("CrashDumps")),
        Location::new(windows.join("Minidump")),
        Location::new(&windows).only(&["memory.dmp"]).flat(),
    ];
    crash.extend(wer(&program_data));
    crash.extend(wer(&local));

    let mut logs = rule(
        "windows-logs",
        "Old Windows logs",
        "Setup and servicing logs in Windows\\Logs older than a week",
        vec![Location::new(windows.join("Logs")).only(&["*.log", "*.etl", "cbspersist_*.cab"])],
        24 * 7,
    );
    logs.remove_empty_dirs = false;

    let mut thumbs = rule(
        "thumbnails",
        "Thumbnail cache",
        "Explorer's picture previews and icon cache; rebuilt as you browse",
        vec![
            Location::new(local.join("Microsoft").join("Windows").join("Explorer"))
                .only(&["thumbcache_*.db", "iconcache_*.db"])
                .flat(),
        ],
        0,
    );
    thumbs.remove_empty_dirs = false;

    let mut bin = rule(
        "recycle-bin",
        "Recycle bin",
        "Files already deleted to the recycle bin, on every drive",
        recycle,
        0,
    );
    bin.age_applies = false;

    vec![
        rule(
            "user-temp",
            "Temporary files (users)",
            "Each user's temp folder (%TEMP%)",
            user_temp,
            24,
        ),
        rule(
            "windows-temp",
            "Temporary files (Windows)",
            "Windows\\Temp",
            vec![Location::new(windows.join("Temp"))],
            24,
        ),
        rule(
            "crash-dumps",
            "Crash dumps and error reports",
            "Memory dumps and Windows Error Reporting files",
            crash,
            0,
        ),
        thumbs,
        rule(
            "browser-cache",
            "Browser caches",
            "Chrome, Edge, Brave and Firefox caches; pages load a little slower once",
            browser,
            0,
        ),
        rule(
            "update-cache",
            "Windows Update downloads",
            "Update files already downloaded; Windows fetches them again if needed",
            vec![Location::new(windows.join("SoftwareDistribution").join("Download"))],
            24,
        ),
        rule(
            "delivery-optimization",
            "Delivery Optimization cache",
            "Update pieces Windows keeps to share with other PCs",
            vec![Location::new(
                windows
                    .join("ServiceProfiles")
                    .join("NetworkService")
                    .join("AppData")
                    .join("Local")
                    .join("Microsoft")
                    .join("Windows")
                    .join("DeliveryOptimization")
                    .join("Cache"),
            )],
            24,
        ),
        rule(
            "shader-cache",
            "Graphics shader caches",
            "DirectX, NVIDIA, AMD and Intel shader caches; games rebuild them, maybe stuttering at first",
            shaders,
            24,
        ),
        rule(
            "app-cache",
            "App caches",
            "Discord, Slack, Teams, VS Code and Spotify caches; filled again as you use them",
            apps,
            0,
        ),
        logs,
        bin,
    ]
}

/// A file (or folder) the preview found.
#[derive(Debug, Clone)]
pub struct Item {
    pub path: PathBuf,
    pub size: u64,
    /// Last-write time as FILETIME ticks, to notice changes before deleting.
    pub mtime: u64,
    /// The later of created and last-written (FILETIME ticks): its age.
    pub stamp: u64,
    /// Index into the group's `roots`.
    pub root: usize,
}

/// What one rule found.
#[derive(Debug, Clone)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub about: String,
    pub min_age_hours: u64,
    /// The folders it looked in, resolved (`\\?\` form).
    pub roots: Vec<PathBuf>,
    pub files: Vec<Item>,
    /// Folders that may be empty once the files are gone.
    pub dirs: Vec<Item>,
    pub bytes: u64,
    /// Files left alone for being too new.
    pub recent: u64,
    pub recent_bytes: u64,
    /// Files left alone by the options (too small, or a name to skip).
    pub filtered: u64,
    pub filtered_bytes: u64,
    /// Folders or entries that couldn't be read.
    pub unreadable: u64,
    /// Locations refused, and why.
    pub refused: Vec<String>,
}

impl Group {
    /// The `n` largest files.
    pub fn largest(&self, n: usize) -> Vec<&Item> {
        let mut v: Vec<&Item> = self.files.iter().collect();
        v.sort_by_key(|i| std::cmp::Reverse(i.size));
        v.truncate(n);
        v
    }
}

#[derive(Debug, Clone, Default)]
pub struct Preview {
    pub groups: Vec<Group>,
    pub cancelled: bool,
}

impl Preview {
    pub fn bytes(&self) -> u64 {
        self.groups.iter().map(|g| g.bytes).sum()
    }

    pub fn files(&self) -> u64 {
        self.groups.iter().map(|g| g.files.len() as u64).sum()
    }
}

/// A path without the `\\?\` prefix, for showing.
pub fn display(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    }
}

/// Case-insensitive `*` / `?` match. `pat` must already be lowercase.
pub fn glob(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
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
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn is_reparse(md: &std::fs::Metadata) -> bool {
    md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Every existing folder `pattern` names, expanding `*` components. Never
/// goes through junctions or symlinks.
fn expand(pattern: &Path) -> Vec<PathBuf> {
    let mut out = vec![PathBuf::new()];
    for c in pattern.components() {
        match c {
            Component::Normal(s) if s == "*" => {
                let mut next = Vec::new();
                for base in &out {
                    let Ok(rd) = std::fs::read_dir(base) else {
                        continue;
                    };
                    for e in rd.flatten() {
                        if let Ok(md) = e.metadata()
                            && md.is_dir()
                            && !is_reparse(&md)
                        {
                            next.push(e.path());
                        }
                    }
                }
                out = next;
            }
            other => {
                for p in &mut out {
                    p.push(other.as_os_str());
                }
            }
        }
    }
    out.retain(|p| p.is_dir());
    out
}

/// Resolve a location folder and check it is safe to clean.
fn check_root(path: &Path, loc: &Location) -> Result<PathBuf, String> {
    let md = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if is_reparse(&md) {
        return Err(format!("{}: is a junction or link, refused", path.display()));
    }
    if !md.is_dir() {
        return Err(format!("{}: not a folder", path.display()));
    }
    let real = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let depth = real
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    // Taking everything, or going into subfolders, needs a real junk folder,
    // never a drive root or a top-level folder like C:\Windows.
    if (loc.names.is_empty() || loc.recurse) && depth < 2 {
        return Err(format!("{}: too close to the drive root, refused", display(&real)));
    }
    Ok(real)
}

fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

/// Is `p` inside `root` (or the same)? Both resolved.
fn inside(p: &Path, root: &Path) -> bool {
    let (p, r) = (key(p), key(root));
    p == r || p.starts_with(&format!("{}\\", r.trim_end_matches('\\')))
}

fn now_ticks() -> u64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 / 100)
        .unwrap_or(0);
    unix + 116_444_736_000_000_000
}

/// Finer control over what a preview takes. The default takes everything
/// the rules allow.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Drive letters to look on (any case). Empty: every drive.
    pub drives: Vec<char>,
    /// Per rule id: leave files younger than this many hours, in place of
    /// the rule's own minimum age. Ignored where age means nothing.
    pub min_age: HashMap<String, u64>,
    /// Leave files smaller than this many bytes.
    pub min_size: u64,
    /// File name patterns (`*`, `?`) never to take, for every rule.
    pub skip: Vec<String>,
}

impl Options {
    fn wants(&self, p: &Path) -> bool {
        self.drives.is_empty()
            || drive_of(p).is_some_and(|d| self.drives.iter().any(|w| w.eq_ignore_ascii_case(&d)))
    }
}

/// The drive letter a path is on (uppercase), if it has one.
pub fn drive_of(p: &Path) -> Option<char> {
    let s = display(p);
    let mut c = s.chars();
    match (c.next(), c.next()) {
        (Some(l), Some(':')) if l.is_ascii_alphabetic() => Some(l.to_ascii_uppercase()),
        _ => None,
    }
}

/// Now, as FILETIME ticks.
pub fn now_filetime() -> u64 {
    now_ticks()
}

/// Find what each rule would delete. `status` gets progress text now and
/// then; `cancel` stops early (the preview is then marked cancelled).
pub fn preview(rules: &[Rule], status: &mut dyn FnMut(String), cancel: &AtomicBool) -> Preview {
    preview_with(rules, &Options::default(), status, cancel)
}

/// [`preview`] with options: which drives, ages, sizes and names.
pub fn preview_with(
    rules: &[Rule],
    opts: &Options,
    status: &mut dyn FnMut(String),
    cancel: &AtomicBool,
) -> Preview {
    let skip: Vec<String> = opts
        .skip
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let now = now_ticks();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Preview::default();
    let mut found = 0u64;
    for rule in rules {
        let mut g = Group {
            id: rule.id.clone(),
            name: rule.name.clone(),
            about: rule.about.clone(),
            min_age_hours: if rule.age_applies {
                opts.min_age.get(&rule.id).copied().unwrap_or(rule.min_age_hours)
            } else {
                0
            },
            roots: Vec::new(),
            files: Vec::new(),
            dirs: Vec::new(),
            bytes: 0,
            recent: 0,
            recent_bytes: 0,
            filtered: 0,
            filtered_bytes: 0,
            unreadable: 0,
            refused: Vec::new(),
        };
        let min_age = g.min_age_hours.saturating_mul(TICKS_PER_HOUR);
        // Resolve the folders first, dropping duplicates and folders that sit
        // inside another of this rule's folders.
        let mut roots: Vec<(PathBuf, &Location)> = Vec::new();
        for loc in &rule.locations {
            // Other drives are never touched, not even listed.
            if !opts.wants(&loc.pattern) {
                continue;
            }
            for p in expand(&loc.pattern) {
                match check_root(&p, loc) {
                    Ok(real) if !opts.wants(&real) => {}
                    Ok(real) => {
                        if !roots.iter().any(|(r, l)| {
                            key(r) == key(&real) || (l.recurse && inside(&real, r))
                        }) {
                            roots.retain(|(r, _)| !(loc.recurse && inside(r, &real)));
                            roots.push((real, loc));
                        }
                    }
                    Err(e) => g.refused.push(e),
                }
            }
        }
        for (ri, (root, loc)) in roots.iter().enumerate() {
            g.roots.push(root.clone());
            let mut stack = vec![root.clone()];
            while let Some(dir) = stack.pop() {
                if cancel.load(Ordering::Relaxed) {
                    out.cancelled = true;
                    break;
                }
                let Ok(rd) = std::fs::read_dir(&dir) else {
                    g.unreadable += 1;
                    continue;
                };
                for e in rd {
                    let Ok(e) = e else {
                        g.unreadable += 1;
                        continue;
                    };
                    let Ok(md) = e.metadata() else {
                        g.unreadable += 1;
                        continue;
                    };
                    if is_reparse(&md) {
                        continue;
                    }
                    let path = e.path();
                    let stamp = md.creation_time().max(md.last_write_time());
                    let old = now.saturating_sub(stamp) >= min_age;
                    if md.is_dir() {
                        if loc.recurse {
                            if rule.remove_empty_dirs && old {
                                g.dirs.push(Item {
                                    path: path.clone(),
                                    size: 0,
                                    mtime: md.last_write_time(),
                                    stamp,
                                    root: ri,
                                });
                            }
                            stack.push(path);
                        }
                        continue;
                    }
                    let name = e.file_name().to_string_lossy().to_lowercase();
                    if !loc.names.is_empty() && !loc.names.iter().any(|p| glob(p, &name)) {
                        continue;
                    }
                    if loc.skip.iter().any(|p| glob(p, &name)) {
                        continue;
                    }
                    if !seen.insert(key(&path)) {
                        continue;
                    }
                    if !old {
                        g.recent += 1;
                        g.recent_bytes += md.len();
                        continue;
                    }
                    if md.len() < opts.min_size || skip.iter().any(|p| glob(p, &name)) {
                        g.filtered += 1;
                        g.filtered_bytes += md.len();
                        continue;
                    }
                    g.bytes += md.len();
                    g.files.push(Item {
                        path,
                        size: md.len(),
                        mtime: md.last_write_time(),
                        stamp,
                        root: ri,
                    });
                    found += 1;
                    if found.is_multiple_of(500) {
                        status(format!("{}: {found} files", rule.name));
                    }
                }
            }
        }
        out.groups.push(g);
        if out.cancelled {
            break;
        }
    }
    out
}

/// What happened to one file or folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Deleted,
    InUse,
    Changed,
    Denied,
    Gone,
    Outside,
    NotEmpty,
    Failed(u32),
}

impl Outcome {
    /// A few words for showing.
    pub fn label(self) -> String {
        match self {
            Outcome::Deleted => "Deleted".into(),
            Outcome::InUse => "In use".into(),
            Outcome::Changed => "Changed since the look".into(),
            Outcome::Denied => "Access denied".into(),
            Outcome::Gone => "Already gone".into(),
            Outcome::Outside => "Outside its folder (refused)".into(),
            Outcome::NotEmpty => "Not empty".into(),
            Outcome::Failed(e) => format!("Windows error {e}"),
        }
    }

    /// The same kind, ignoring the error number.
    pub fn kind(self) -> Outcome {
        match self {
            Outcome::Failed(_) => Outcome::Failed(0),
            o => o,
        }
    }
}

/// One file a delete run dealt with.
#[derive(Debug, Clone)]
pub struct Entry {
    /// The rule id.
    pub group: String,
    pub path: PathBuf,
    pub size: u64,
    pub outcome: Outcome,
}

fn from_error(e: u32) -> Outcome {
    match e {
        ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION => Outcome::InUse,
        ERROR_ACCESS_DENIED => Outcome::Denied,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Outcome::Gone,
        ERROR_DIR_NOT_EMPTY => Outcome::NotEmpty,
        other => Outcome::Failed(other),
    }
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn final_path(h: HANDLE) -> Option<String> {
    let mut buf = vec![0u16; 512];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(h, buf.as_mut_ptr(), buf.len() as u32, 0) }
            as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            return Some(String::from_utf16_lossy(&buf[..n]));
        }
        buf.resize(n + 1, 0);
    }
}

/// Delete one previewed entry, if it is still what the preview saw.
/// `expect` is (size, mtime) for files, `None` for folders.
fn delete_one(path: &Path, root: &Path, expect: Option<(u64, u64)>) -> Outcome {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // No sharing at all: if anything has it open, this fails and the file is
    // left alone. The reparse flag opens a link itself, never its target.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE | FILE_READ_ATTRIBUTES,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return from_error(unsafe { GetLastError() });
    }
    let h = Handle(h);
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(h.0, &mut info) } == 0 {
        return from_error(unsafe { GetLastError() });
    }
    let attrs = info.dwFileAttributes;
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (attrs & FILE_ATTRIBUTE_DIRECTORY != 0) != expect.is_none()
    {
        return Outcome::Changed;
    }
    if let Some((size, mtime)) = expect {
        let s = (info.nFileSizeHigh as u64) << 32 | info.nFileSizeLow as u64;
        let t = (info.ftLastWriteTime.dwHighDateTime as u64) << 32
            | info.ftLastWriteTime.dwLowDateTime as u64;
        if s != size || t != mtime {
            return Outcome::Changed;
        }
    }
    match final_path(h.0) {
        Some(p) if inside(Path::new(&p), root) && key(Path::new(&p)) != key(root) => {}
        _ => return Outcome::Outside,
    }
    let ex = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            h.0,
            FileDispositionInfoEx,
            (&ex as *const FILE_DISPOSITION_INFO_EX).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Outcome::Deleted;
    }
    let e = unsafe { GetLastError() };
    if e != ERROR_INVALID_PARAMETER && e != ERROR_NOT_SUPPORTED {
        return from_error(e);
    }
    // Older Windows or a non-NTFS drive: the plain kind.
    let basic = FILE_DISPOSITION_INFO { DeleteFile: true };
    let ok = unsafe {
        SetFileInformationByHandle(
            h.0,
            FileDispositionInfo,
            (&basic as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok != 0 {
        Outcome::Deleted
    } else {
        from_error(unsafe { GetLastError() })
    }
}

/// What a delete run did.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub deleted: u64,
    pub bytes: u64,
    pub dirs: u64,
    /// Open in another program: left alone.
    pub in_use: u64,
    /// Different from the preview (size, time, type): left alone.
    pub changed: u64,
    pub denied: u64,
    /// Already gone.
    pub gone: u64,
    /// Turned out to be outside its location: refused.
    pub refused: u64,
    pub failed: Vec<String>,
    /// Per rule id: files deleted and bytes freed.
    pub per_rule: Vec<(String, u64, u64)>,
    /// Every file it dealt with and what became of it.
    pub entries: Vec<Entry>,
    pub cancelled: bool,
}

impl Report {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "Deleted {} files ({}), {} empty folders",
            self.deleted,
            human_bytes(self.bytes),
            self.dirs
        );
        let mut skipped = Vec::new();
        for (n, what) in [
            (self.in_use, "in use"),
            (self.changed, "changed since the preview"),
            (self.denied, "access denied"),
            (self.gone, "already gone"),
            (self.refused, "outside the cleanup location (refused)"),
            (self.failed.len() as u64, "failed"),
        ] {
            if n > 0 {
                skipped.push(format!("{n} {what}"));
            }
        }
        if !skipped.is_empty() {
            s.push_str(&format!("; left alone: {}", skipped.join(", ")));
        }
        if self.cancelled {
            s.push_str(" (cancelled)");
        }
        s
    }
}

/// Delete what the preview found for the rules in `ids`.
pub fn delete(
    preview: &Preview,
    ids: &[String],
    status: &mut dyn FnMut(String),
    cancel: &AtomicBool,
) -> Report {
    let mut r = Report::default();
    for g in preview.groups.iter().filter(|g| ids.contains(&g.id)) {
        // A location must still resolve to the same place it did in the preview.
        let roots: Vec<Option<&PathBuf>> = g
            .roots
            .iter()
            .map(|root| {
                std::fs::symlink_metadata(root)
                    .ok()
                    .filter(|md| md.is_dir() && !is_reparse(md))
                    .and_then(|_| std::fs::canonicalize(root).ok())
                    .filter(|c| key(c) == key(root))
                    .map(|_| root)
            })
            .collect();
        let (mut n, mut bytes) = (0, 0);
        for (i, item) in g.files.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                r.cancelled = true;
                break;
            }
            let outcome = match roots.get(item.root).copied().flatten() {
                Some(root) if inside(&item.path, root) => {
                    delete_one(&item.path, root, Some((item.size, item.mtime)))
                }
                _ => Outcome::Outside,
            };
            r.entries.push(Entry {
                group: g.id.clone(),
                path: item.path.clone(),
                size: item.size,
                outcome,
            });
            match outcome {
                Outcome::Deleted => {
                    n += 1;
                    bytes += item.size;
                }
                Outcome::InUse => r.in_use += 1,
                Outcome::Changed => r.changed += 1,
                Outcome::Denied => r.denied += 1,
                Outcome::Gone => r.gone += 1,
                Outcome::Outside => r.refused += 1,
                Outcome::NotEmpty => r.changed += 1,
                Outcome::Failed(e) => {
                    if r.failed.len() < 50 {
                        r.failed.push(format!("{}: Windows error {e}", display(&item.path)));
                    }
                }
            }
            if i % 200 == 0 {
                status(format!("{}: {} of {}", g.name, i, g.files.len()));
            }
        }
        if !r.cancelled {
            // Deepest folders first, so parents empty out in turn.
            let mut dirs: Vec<&Item> = g.dirs.iter().collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.path.components().count()));
            for d in dirs {
                let Some(root) = roots.get(d.root).copied().flatten() else {
                    continue;
                };
                if inside(&d.path, root) && delete_one(&d.path, root, None) == Outcome::Deleted {
                    r.dirs += 1;
                }
            }
        }
        r.deleted += n;
        r.bytes += bytes;
        r.per_rule.push((g.id.clone(), n, bytes));
        if r.cancelled {
            break;
        }
    }
    r
}

/// Short human-readable size (binary units).
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob("*.log", "CBS.LOG"));
        assert!(glob("thumbcache_*.db", "thumbcache_256.db"));
        assert!(!glob("thumbcache_*.db", "thumbcache_256.db-wal"));
        assert!(glob("a?c", "abc"));
        assert!(glob("*", ""));
        assert!(!glob("*.log", "log"));
        assert!(glob("*a*b", "xxaxxb"));
    }

    #[test]
    fn known_rules_are_sane() {
        let rules = known_rules();
        let mut ids = HashSet::new();
        for r in &rules {
            assert!(ids.insert(r.id.clone()), "duplicate id {}", r.id);
            for l in &r.locations {
                assert!(l.pattern.is_absolute(), "{} is not absolute", l.pattern.display());
            }
        }
        assert!(ids.contains("user-temp") && ids.contains("recycle-bin"));
    }

    #[test]
    fn inside_is_component_wise() {
        let r = Path::new(r"\\?\C:\Users\a\Temp");
        assert!(inside(Path::new(r"\\?\C:\Users\a\Temp\x.tmp"), r));
        assert!(inside(Path::new(r"\\?\c:\users\A\temp\sub\x"), r));
        assert!(!inside(Path::new(r"\\?\C:\Users\a\Temp2\x.tmp"), r));
        assert!(!inside(Path::new(r"\\?\C:\Users\a\x.tmp"), r));
    }
}
