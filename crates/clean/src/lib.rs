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
//! - The "anywhere" rule walks whole drives, but only takes a short list of
//!   well-known junk names, never goes into system, program or app-data
//!   folders, and never into a BackThatUp backup.
//! - The "file types" rule walks whole drives for the types picked before
//!   the look (logs, backups, dumps...), Windows, program and app-data
//!   folders too. It never goes into the registry, the component store,
//!   installer caches or backups, and leaves alone every folder that holds
//!   a database whose `.log` files are its journal (LevelDB, ESE, CLFS).
//!
//! A look is two steps: [`scan`] finds every candidate file once (slow, every
//! drive at the same time), then [`apply`] picks from it by age, size, names
//! and drives (instant), so changing those needs no new look.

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
    /// Folder path. A component with `*` or `?` stands for every subfolder
    /// there whose name matches (user profiles, browser profiles, recycle
    /// bin SIDs).
    pub pattern: PathBuf,
    /// File name patterns to take (`*` and `?`, any case). Empty: every file.
    pub names: Vec<String>,
    /// File name patterns never to take.
    pub skip: Vec<String>,
    /// Also look in subfolders.
    pub recurse: bool,
    /// A whole drive: allowed at the drive root, but only with `names`, and
    /// the walk skips system, program and app-data folders and backups.
    pub anywhere: bool,
    /// With `anywhere`: go into system, program and app-data folders too,
    /// skipping only the few that must never be touched ([`SYSTEM_SKIP`])
    /// and folders holding a database journal.
    pub system: bool,
}

impl Location {
    fn new(pattern: impl Into<PathBuf>) -> Location {
        Location {
            pattern: pattern.into(),
            names: Vec::new(),
            skip: Vec::new(),
            recurse: true,
            anywhere: false,
            system: false,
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
    /// Ticked for deleting after a look, unless changed by hand.
    pub ticked: bool,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The roots (`C:\`) of local drives: fixed, removable and RAM disks, never
/// network or optical ones.
pub fn local_drives() -> Vec<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_RAMDISK.
    const OK: [u32; 3] = [2, 3, 6];
    let mut out = Vec::new();
    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        if OK.contains(&unsafe { GetDriveTypeW(wide.as_ptr()) }) && Path::new(&root).is_dir() {
            out.push(PathBuf::from(root));
        }
    }
    out
}

/// Steam's library folders: its own folder, the ones its
/// `libraryfolders.vdf` lists, and a `SteamLibrary` at any drive's root.
fn steam_libraries(drives: &[PathBuf]) -> Vec<PathBuf> {
    let mut installs = Vec::new();
    if let Some(p) = env_path("ProgramFiles(x86)") {
        installs.push(p.join("Steam"));
    }
    for d in drives {
        installs.push(d.join("Steam"));
        installs.push(d.join("Program Files (x86)").join("Steam"));
        installs.push(d.join("Program Files").join("Steam"));
        installs.push(d.join("Games").join("Steam"));
    }
    let mut libs: Vec<PathBuf> = Vec::new();
    let add = |p: PathBuf, libs: &mut Vec<PathBuf>| {
        if p.join("steamapps").is_dir() && !libs.iter().any(|l| key(l) == key(&p)) {
            libs.push(p);
        }
    };
    for i in installs {
        add(i.clone(), &mut libs);
        if let Ok(vdf) = std::fs::read_to_string(i.join("steamapps").join("libraryfolders.vdf")) {
            for line in vdf.lines() {
                let parts: Vec<&str> = line.split('"').collect();
                // \t\t"path"\t\t"D:\\SteamLibrary"
                if parts.len() >= 4 && parts[1].eq_ignore_ascii_case("path") {
                    add(PathBuf::from(parts[3].replace("\\\\", "\\")), &mut libs);
                }
            }
        }
    }
    for d in drives {
        add(d.join("SteamLibrary"), &mut libs);
    }
    libs
}

/// The junk names the "anywhere" rule takes, wherever they are.
/// Not `*.download`: browsers save a page's scripts under that name too.
pub const STRAY_NAMES: [&str; 10] = [
    "thumbs.db",
    "ehthumbs.db",
    "ehthumbs_vista.db",
    ".ds_store",
    "~$*",
    "*.tmp",
    "~*.tmp",
    "*.crdownload",
    "*.partial",
    "*.part",
];

/// A kind of file the "file types" rule can look for everywhere.
pub struct FileType {
    pub id: &'static str,
    pub name: &'static str,
    pub patterns: &'static [&'static str],
    pub about: &'static str,
}

/// The file types to pick from before a look. Each is looked for unless
/// turned off.
pub const FILE_TYPES: [FileType; 6] = [
    FileType {
        id: "log",
        name: "Log files",
        patterns: &["*.log", "*.log.?", "*.log.old", "*.log.bak"],
        about: "*.log written by apps, games, drivers and Windows",
    },
    FileType {
        id: "etl",
        name: "Trace logs",
        patterns: &["*.etl"],
        about: "*.etl event traces (Windows, Defender, Teams, drivers); running ones are in use and kept",
    },
    FileType {
        id: "evtx",
        name: "Event logs",
        patterns: &["*.evtx"],
        about: "*.evtx: Event Viewer history; the logs Windows is writing are in use and kept",
    },
    FileType {
        id: "bak",
        name: "Backup copies",
        patterns: &["*.bak", "*.old", "*.bak?"],
        about: "*.bak and *.old copies apps and installers leave (auto saves too: look before you tick)",
    },
    FileType {
        id: "dmp",
        name: "Crash dumps",
        patterns: &["*.dmp", "*.mdmp", "*.hdmp"],
        about: "*.dmp memory dumps written when something crashed",
    },
    FileType {
        id: "tmp",
        name: "Temporary files",
        patterns: &["*.tmp", "*.temp", "~*.tmp"],
        about: "*.tmp and *.temp files left behind",
    },
];

/// File extensions never to look for by type, whatever is typed: Windows
/// and programs need them.
const NEVER_TYPES: [&str; 20] = [
    "exe", "dll", "sys", "drv", "efi", "msi", "msp", "mui", "cat", "inf", "ini", "dat", "reg", "lnk", "cpl", "ocx",
    "com", "bat", "cmd", "ps1",
];

/// Check one typed file pattern (`*.xyz`, `name.ext`): lowercase it, or say
/// why it can't be used.
pub fn check_type_pattern(p: &str) -> Result<String, String> {
    let p = p.trim().to_lowercase();
    let p = if !p.contains(['*', '?', '.']) { format!("*.{p}") } else { p };
    let p = if p.starts_with('.') { format!("*{p}") } else { p };
    if p.contains(['\\', '/', ':']) {
        return Err(format!("'{p}': a file name pattern, not a path"));
    }
    let ext = p.rsplit('.').next().unwrap_or("");
    if !p.contains('.') || ext.is_empty() || ext.chars().all(|c| c == '*' || c == '?') {
        return Err(format!("'{p}': needs a real extension, such as *.log"));
    }
    if NEVER_TYPES.contains(&ext) {
        return Err(format!("'{p}': Windows and programs need .{ext} files, never looked for"));
    }
    Ok(p)
}

/// The name patterns for the picked file types: every type but the ones in
/// `off`, and the extra patterns (bad ones are dropped).
pub fn type_patterns(off: &[String], extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in &FILE_TYPES {
        if !off.iter().any(|o| o.eq_ignore_ascii_case(t.id)) {
            out.extend(t.patterns.iter().map(|p| p.to_string()));
        }
    }
    for e in extra {
        if let Ok(p) = check_type_pattern(e)
            && !out.contains(&p)
        {
            out.push(p);
        }
    }
    out
}

/// The cleanup rules for this machine, looking for every file type. These
/// are the only places cleanup ever deletes from.
pub fn known_rules() -> Vec<Rule> {
    known_rules_with(&type_patterns(&[], &[]))
}

/// [`known_rules`], with the "file types" rule taking these name patterns
/// (see [`type_patterns`]). Empty: that rule finds nothing.
pub fn known_rules_with(types: &[String]) -> Vec<Rule> {
    let drives = local_drives();
    let drive = env_path("SystemDrive").unwrap_or_else(|| PathBuf::from("C:"));
    let drive_root = {
        let mut d = drive.clone().into_os_string();
        d.push("\\");
        PathBuf::from(d)
    };
    let windows = env_path("SystemRoot").unwrap_or_else(|| drive_root.join("Windows"));
    let program_data = env_path("ProgramData").unwrap_or_else(|| drive_root.join("ProgramData"));
    // Every user's profile, through the folder that holds them.
    let profiles = env_path("USERPROFILE")
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| drive_root.join("Users"));
    let home = profiles.join("*");
    let local = home.join("AppData").join("Local");
    let roaming = home.join("AppData").join("Roaming");
    let local_low = home.join("AppData").join("LocalLow");

    let mut user_temp = vec![Location::new(local.join("Temp"))];
    if let Some(t) = env_path("TEMP") {
        user_temp.push(Location::new(t));
    }

    // Chromium keeps the same cache folders in every profile of every
    // browser built on it.
    const CHROMIUM_CACHES: [&str; 9] = [
        "Cache",
        "Code Cache",
        "GPUCache",
        "DawnCache",
        "DawnWebGPUCache",
        "DawnGraphiteCache",
        "Media Cache",
        "Service Worker\\CacheStorage",
        "Service Worker\\ScriptCache",
    ];
    let mut browser = Vec::new();
    for base in [
        local.join("Google").join("Chrome").join("User Data"),
        local.join("Google").join("Chrome Beta").join("User Data"),
        local.join("Microsoft").join("Edge").join("User Data"),
        local.join("Microsoft").join("Edge Beta").join("User Data"),
        local.join("BraveSoftware").join("Brave-Browser").join("User Data"),
        local.join("Vivaldi").join("User Data"),
        local.join("Chromium").join("User Data"),
        local.join("Yandex").join("YandexBrowser").join("User Data"),
        local.join("Thorium").join("User Data"),
    ] {
        for cache in CHROMIUM_CACHES {
            browser.push(Location::new(base.join("*").join(cache)));
        }
        for top in ["ShaderCache", "GrShaderCache", "GraphiteDawnCache", "component_crx_cache"] {
            browser.push(Location::new(base.join(top)));
        }
    }
    let firefox = local.join("Mozilla").join("Firefox").join("Profiles").join("*");
    for cache in ["cache2", "startupCache", "thumbnails", "jumpListCache"] {
        browser.push(Location::new(firefox.join(cache)));
    }
    for opera in ["Opera Stable", "Opera GX Stable"] {
        for cache in ["Cache", "Code Cache", "GPUCache"] {
            browser.push(Location::new(local.join("Opera Software").join(opera).join(cache)));
            browser.push(Location::new(roaming.join("Opera Software").join(opera).join(cache)));
        }
    }
    browser.push(Location::new(local.join("Microsoft").join("Windows").join("INetCache")));

    // Every Electron app (Discord, Slack, Teams, VS Code and the rest) keeps
    // Chromium's caches straight in its app-data folder.
    let mut apps = Vec::new();
    for base in [roaming.join("*"), local.join("*"), roaming.join("*").join("*")] {
        for cache in ["Cache\\Cache_Data", "Code Cache", "GPUCache", "DawnCache", "DawnWebGPUCache", "DawnGraphiteCache"] {
            apps.push(Location::new(base.join(cache)));
        }
    }
    apps.push(Location::new(roaming.join("Code").join("CachedData")));
    apps.push(Location::new(roaming.join("Code").join("logs")));
    apps.push(Location::new(local.join("Spotify").join("Data")));
    apps.push(Location::new(local.join("Steam").join("htmlcache")));
    apps.push(Location::new(local.join("EpicGamesLauncher").join("Saved").join("webcache*")));
    apps.push(Location::new(local.join("EpicGamesLauncher").join("Saved").join("Logs")));
    apps.push(Location::new(local.join("Packages").join("*").join("AC").join("INetCache")));

    let steam = steam_libraries(&drives);
    let mut shaders = vec![
        Location::new(local.join("D3DSCache")),
        Location::new(local.join("NVIDIA").join("DXCache")),
        Location::new(local.join("NVIDIA").join("GLCache")),
        Location::new(local.join("NVIDIA Corporation").join("NV_Cache")),
        Location::new(program_data.join("NVIDIA Corporation").join("NV_Cache")),
        Location::new(local.join("AMD").join("DxCache")),
        Location::new(local.join("AMD").join("DxcCache")),
        Location::new(local.join("AMD").join("GLCache")),
        Location::new(local.join("AMD").join("VkCache")),
        Location::new(local.join("Intel").join("ShaderCache")),
        Location::new(local_low.join("Intel").join("ShaderCache")),
    ];
    for lib in &steam {
        shaders.push(Location::new(lib.join("steamapps").join("shadercache")));
    }
    for lib in &steam {
        apps.push(Location::new(lib.join("appcache").join("httpcache")));
    }

    let mut recycle = Vec::new();
    for d in &drives {
        let bin = d.join("$Recycle.Bin");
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
            Location::new(w.join("Temp")),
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
        ticked: true,
    };

    let mut crash = vec![
        Location::new(local.join("CrashDumps")),
        Location::new(windows.join("Minidump")),
        Location::new(windows.join("LiveKernelReports")).only(&["*.dmp"]),
        Location::new(&windows).only(&["memory.dmp"]).flat(),
        Location::new(program_data.join("NVIDIA Corporation").join("CrashDumps")),
    ];
    crash.extend(wer(&program_data));
    crash.extend(wer(&local));

    let mut logs = rule(
        "windows-logs",
        "Old Windows logs",
        "Setup and servicing logs in Windows\\Logs, Panther and the update logs, older than a week",
        vec![
            Location::new(windows.join("Logs")).only(&["*.log", "*.etl", "cbspersist_*.cab"]),
            Location::new(windows.join("Panther")).only(&["*.log", "*.etl"]),
            Location::new(windows.join("SoftwareDistribution").join("DataStore").join("Logs")).only(&["*.log", "*.jrs"]),
            Location::new(windows.join("System32").join("LogFiles").join("WMI")).only(&["*.etl"]).flat(),
            Location::new(windows.join("debug")).only(&["*.log"]),
        ],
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
    // It holds things people may still want back.
    bin.ticked = false;

    let mut dev = rule(
        "dev-cache",
        "Developer download caches",
        "npm, Yarn, pip, NuGet, Go, Cargo and Unreal Engine caches; downloaded or rebuilt when a build needs them",
        vec![
            Location::new(local.join("npm-cache").join("_cacache")),
            Location::new(roaming.join("npm-cache").join("_cacache")),
            Location::new(local.join("Yarn").join("Cache")),
            Location::new(local.join("pip").join("cache")),
            Location::new(local.join("NuGet").join("v3-cache")),
            Location::new(local.join("NuGet").join("plugins-cache")),
            Location::new(local.join("go-build")),
            Location::new(home.join(".cargo").join("registry").join("cache")),
            Location::new(local.join("UnrealEngine").join("*").join("DerivedDataCache")),
        ],
        24 * 7,
    );
    dev.ticked = false;

    let mut drivers = rule(
        "driver-leftovers",
        "Driver installer leftovers",
        "NVIDIA and AMD driver packages left after installing",
        vec![
            Location::new(program_data.join("NVIDIA Corporation").join("Downloader")),
            Location::new(drive_root.join("NVIDIA").join("*")),
            Location::new(drive_root.join("AMD").join("*")),
        ],
        24 * 7,
    );
    drivers.ticked = true;

    let mut stray = rule(
        "stray",
        "Stray junk on every drive",
        "Thumbs.db, .DS_Store, Office ~$ owner files, *.tmp and broken downloads anywhere on the drives \
         (not in Windows, program, app-data folders or backups); look before you tick",
        drives
            .iter()
            .map(|d| {
                let mut l = Location::new(d.clone()).only(&STRAY_NAMES);
                l.anywhere = true;
                l
            })
            .collect(),
        24 * 7,
    );
    stray.remove_empty_dirs = false;
    stray.ticked = false;

    let types: Vec<String> = types.iter().filter_map(|t| check_type_pattern(t).ok()).collect();
    let mut by_type = rule(
        "file-types",
        "Files by type, everywhere",
        "The file types picked above (logs, trace and event logs, backup copies, dumps, temp files), anywhere \
         on the drives: Windows, program and app-data folders too, but never the registry, component store, \
         installer caches, databases or backups; look before you tick",
        if types.is_empty() {
            Vec::new()
        } else {
            drives
                .iter()
                .map(|d| {
                    let mut l = Location::new(d.clone());
                    l.names = types.clone();
                    l.anywhere = true;
                    l.system = true;
                    l
                })
                .collect()
        },
        24 * 7,
    );
    by_type.remove_empty_dirs = false;
    by_type.ticked = false;

    let mut upgrade = rule(
        "upgrade-leftovers",
        "Windows upgrade leftovers",
        "Setup files left by Windows upgrades and the Media Creation Tool",
        drives
            .iter()
            .flat_map(|d| {
                // Their insides only: a location must not be a top-level folder.
                [
                    d.join("$GetCurrent").join("*"),
                    d.join("$WINDOWS.~WS").join("*"),
                    d.join("ESD").join("Windows"),
                    d.join("ESD").join("Download"),
                ]
                .map(Location::new)
            })
            .collect(),
        24 * 7,
    );
    upgrade.ticked = false;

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
            "Windows\\Temp and Windows\\SystemTemp",
            vec![Location::new(windows.join("Temp")), Location::new(windows.join("SystemTemp"))],
            24,
        ),
        rule(
            "crash-dumps",
            "Crash dumps and error reports",
            "Memory dumps, kernel reports and Windows Error Reporting files",
            crash,
            0,
        ),
        thumbs,
        rule(
            "browser-cache",
            "Browser caches",
            "Chrome, Edge, Brave, Vivaldi, Opera and Firefox caches in every profile; pages load a little slower once",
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
            "DirectX, NVIDIA, AMD, Intel and Steam shader caches on every Steam library; games rebuild them, maybe stuttering at first",
            shaders,
            24,
        ),
        rule(
            "app-cache",
            "App caches",
            "Caches of Discord, Slack, Teams, VS Code, Spotify, Steam, Epic and every other app built on Chromium; filled again as you use them",
            apps,
            0,
        ),
        logs,
        drivers,
        upgrade,
        dev,
        stray,
        by_type,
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
    /// The minimum age used to pick (0 where age means nothing).
    pub min_age_hours: u64,
    /// The rule's own minimum age.
    pub usual_age_hours: u64,
    pub age_applies: bool,
    /// Ticked for deleting after a look, unless changed by hand.
    pub ticked: bool,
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
    /// Files and folders looked at.
    pub looked_at: u64,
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
            Component::Normal(s) if s.to_string_lossy().contains(['*', '?']) => {
                let pat = s.to_string_lossy().to_lowercase();
                let mut next = Vec::new();
                for base in &out {
                    let Ok(rd) = std::fs::read_dir(base) else {
                        continue;
                    };
                    for e in rd.flatten() {
                        if let Ok(md) = e.metadata()
                            && md.is_dir()
                            && !is_reparse(&md)
                            && glob(&pat, &e.file_name().to_string_lossy())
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
    // A whole-drive location takes only its few names, and skips the
    // system folders on its way (see `walk`).
    if loc.anywhere && !loc.names.is_empty() {
        return Ok(real);
    }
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
    apply(&scan(rules, &opts.drives, status, cancel), opts)
}

/// Folder names a whole-drive walk never goes into, anywhere.
const SKIP_DIRS: [&str; 16] = [
    "$recycle.bin",
    "system volume information",
    "appdata",
    ".git",
    ".svn",
    ".hg",
    "node_modules",
    "windowsapps",
    "$winreagent",
    "$windows.~bt",
    "$windows.~ws",
    "$sysreset",
    "$getcurrent",
    "config.msi",
    "msocache",
    "windows.old",
];

/// Folder names a whole-drive walk never goes into at the drive root.
const SKIP_TOP: [&str; 8] = [
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "recovery",
    "boot",
    "perflogs",
    "intel",
];

/// Folder names a whole-drive walk into system folders never goes into.
const SYSTEM_SKIP_DIRS: [&str; 13] = [
    "$recycle.bin",
    "system volume information",
    ".git",
    ".svn",
    ".hg",
    "node_modules",
    "windowsapps",
    "winsxs",
    "$winreagent",
    "$sysreset",
    "$windows.~bt",
    "config.msi",
    "windows.old",
];

/// Folders (from the drive root) a whole-drive walk into system folders
/// never goes into: the registry, the component store, installer caches,
/// driver store and WMI's database.
pub const SYSTEM_SKIP: [&str; 13] = [
    "windows\\system32\\config",
    "windows\\syswow64\\config",
    "windows\\system32\\sru",
    "windows\\system32\\wbem\\repository",
    "windows\\system32\\driverstore",
    "windows\\system32\\catroot",
    "windows\\system32\\catroot2",
    "windows\\installer",
    "windows\\servicing",
    "windows\\winsxs",
    "windows\\csc",
    "windows\\ntds",
    "windows\\security\\database",
];

/// Names never taken by a walk into system folders, whatever the types:
/// registry hive journals.
const SYSTEM_SKIP_NAMES: [&str; 3] = ["ntuser*", "usrclass*", "*.dat.log*"];

/// Does this folder listing hold a database whose `.log` files are its
/// journal (LevelDB, RocksDB, ESE, CLFS, the registry, Kafka)? Its files are
/// then never taken.
fn is_database(names: &[(String, bool)]) -> bool {
    // LevelDB also writes `LOG`, `LOG.old` and `LOCK` (no `CURRENT` in a
    // half-made one).
    const MARKS: [&str; 15] = [
        "current", "log", "log.old", "lock", "manifest-*", "*.ldb", "*.sst", "*.chk", "*.edb", "*.jrs", "*.jfm", "*.blf", "*.regtrans-ms",
        "*.mdb", "*.timeindex",
    ];
    names.iter().any(|(n, dir)| !dir && MARKS.iter().any(|m| glob(m, n)))
}

/// One folder to walk.
struct Job<'a> {
    group: usize,
    root_index: usize,
    root: PathBuf,
    loc: &'a Location,
    keep_dirs: bool,
}

/// What one walk found.
struct Found {
    group: usize,
    root_index: usize,
    files: Vec<Item>,
    dirs: Vec<Item>,
    unreadable: u64,
}

/// Is this folder listing a BackThatUp backup (its `config`, `chunks` and
/// `snapshots`)?
fn is_backup(names: &[(String, bool)]) -> bool {
    let has = |n: &str, dir: bool| names.iter().any(|(x, d)| x == n && *d == dir);
    has("config", false) && has("chunks", true) && has("snapshots", true)
}

fn walk(job: &Job, never: &[String], cancel: &AtomicBool, looked: &std::sync::atomic::AtomicU64) -> Found {
    let loc = job.loc;
    let mut f = Found { group: job.group, root_index: job.root_index, files: Vec::new(), dirs: Vec::new(), unreadable: 0 };
    let mut stack = vec![(job.root.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            f.unreadable += 1;
            continue;
        };
        let mut entries = Vec::new();
        for e in rd {
            match e.and_then(|e| e.metadata().map(|md| (e, md))) {
                Ok(x) => entries.push(x),
                Err(_) => f.unreadable += 1,
            }
        }
        looked.fetch_add(entries.len() as u64 + 1, Ordering::Relaxed);
        let mut take_files = true;
        if loc.anywhere {
            let names: Vec<(String, bool)> = entries
                .iter()
                .map(|(e, md)| (e.file_name().to_string_lossy().to_lowercase(), md.is_dir()))
                .collect();
            if is_backup(&names) {
                continue;
            }
            take_files = !(loc.system && is_database(&names));
        }
        for (e, md) in entries {
            if is_reparse(&md) {
                continue;
            }
            let path = e.path();
            let stamp = md.creation_time().max(md.last_write_time());
            let name = e.file_name().to_string_lossy().to_lowercase();
            if md.is_dir() {
                if !loc.recurse {
                    continue;
                }
                if loc.anywhere && never.iter().any(|n| key(&path) == *n) {
                    continue;
                }
                if loc.anywhere
                    && !loc.system
                    && (SKIP_DIRS.contains(&name.as_str()) || (depth == 0 && SKIP_TOP.contains(&name.as_str())))
                {
                    continue;
                }
                if loc.system && SYSTEM_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if loc.system
                    && let Ok(rel) = path.strip_prefix(&job.root)
                    && SYSTEM_SKIP.contains(&key(rel).as_str())
                {
                    continue;
                }
                if job.keep_dirs {
                    f.dirs.push(Item { path: path.clone(), size: 0, mtime: md.last_write_time(), stamp, root: job.root_index });
                }
                stack.push((path, depth + 1));
                continue;
            }
            if !take_files {
                continue;
            }
            if !loc.names.is_empty() && !loc.names.iter().any(|p| glob(p, &name)) {
                continue;
            }
            if loc.system && SYSTEM_SKIP_NAMES.iter().any(|p| glob(p, &name)) {
                continue;
            }
            if loc.skip.iter().any(|p| glob(p, &name)) {
                continue;
            }
            f.files.push(Item { path, size: md.len(), mtime: md.last_write_time(), stamp, root: job.root_index });
        }
    }
    f
}

/// Find every file the rules could take on these drives (empty: every
/// drive), whatever its age or size. Each drive is walked at the same time
/// as the others. Pick from the result with [`apply`].
pub fn scan(rules: &[Rule], drives: &[char], status: &mut dyn FnMut(String), cancel: &AtomicBool) -> Preview {
    let wants = |p: &Path| {
        drives.is_empty() || drive_of(p).is_some_and(|d| drives.iter().any(|w| w.eq_ignore_ascii_case(&d)))
    };
    // This program's own folder (its settings and logs) is never junk.
    let never: Vec<String> = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().and_then(|d| std::fs::canonicalize(d).ok()))
        .map(|d| vec![key(&d)])
        .unwrap_or_default();
    let mut out = Preview::default();
    let mut jobs: Vec<Job> = Vec::new();
    for (gi, rule) in rules.iter().enumerate() {
        status(format!("Finding the places to look: {}", rule.name));
        let mut g = Group {
            id: rule.id.clone(),
            name: rule.name.clone(),
            about: rule.about.clone(),
            min_age_hours: if rule.age_applies { rule.min_age_hours } else { 0 },
            usual_age_hours: rule.min_age_hours,
            age_applies: rule.age_applies,
            ticked: rule.ticked,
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
        // Resolve the folders first, dropping duplicates and folders that sit
        // inside another of this rule's folders.
        let mut roots: Vec<(PathBuf, &Location)> = Vec::new();
        for loc in &rule.locations {
            // Other drives are never touched, not even listed.
            if !wants(&loc.pattern) {
                continue;
            }
            for p in expand(&loc.pattern) {
                match check_root(&p, loc) {
                    Ok(real) if !wants(&real) => {}
                    Ok(real) => {
                        if !roots.iter().any(|(r, l)| key(r) == key(&real) || (l.recurse && inside(&real, r))) {
                            roots.retain(|(r, _)| !(loc.recurse && inside(r, &real)));
                            roots.push((real, loc));
                        }
                    }
                    Err(e) => g.refused.push(e),
                }
            }
        }
        for (ri, (root, loc)) in roots.into_iter().enumerate() {
            g.roots.push(root.clone());
            jobs.push(Job { group: gi, root_index: ri, root, loc, keep_dirs: rule.remove_empty_dirs && loc.recurse });
        }
        out.groups.push(g);
    }

    // One worker per drive, each taking its drive's folders in rule order.
    let mut per_drive: Vec<(char, Vec<&Job>)> = Vec::new();
    for j in &jobs {
        let d = drive_of(&j.root).unwrap_or('?');
        match per_drive.iter_mut().find(|(x, _)| *x == d) {
            Some((_, v)) => v.push(j),
            None => per_drive.push((d, vec![j])),
        }
    }
    let looked = std::sync::atomic::AtomicU64::new(0);
    let mut found: Vec<Found> = std::thread::scope(|s| {
        let handles: Vec<_> = per_drive
            .iter()
            .map(|(_, list)| {
                let (never, looked) = (&never, &looked);
                s.spawn(move || list.iter().map(|j| walk(j, never, cancel, looked)).collect::<Vec<Found>>())
            })
            .collect();
        let names: Vec<String> = per_drive.iter().map(|(d, _)| format!("{d}:")).collect();
        while !handles.iter().all(|h| h.is_finished()) {
            let busy: Vec<&str> = handles
                .iter()
                .zip(&names)
                .filter(|(h, _)| !h.is_finished())
                .map(|(_, n)| n.as_str())
                .collect();
            status(format!(
                "Looking on {}: {} files and folders looked at",
                busy.join(" "),
                looked.load(Ordering::Relaxed)
            ));
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    out.cancelled = cancel.load(Ordering::Relaxed);
    out.looked_at = looked.load(Ordering::Relaxed);

    // A file two rules (or two folders) both found counts once: for the
    // first rule, in rule order.
    found.sort_by_key(|f| (f.group, f.root_index));
    let mut seen: HashSet<String> = HashSet::new();
    for f in found {
        let g = &mut out.groups[f.group];
        g.unreadable += f.unreadable;
        g.dirs.extend(f.dirs);
        for it in f.files {
            if seen.insert(key(&it.path)) {
                g.files.push(it);
            }
        }
    }
    for g in &mut out.groups {
        g.bytes = g.files.iter().map(|i| i.size).sum();
    }
    out
}

/// Pick from a [`scan`] by the options: drives, ages, sizes and names. Fast,
/// so it runs again whenever an option changes, without a new look.
pub fn apply(raw: &Preview, opts: &Options) -> Preview {
    let skip: Vec<String> = opts
        .skip
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let now = now_ticks();
    let mut out = Preview { groups: Vec::new(), cancelled: raw.cancelled, looked_at: raw.looked_at };
    for rg in &raw.groups {
        let min_age_hours = if rg.age_applies {
            opts.min_age.get(&rg.id).copied().unwrap_or(rg.usual_age_hours)
        } else {
            0
        };
        let min_age = min_age_hours.saturating_mul(TICKS_PER_HOUR);
        let old = |stamp: u64| now.saturating_sub(stamp) >= min_age;
        // Only the folders on the drives wanted, numbered afresh.
        let mut map = vec![None; rg.roots.len()];
        let mut roots = Vec::new();
        for (i, r) in rg.roots.iter().enumerate() {
            if opts.wants(r) {
                map[i] = Some(roots.len());
                roots.push(r.clone());
            }
        }
        let mut g = Group {
            min_age_hours,
            roots,
            files: Vec::new(),
            dirs: Vec::new(),
            bytes: 0,
            recent: 0,
            recent_bytes: 0,
            filtered: 0,
            filtered_bytes: 0,
            refused: rg.refused.iter().filter(|e| opts.wants(Path::new(e.as_str()))).cloned().collect(),
            ..rg.clone_head()
        };
        for it in &rg.files {
            let Some(root) = map.get(it.root).copied().flatten() else {
                continue;
            };
            if !old(it.stamp) {
                g.recent += 1;
                g.recent_bytes += it.size;
                continue;
            }
            let name = it.path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            if it.size < opts.min_size || skip.iter().any(|p| glob(p, &name)) {
                g.filtered += 1;
                g.filtered_bytes += it.size;
                continue;
            }
            g.bytes += it.size;
            g.files.push(Item { root, ..it.clone() });
        }
        for d in &rg.dirs {
            if let Some(root) = map.get(d.root).copied().flatten()
                && old(d.stamp)
            {
                g.dirs.push(Item { root, ..d.clone() });
            }
        }
        out.groups.push(g);
    }
    out
}

impl Group {
    /// The same kind with nothing in it yet.
    fn clone_head(&self) -> Group {
        Group {
            id: self.id.clone(),
            name: self.name.clone(),
            about: self.about.clone(),
            min_age_hours: self.min_age_hours,
            usual_age_hours: self.usual_age_hours,
            age_applies: self.age_applies,
            ticked: self.ticked,
            roots: Vec::new(),
            files: Vec::new(),
            dirs: Vec::new(),
            bytes: 0,
            recent: 0,
            recent_bytes: 0,
            filtered: 0,
            filtered_bytes: 0,
            unreadable: self.unreadable,
            refused: Vec::new(),
        }
    }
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
