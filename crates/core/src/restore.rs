//! Restore a snapshot (or part of one) into a folder.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;

use crate::error::{Error, IoCtx, Result};
use crate::readback::FileHasher;
use crate::repo::Repo;
use crate::snapshot::{Entry, Kind, Snapshot};

/// Attributes that are safe and meaningful to put back.
const RESTORABLE_ATTRS: u32 = 0x1 /* read-only */ | 0x2 /* hidden */ | 0x4 /* system */ | 0x20 /* archive */;

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub errors: Vec<String>,
    /// Verify: files read back and found the same as the backup.
    pub verified: u64,
}

/// Restore `snap` into `target`, which must not exist or be empty.
/// `only` restricts it to one file or folder inside the snapshot
/// (a `/`-separated path relative to the snapshot source). With `verify`,
/// every file is read back afterwards and compared with what was written;
/// files that differ are listed as errors.
pub fn restore(
    repo: &Repo,
    snap: &Snapshot,
    target: &Path,
    only: Option<&str>,
    verify: bool,
    progress: &mut dyn FnMut(&Stats, &str),
) -> Result<Stats> {
    if target.exists() && fs::read_dir(target).ctx(target)?.next().is_some() {
        return Err(Error::Invalid(format!(
            "{} is not empty; restore into an empty or new folder",
            target.display()
        )));
    }
    fs::create_dir_all(target).ctx(target)?;

    let only = only.map(|p| p.replace('\\', "/").trim_matches('/').to_string());
    let selected = |e: &Entry| match &only {
        None => true,
        Some(p) => e.path == *p || e.path.starts_with(&format!("{p}/")),
    };

    let mut stats = Stats::default();
    let mut dirs: Vec<(PathBuf, &Entry)> = Vec::new();
    let mut matched = 0usize;
    let mut checks = verify.then(Vec::new);

    for entry in snap.entries.iter().filter(|e| selected(e)) {
        matched += 1;
        let dest = match safe_join(target, &entry.path) {
            Some(d) => d,
            None => {
                stats
                    .errors
                    .push(format!("{}: unsafe path in snapshot, skipped", entry.path));
                continue;
            }
        };
        let result = match entry.kind {
            Kind::Dir => fs::create_dir_all(&dest).ctx(&dest).map(|_| {
                stats.dirs += 1;
                dirs.push((dest.clone(), entry));
            }),
            Kind::File => {
                let mut h = checks.is_some().then(FileHasher::default);
                write_file(repo, entry, &dest, h.as_mut()).map(|_| {
                    stats.files += 1;
                    stats.bytes += entry.size;
                    if let (Some(c), Some(h)) = (checks.as_mut(), h) {
                        c.push(h.finish(&dest, &entry.path));
                    }
                })
            }
        };
        if let Err(e) = result {
            stats.errors.push(e.to_string());
        }
        progress(&stats, &entry.path);
    }

    // Directory times last: creating files inside a folder updates its time.
    for (dest, entry) in dirs.iter().rev() {
        if let Ok(f) = File::options().write(true).open(dest) {
            let _ = f.set_modified(to_system_time(entry.mtime_ns));
        }
        set_attrs(dest, entry.attrs);
    }

    if let Some(c) = checks {
        let r = crate::readback::check_files(&c, &mut |_, _, cur| progress(&stats, cur));
        stats.verified = c.len() as u64 - r.different;
        let more = r.different - r.problems.len() as u64;
        stats.errors.extend(r.problems);
        if more > 0 {
            stats.errors.push(format!("{more} more files read back different"));
        }
    }

    if matched == 0 && only.is_some() {
        return Err(Error::Invalid(format!(
            "'{}' is not in this snapshot",
            only.unwrap_or_default()
        )));
    }
    Ok(stats)
}

pub(crate) fn restore_file(repo: &Repo, entry: &Entry, dest: &Path) -> Result<()> {
    write_file(repo, entry, dest, None)
}

fn write_file(repo: &Repo, entry: &Entry, dest: &Path, mut hash: Option<&mut FileHasher>) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).ctx(parent)?;
    }
    let mut f = File::create(dest).ctx(dest)?;
    let mut written = 0u64;
    for id in &entry.chunks {
        let data = repo.get_chunk(id)?;
        f.write_all(&data).ctx(dest)?;
        if let Some(h) = hash.as_deref_mut() {
            h.update(&data);
        }
        written += data.len() as u64;
    }
    if written != entry.size {
        return Err(Error::Corrupt(format!(
            "{}: restored {written} bytes, expected {}",
            entry.path, entry.size
        )));
    }
    f.set_modified(to_system_time(entry.mtime_ns)).ctx(dest)?;
    drop(f);
    // Last, because read-only would block setting the time.
    set_attrs(dest, entry.attrs);
    Ok(())
}

/// Join a snapshot path onto `base`, refusing anything that could escape it
/// (`..`, absolute paths, drive letters, alternate data streams).
fn safe_join(base: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains(':') || rel.contains('\\') {
        return None;
    }
    let mut out = base.to_path_buf();
    for part in rel.split('/') {
        let mut comps = Path::new(part).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(c)), None) => out.push(c),
            _ => return None,
        }
    }
    Some(out)
}

fn to_system_time(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

fn set_attrs(path: &Path, attrs: u32) {
    let attrs = attrs & RESTORABLE_ATTRS;
    if attrs == 0 {
        return;
    }
    // Called directly, the API stops at 260 characters; the `\\?\` form has
    // no such limit (std's own file calls add it by themselves).
    let wide: Vec<u16> = long_form(path).as_os_str().encode_wide_nul();
    // SAFETY: `wide` is a valid NUL-terminated wide string.
    unsafe {
        SetFileAttributesW(wide.as_ptr(), attrs);
    }
}

/// `C:\a\b` -> `\\?\C:\a\b`, `\\server\share\x` -> `\\?\UNC\server\share\x`,
/// so Windows APIs called directly take paths longer than 260 characters.
/// Paths already in that form are left as they are.
pub fn long_form(path: &Path) -> PathBuf {
    let Ok(abs) = std::path::absolute(path) else {
        return path.to_path_buf();
    };
    let s = abs.to_string_lossy();
    if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        abs
    } else if let Some(rest) = s.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{rest}"))
    } else if s.as_bytes().get(1) == Some(&b':') {
        PathBuf::from(format!(r"\\?\{s}"))
    } else {
        abs
    }
}

trait EncodeWideNul {
    fn encode_wide_nul(&self) -> Vec<u16>;
}

impl EncodeWideNul for std::ffi::OsStr {
    fn encode_wide_nul(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(std::iter::once(0)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::safe_join;
    use std::path::Path;

    #[test]
    fn refuses_escaping_paths() {
        let b = Path::new("X:\\t");
        assert!(safe_join(b, "a/b.txt").is_some());
        for bad in [
            "",
            "../x",
            "a/../../x",
            "C:/x",
            "/abs",
            "a/./b",
            "a\\b",
            "f.txt:stream",
        ] {
            assert!(safe_join(b, bad).is_none(), "{bad}");
        }
    }
}
