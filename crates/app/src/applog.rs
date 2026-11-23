//! The app's own log: `logs\app.log` next to the job file (normally
//! `%ProgramData%\BackThatUp\logs\app.log`; with `--config` or `BTU_CONFIG`,
//! next to that file instead).
//!
//! Records starts, exits (with the exit reason), errors and panics, so that a
//! window that vanishes leaves a trace. Backup activity is logged separately,
//! in each repository's `logs\` folder. Logging never stops the app: every
//! failure here is ignored.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_BYTES: u64 = 1 << 20;

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Log next to the job file in `config_dir`. Call once, at start.
pub fn set_dir(config_dir: &Path) {
    let _ = DIR.set(config_dir.join("logs"));
}

fn path() -> PathBuf {
    let dir = DIR.get().cloned().unwrap_or_else(|| {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
            .join("BackThatUp")
            .join("logs")
    });
    dir.join("app.log")
}

/// Append one line, with the time and process id.
pub fn log(msg: &str) {
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // Keep one old file rather than growing forever.
    if fs::metadata(&p).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = fs::rename(&p, p.with_extension("old.log"));
    }
    let stamp = btu_core::time::format(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    );
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let mut text = String::new();
        for line in msg.lines() {
            text.push_str(&format!("{stamp}  [{}]  {line}\n", std::process::id()));
        }
        let _ = f.write_all(text.as_bytes());
    }
}

/// Log panics (with where they happened) before the default handler runs.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log(&format!("PANIC: {info}"));
        default(info);
    }));
}
