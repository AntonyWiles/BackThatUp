//! Folder walking, safe copying and path checks shared by mirror and sync.

use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use btu_core::Ignore;
use btu_core::backup::mtime_ns;

use crate::options::{Compare, CopyOpts};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_READONLY: u32 = 0x1;

pub use btu_core::backup::RACY_WINDOW_NS;

/// Folder names mirror and sync keep for themselves.
pub const RESERVED: [&str; 2] = [".btu-deleted", ".btu-sync"];

/// Now, as nanoseconds since the Unix epoch (the unit of `Meta::mtime_ns`).
pub fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// BLAKE3 of a file's bytes as hex, read in a stream. `None` if unreadable.
pub fn hash_file(path: &Path) -> Option<String> {
    let f = fs::File::open(path).ok()?;
    let mut h = blake3::Hasher::new();
    h.update_reader(f).ok()?;
    Some(h.finalize().to_hex().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Meta {
    pub dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
}

impl Meta {
    pub(crate) fn of(md: &Metadata) -> Meta {
        Meta {
            dir: md.is_dir(),
            size: if md.is_dir() { 0 } else { md.len() },
            mtime_ns: mtime_ns(md),
        }
    }

    /// Modified safely before `racy_from` (the last run's start, less
    /// [`RACY_WINDOW_NS`]), so its size and time can stand for its content.
    /// A file modified later may have been rewritten at the same size within
    /// one clock tick of being copied, keeping the time it was copied with.
    pub fn settled(&self, racy_from: i64) -> bool {
        self.mtime_ns < racy_from
    }

    /// Same content as far as size and time can tell. Allows the 2-second
    /// time granularity of FAT/exFAT drives. Only trust this for files that
    /// are also [`settled`](Meta::settled).
    pub fn same(&self, o: &Meta) -> bool {
        self.same_with(o, &Compare::default())
    }

    /// [`Meta::same`], with the time differences `c` allows.
    pub fn same_with(&self, o: &Meta, c: &Compare) -> bool {
        if self.dir || o.dir {
            return self.dir == o.dir;
        }
        self.size == o.size && c.same_time(self.mtime_ns, o.mtime_ns)
    }
}

/// One side of a mirror or sync: every file and folder, keyed by the
/// lowercased relative path (Windows names are case-insensitive), with the
/// name as it is really spelled.
#[derive(Debug, Default)]
pub struct Tree {
    pub entries: BTreeMap<String, (String, Meta)>,
    pub errors: Vec<String>,
    pub excluded: u64,
}

pub fn walk(root: &Path, ignore: &Ignore) -> Result<Tree, String> {
    let md = fs::metadata(root).map_err(|e| format!("{}: {e}", root.display()))?;
    if !md.is_dir() {
        return Err(format!("{} is not a folder", root.display()));
    }
    let mut t = Tree::default();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel_dir)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                t.errors.push(format!("{}: {e}", dir.display()));
                continue;
            }
        };
        for ent in rd {
            let (path, md) = match ent.and_then(|e| e.metadata().map(|m| (e.path(), m))) {
                Ok(x) => x,
                Err(e) => {
                    t.errors.push(format!("{}: {e}", dir.display()));
                    continue;
                }
            };
            if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                t.errors.push(format!(
                    "{}: name is not valid Unicode, skipped",
                    path.display()
                ));
                continue;
            };
            if rel_dir.is_empty() && RESERVED.iter().any(|r| name.eq_ignore_ascii_case(r)) {
                continue;
            }
            let rel = if rel_dir.is_empty() {
                name.to_string()
            } else {
                format!("{rel_dir}/{name}")
            };
            if ignore.excluded(&rel, md.is_dir(), md.len()) {
                t.excluded += 1;
                continue;
            }
            if md.is_dir() {
                stack.push((path, rel.clone()));
            }
            t.entries.insert(rel.to_lowercase(), (rel, Meta::of(&md)));
        }
    }
    Ok(t)
}

/// Do two files hold exactly the same bytes? `false` if either can't be read.
pub fn same_content(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let mut ba = vec![0u8; 1 << 16];
    let mut bb = vec![0u8; 1 << 16];
    loop {
        let Ok(n) = fa.read(&mut ba) else {
            return false;
        };
        if n == 0 {
            return matches!(fb.read(&mut bb[..1]), Ok(0));
        }
        if fb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}

/// `rel` (`/`-separated) under `root`.
pub fn join(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split('/') {
        p.push(part);
    }
    p
}

fn clear_readonly(path: &Path) {
    if let Ok(md) = fs::symlink_metadata(path)
        && md.file_attributes() & FILE_ATTRIBUTE_READONLY != 0
    {
        let mut perm = md.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = fs::set_permissions(path, perm);
    }
}

/// Copy a file, keeping its modified time and attributes. Written to a
/// temporary name first, so an interrupted copy never leaves a half-written
/// file under the real name. Overwrites read-only targets.
pub fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".btu-tmp");
    let tmp = PathBuf::from(tmp);
    clear_readonly(&tmp);
    let _ = fs::remove_file(&tmp);
    // CopyFileEx underneath: keeps the modified time and attributes.
    fs::copy(src, &tmp).map_err(|e| format!("{}: {e}", src.display()))?;
    clear_readonly(dst);
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", dst.display())
    })
}

pub fn remove_file(path: &Path) -> Result<(), String> {
    clear_readonly(path);
    fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Do `f`, trying again `o.retries` times, `o.retry_wait` seconds apart,
/// while it fails (a file another program has locked).
pub fn retry<T>(o: &CopyOpts, mut f: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let mut left = o.retries;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if left == 0 => return Err(e),
            Err(_) => {
                left -= 1;
                std::thread::sleep(std::time::Duration::from_secs(u64::from(o.retry_wait)));
            }
        }
    }
}

/// [`copy_file`] as `o` says: with retries, and what to carry over.
pub fn copy_file_with(src: &Path, dst: &Path, o: &CopyOpts) -> Result<(), String> {
    retry(o, || copy_file(src, dst))?;
    finish_copy(src, dst, o)
}

/// [`remove_file`] with retries.
pub fn remove_file_with(path: &Path, o: &CopyOpts) -> Result<(), String> {
    retry(o, || remove_file(path))
}

/// [`move_to`] with retries.
pub fn move_to_with(path: &Path, trash: &Path, rel: &str, o: &CopyOpts) -> Result<(), String> {
    retry(o, || move_to(path, trash, rel))
}

/// After a copy: drop the attributes, set the created time and copy the
/// permissions, as `o` asks.
fn finish_copy(src: &Path, dst: &Path, o: &CopyOpts) -> Result<(), String> {
    let err = |what: &str, e: String| format!("{}: copied, but {what}: {e}", dst.display());
    if o.created {
        let created = fs::metadata(src).and_then(|m| m.created()).map_err(|e| err("no created time", e.to_string()))?;
        set_created(dst, created).map_err(|e| err("the created time could not be set", e))?;
    }
    if o.permissions {
        copy_permissions(src, dst).map_err(|e| err("the permissions could not be copied", e))?;
    }
    if !o.attributes {
        const NORMAL: u32 = 0x80;
        let w = wide_path(dst);
        // SAFETY: NUL-terminated path.
        if unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(w.as_ptr(), NORMAL) } == 0 {
            return Err(err("its attributes could not be cleared", std::io::Error::last_os_error().to_string()));
        }
    }
    Ok(())
}

fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn set_created(p: &Path, t: std::time::SystemTime) -> Result<(), String> {
    use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    let f = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .open(p)
        .map_err(|e| e.to_string())?;
    f.set_times(fs::FileTimes::new().set_created(t)).map_err(|e| e.to_string())
}

/// Give `dst` the access list (DACL) of `src`, and whether it inherits.
pub fn copy_permissions(src: &Path, dst: &Path) -> Result<(), String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    let ws = wide_path(src);
    let wd = wide_path(dst);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: valid NUL-terminated path; out-pointers reference locals.
    let r = unsafe {
        GetNamedSecurityInfoW(
            ws.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if r != 0 {
        return Err(std::io::Error::from_raw_os_error(r as i32).to_string());
    }
    let mut control = 0u16;
    let mut rev = 0u32;
    // SAFETY: `sd` came from GetNamedSecurityInfoW.
    unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut rev) };
    let inherit = if control & SE_DACL_PROTECTED != 0 {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    // SAFETY: `dacl` points into `sd`, which is alive until LocalFree.
    let r = unsafe {
        SetNamedSecurityInfoW(
            wd.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | inherit,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    // SAFETY: allocated by GetNamedSecurityInfoW.
    unsafe { LocalFree(sd) };
    if r != 0 {
        return Err(std::io::Error::from_raw_os_error(r as i32).to_string());
    }
    Ok(())
}

/// Move a file into `trash` (keeping its relative path), for mirror's
/// "keep deleted files" option.
pub fn move_to(path: &Path, trash: &Path, rel: &str) -> Result<(), String> {
    let dest = join(trash, rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::rename(path, &dest).map_err(|e| format!("{}: {e}", path.display()))
}

/// Delete a folder and everything in it, clearing read-only attributes if
/// that is what stops it.
pub fn remove_tree(path: &Path) -> Result<(), String> {
    if fs::remove_dir_all(path).is_ok() || !path.exists() {
        return Ok(());
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(d) = stack.pop() {
        clear_readonly(&d);
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                match e.file_type() {
                    Ok(t) if t.is_dir() => stack.push(p),
                    _ => clear_readonly(&p),
                }
            }
        }
    }
    fs::remove_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Seconds since 1970-01-01 00:00 of a local calendar time, as if it were
/// UTC: good for comparing local times with each other.
pub(crate) fn naive_secs(l: &btu_core::time::Local) -> i64 {
    l.days() * 86_400 + l.hour as i64 * 3600 + l.minute as i64 * 60 + l.second as i64
}

/// The Unix time that is `l` in the local time zone.
pub(crate) fn local_to_unix(l: &btu_core::time::Local) -> Option<u64> {
    let want = naive_secs(l);
    let mut u = want;
    for _ in 0..4 {
        let got = naive_secs(&btu_core::time::Local::of(u.max(0) as u64)?);
        if got == want {
            break;
        }
        u += want - got;
    }
    u.try_into().ok()
}

/// A local time from its parts, if they make a plausible date.
pub(crate) fn local(y: u16, mo: u16, d: u16, h: u16, mi: u16, s: u16) -> Option<btu_core::time::Local> {
    ((1970..=9999).contains(&y)
        && (1..=12).contains(&mo)
        && (1..=31).contains(&d)
        && h < 24
        && mi < 60
        && s < 62)
        .then_some(btu_core::time::Local {
            year: y,
            month: mo,
            day: d,
            hour: h,
            minute: mi,
            second: s,
        })
}

/// Remove `rel` folders that are now empty, deepest first.
pub fn remove_empty_dirs(root: &Path, mut rels: Vec<String>) -> Vec<String> {
    rels.sort_by_key(|r| std::cmp::Reverse(r.matches('/').count()));
    let mut errors = Vec::new();
    for rel in rels {
        let p = join(root, &rel);
        let empty = fs::read_dir(&p)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
        if empty && let Err(e) = fs::remove_dir(&p) {
            errors.push(format!("{}: {e}", p.display()));
        }
    }
    errors
}

fn normal(p: &Path) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy().replace('/', "\\").to_lowercase();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
    s.trim_end_matches('\\').to_string()
}

/// Are `a` and `b` the same folder (ignoring case and a trailing `\`)?
pub fn same(a: &Path, b: &Path) -> bool {
    normal(a) == normal(b)
}

/// Is `a` the same as, or inside, `b`?
pub fn inside(a: &Path, b: &Path) -> bool {
    let (a, b) = (normal(a), normal(b));
    a == b || a.starts_with(&format!("{b}\\"))
}

/// Refuse mirror/sync pairs that would destroy data: the same folder,
/// one inside the other, a drive root or a system folder as destination.
pub fn check_pair(src: &Path, dst: &Path) -> Result<(), String> {
    if inside(dst, src) || inside(src, dst) {
        return Err(format!(
            "{} and {} overlap; source and destination must be separate folders",
            src.display(),
            dst.display()
        ));
    }
    let d = normal(dst);
    if d.len() <= 2 || !d.contains('\\') {
        return Err(format!(
            "{} is a whole drive; use a folder on it, because a mirror deletes \
             everything in the destination that isn't in the source",
            dst.display()
        ));
    }
    let sys = |var: &str| std::env::var_os(var).map(|v| normal(Path::new(&v)));
    for var in [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ] {
        if let Some(s) = sys(var)
            && (d == s || inside(Path::new(&s), dst) || inside(dst, Path::new(&s)))
        {
            return Err(format!("{} is a system folder", dst.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_and_system_checks() {
        assert!(inside(Path::new(r"D:\a\b"), Path::new(r"d:\A")));
        assert!(!inside(Path::new(r"D:\ab"), Path::new(r"D:\a")));
        assert!(check_pair(Path::new(r"D:\a"), Path::new(r"E:\b")).is_ok());
        assert!(check_pair(Path::new(r"D:\a"), Path::new(r"D:\a\b")).is_err());
        assert!(check_pair(Path::new(r"D:\a\b"), Path::new(r"D:\a")).is_err());
        assert!(check_pair(Path::new(r"D:\a"), Path::new(r"E:\")).is_err());
        assert!(check_pair(Path::new(r"D:\a"), Path::new(r"C:\Windows\x")).is_err());
    }

    #[test]
    fn fat_time_tolerance() {
        let a = Meta {
            dir: false,
            size: 5,
            mtime_ns: 1_000_000_000_123,
        };
        let fat = Meta {
            mtime_ns: 1_002_000_000_000,
            ..a
        };
        let ntfs = Meta {
            mtime_ns: 1_001_000_000_456,
            ..a
        };
        assert!(a.same(&fat));
        assert!(!a.same(&ntfs));
        assert!(!a.same(&Meta { size: 6, ..a }));
    }
}
