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
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { always_admin: false, window: None, verify_restore: true }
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
