//! Job definitions and their run history, stored as JSON.
//!
//! The config lives in `%ProgramData%\BackThatUp\config.json` so the GUI,
//! the command line and the background agent/service all see the same jobs.
//! `BTU_CONFIG` (or `--config`) points somewhere else. Run history is kept
//! next to it in `state.json`, and sync bookkeeping in `sync\<job>.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use btu_core::Ignore;
use btu_core::forget::Policy;
use serde::{Deserialize, Serialize};

use crate::schedule::Schedule;
use crate::selection::Selection;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Snapshots in a repository: every version kept, deduplicated.
    Versioned,
    /// One-way: the destination folder becomes an exact copy of the source.
    Mirror,
    /// Two-way: changes on either side are carried to the other.
    Sync,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Versioned => "versioned",
            Kind::Mirror => "mirror",
            Kind::Sync => "sync",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "versioned" => Kind::Versioned,
            "mirror" => Kind::Mirror,
            "sync" => Kind::Sync,
            _ => return None,
        })
    }
}

/// Whether a versioned job reads its sources from a Volume Shadow Copy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vss {
    /// Use a shadow copy when one can be made (running as administrator, on
    /// an NTFS or ReFS drive); otherwise read the live files and say so.
    #[default]
    Auto,
    /// Always read the live files.
    Off,
    /// Fail the run if no shadow copy can be made.
    Require,
}

impl Vss {
    pub fn as_str(self) -> &'static str {
        match self {
            Vss::Auto => "auto",
            Vss::Off => "off",
            Vss::Require => "require",
        }
    }

    pub fn parse(s: &str) -> Option<Vss> {
        Some(match s {
            "auto" => Vss::Auto,
            "off" => Vss::Off,
            "require" => Vss::Require,
            _ => return None,
        })
    }

    fn is_auto(&self) -> bool {
        *self == Vss::Auto
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    #[serde(default)]
    pub last: u32,
    #[serde(default)]
    pub hourly: u32,
    #[serde(default)]
    pub daily: u32,
    #[serde(default)]
    pub weekly: u32,
    #[serde(default)]
    pub monthly: u32,
    #[serde(default)]
    pub yearly: u32,
}

impl Retention {
    pub fn policy(&self) -> Policy {
        Policy {
            last: self.last,
            hourly: self.hourly,
            daily: self.daily,
            weekly: self.weekly,
            monthly: self.monthly,
            yearly: self.yearly,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.policy().is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    pub kind: Kind,
    /// Folders to protect. Mirror and sync use exactly one.
    pub sources: Vec<String>,
    /// Repository (versioned) or folder (mirror, sync).
    pub destination: String,
    /// Files and folders inside the sources that are left out (full paths,
    /// unticked in the file tree). See [`crate::selection`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
    /// File types (extensions, without the dot) that are left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip_types: Vec<String>,
    /// Ignore rules (see `btu_core::ignore`), for patterns that the tree
    /// can't express, such as `node_modules/` anywhere.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<u64>,
    #[serde(default)]
    pub schedule: Schedule,
    /// Run soon after files in the sources change.
    #[serde(default)]
    pub watch: bool,
    /// Versioned only: which snapshots to keep after each run.
    #[serde(default, skip_serializing_if = "Retention::is_empty")]
    pub retention: Retention,
    /// Mirror only: move files deleted or overwritten in the destination
    /// into `.btu-deleted\<time>\` instead of removing them.
    #[serde(default = "yes")]
    pub keep_deleted: bool,
    /// Versioned only: test-restore this many random files after each run.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub test_restore: u32,
    /// Versioned only: read the sources from a shadow copy.
    #[serde(default, skip_serializing_if = "Vss::is_auto")]
    pub vss: Vss,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Job {
    /// The rules every source shares: `exclude`, file types and size limit.
    pub fn ignore(&self) -> btu_core::Result<Ignore> {
        let mut ig = Ignore::new();
        for p in &self.exclude {
            ig.add(p)?;
        }
        for t in &self.skip_types {
            ig.add_type(t)?;
        }
        ig.max_size = self.max_size;
        Ok(ig)
    }

    /// [`Job::ignore`] plus the skipped paths inside `source`.
    pub fn ignore_for(&self, source: &str) -> btu_core::Result<Ignore> {
        let mut ig = self.ignore()?;
        for r in self.selection().rules_for(source) {
            ig.add(&r)?;
        }
        Ok(ig)
    }

    pub fn selection(&self) -> Selection {
        Selection::new(&self.sources, &self.skip)
    }

    /// Check the job makes sense before it is saved or run.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("a job needs a name".into());
        }
        if self
            .name
            .contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        {
            return Err("job names can't contain \\ / : * ? \" < > |".into());
        }
        if self.sources.is_empty() {
            return Err("a job needs at least one source folder".into());
        }
        if self.kind != Kind::Versioned && self.sources.len() != 1 {
            return Err(format!(
                "a {} job has exactly one source folder",
                self.kind.as_str()
            ));
        }
        if self.destination.trim().is_empty() {
            return Err("a job needs a destination".into());
        }
        for s in &self.sources {
            self.ignore_for(s).map_err(|e| e.to_string())?;
            if let Some(o) = self
                .sources
                .iter()
                .find(|o| *o != s && crate::selection::within(s, o))
            {
                return Err(format!("the source {s} is inside the source {o}"));
            }
        }
        if self.kind != Kind::Versioned {
            crate::fsutil::check_pair(Path::new(&self.sources[0]), Path::new(&self.destination))?;
        } else {
            for s in &self.sources {
                if crate::fsutil::inside(Path::new(&self.destination), Path::new(s)) {
                    return Err(format!(
                        "the destination {} is inside the source {s}; it would back itself up",
                        self.destination
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub jobs: Vec<Job>,
}

/// What happened the last time a job ran.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Unix seconds.
    pub started: u64,
    pub finished: u64,
    pub ok: bool,
    /// One-line summary or the error.
    pub summary: String,
    /// Notices that don't mean missing data, such as falling back to reading
    /// files live when no shadow copy could be made. (Records written before
    /// `unreadable` existed counted unreadable files here too.)
    #[serde(default)]
    pub warnings: u64,
    /// Files or folders that could not be read or copied. The run still
    /// counts as ok, but they are missing from the backup.
    #[serde(default)]
    pub unreadable: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub last: BTreeMap<String, RunRecord>,
    /// Last run that succeeded, per job: the "last backup" date.
    #[serde(default)]
    pub last_ok: BTreeMap<String, RunRecord>,
}

/// Where the config, state and sync files live.
#[derive(Debug, Clone)]
pub struct Store {
    pub config_path: PathBuf,
}

impl Store {
    pub fn default_path() -> PathBuf {
        if let Some(p) = std::env::var_os("BTU_CONFIG") {
            return PathBuf::from(p);
        }
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("BackThatUp").join("config.json")
    }

    pub fn new(config_path: Option<PathBuf>) -> Store {
        Store {
            config_path: config_path.unwrap_or_else(Store::default_path),
        }
    }

    pub fn dir(&self) -> PathBuf {
        self.config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    pub fn state_path(&self) -> PathBuf {
        self.dir().join("state.json")
    }

    pub fn sync_state_path(&self, job: &str) -> PathBuf {
        self.dir().join("sync").join(format!("{job}.json"))
    }

    pub fn load(&self) -> Result<Config, String> {
        read_json(&self.config_path).map(Option::unwrap_or_default)
    }

    pub fn save(&self, cfg: &Config) -> Result<(), String> {
        write_json(&self.config_path, cfg)
    }

    pub fn load_state(&self) -> State {
        read_json(&self.state_path())
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub fn record(&self, job: &str, rec: RunRecord) -> Result<(), String> {
        let mut st = self.load_state();
        if rec.ok {
            st.last_ok.insert(job.to_string(), rec.clone());
        }
        st.last.insert(job.to_string(), rec);
        write_json(&self.state_path(), &st)
    }
}

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let json = serde_json::to_vec_pretty(value).expect("serializes");
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, json).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}
