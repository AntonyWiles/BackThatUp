//! Backups mounted as drives. `btu mount` starts an elevated background copy
//! of itself (`btu mount-serve`) that serves the disk and keeps it attached;
//! each one is described by a small JSON record in `<job dir>\mounts`, and
//! told to unmount over a loopback socket.
//!
//! The record file is created by the (unelevated) caller and only written
//! to by the elevated server, so the caller can always delete it.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use btu_jobs::Store;
use serde::{Deserialize, Serialize};

use crate::elevate;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Record {
    /// The backup file.
    pub file: PathBuf,
    pub version: u32,
    /// The part mounted (`None`: the version's first volume).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<usize>,
    /// The serving process (0 until it has started).
    pub pid: u32,
    /// "starting", "mounted" or "failed".
    pub state: String,
    /// `E:` once mounted.
    pub letter: String,
    pub error: String,
    /// Where the server listens for "unmount".
    pub port: u16,
    pub token: String,
}

pub fn dir(store: &Store) -> PathBuf {
    store.dir().join("mounts")
}

fn read(path: &Path) -> Option<Record> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn write(path: &Path, r: &Record) -> Result<(), String> {
    // Written in place, not renamed over: the file stays the caller's.
    let text = serde_json::to_string_pretty(r).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

fn alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain process query; the handle is closed.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
        CloseHandle(h);
        ok
    }
}

/// `\\?\C:\p` -> `C:\p`, `\\?\UNC\server\share\p` -> `\\server\share\p`.
fn plain_path(p: &Path) -> PathBuf {
    let s = p.display().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let c = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    c(a) == c(b)
}

/// Mounted backups. Records of servers that are gone are removed.
pub fn list(store: &Store) -> Vec<Record> {
    let Ok(rd) = std::fs::read_dir(dir(store)) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(r) = read(&p) else { continue };
        if r.state == "mounted" && alive(r.pid) {
            out.push(r);
        } else if r.pid != 0 && !alive(r.pid) {
            let _ = std::fs::remove_file(&p);
        }
    }
    out.sort_by(|a, b| a.letter.cmp(&b.letter));
    out
}

/// The mount of part `part` of version `version` of `file`, if any.
pub fn find(store: &Store, file: &Path, version: u32, part: Option<usize>) -> Option<Record> {
    list(store)
        .into_iter()
        .find(|r| r.version == version && r.part == part && same_file(&r.file, file))
}

/// Mount version `version` of `file` and wait until it has a drive letter.
/// Asks Windows for administrator rights unless we have them.
pub fn start(store: &Store, file: &Path, version: u32, part: Option<usize>, trace: Option<&Path>) -> Result<Record, String> {
    if let Some(r) = find(store, file, version, part) {
        return Ok(r);
    }
    let file = std::fs::canonicalize(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let file = plain_path(&file);
    let d = dir(store);
    std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|t| t.as_nanos())
        .unwrap_or(0);
    let rec_path = d.join(format!("{nanos}-{}.json", std::process::id()));
    let rec = Record { file: file.clone(), version, part, state: "starting".into(), ..Record::default() };
    write(&rec_path, &rec)?;
    let mut args = vec![
        "mount-serve".to_string(),
        "--record".into(),
        rec_path.display().to_string(),
        "--version".into(),
        version.to_string(),
        file.display().to_string(),
    ];
    if let Some(p) = part {
        args.push("--part".into());
        args.push(p.to_string());
    }
    if let Some(t) = trace {
        args.push("--trace".into());
        args.push(t.display().to_string());
    }
    let started = if elevate::is_elevated() {
        use std::os::windows::process::CommandExt;
        keep_std_handles();
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        std::env::current_exe()
            .map_err(|e| e.to_string())
            .and_then(|exe| {
                std::process::Command::new(exe)
                    .args(&args)
                    .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| format!("could not start the mount: {e}"))
            })
    } else {
        elevate::start_elevated_hidden(&args)
    };
    if let Err(e) = started {
        let _ = std::fs::remove_file(&rec_path);
        return Err(e);
    }
    let until = Instant::now() + Duration::from_secs(90);
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let r = read(&rec_path).unwrap_or_default();
        match r.state.as_str() {
            "mounted" => return Ok(r),
            "failed" => {
                let _ = std::fs::remove_file(&rec_path);
                return Err(r.error);
            }
            _ => {}
        }
        if r.pid != 0 && !alive(r.pid) {
            let _ = std::fs::remove_file(&rec_path);
            return Err("the mount stopped before the drive appeared".into());
        }
        if Instant::now() > until {
            return Err("timed out waiting for the drive to appear".into());
        }
    }
}

/// Stop our stdin/stdout/stderr from being inherited. The server outlives
/// us, and std passes every inheritable handle to a child: a server holding
/// the pipe of a caller that captures our output (a script, `| more`) keeps
/// that caller waiting until the drive is unmounted.
fn keep_std_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain handle queries; a failure leaves the handle as it was.
        unsafe {
            let h = GetStdHandle(which);
            if !h.is_null() && h as isize != -1 {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Ask the server of `r` to unmount, and wait until it has.
pub fn stop(r: &Record) -> Result<(), String> {
    let mut s = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, r.port).into(), Duration::from_secs(5))
        .map_err(|e| format!("cannot reach the mount of {}: {e}", r.letter))?;
    s.set_read_timeout(Some(Duration::from_secs(60))).map_err(|e| e.to_string())?;
    writeln!(s, "unmount {}", r.token).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line).map_err(|e| e.to_string())?;
    match line.trim() {
        "ok" => Ok(()),
        "" => Err(format!("{}: no answer", r.letter)),
        other => Err(other.trim_start_matches("error: ").to_string()),
    }
}

/// `btu mount-serve`: the elevated server. Mounts, writes the record, then
/// waits to be told to unmount (or for its record to be deleted).
pub fn serve(rec_path: &Path, file: &Path, version: u32, part: Option<usize>, trace: Option<&Path>) -> Result<(), String> {
    let mut rec = read(rec_path).ok_or_else(|| format!("{}: no mount record", rec_path.display()))?;
    rec.pid = std::process::id();
    write(rec_path, &rec)?;
    let fail = |mut rec: Record, e: String| {
        rec.state = "failed".into();
        rec.error = e.clone();
        let _ = write(rec_path, &rec);
        crate::applog::log(&format!("mount {}: {e}", file.display()));
        Err(e)
    };
    if !elevate::is_elevated() {
        return fail(rec, format!("mounting {}", crate::service::NEEDS_ADMIN));
    }
    let control = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
        Ok(l) => l,
        Err(e) => return fail(rec, format!("listening on 127.0.0.1: {e}")),
    };
    let mut mounted = match btu_mount::mount(file, version, part, trace) {
        Ok(m) => m,
        Err(e) => return fail(rec, e),
    };
    let seed = format!("{}{:?}{}", rec_path.display(), Instant::now(), std::process::id());
    rec.token = blake3::hash(seed.as_bytes()).to_hex()[..32].to_string();
    rec.port = control.local_addr().map(|a| a.port()).unwrap_or(0);
    rec.letter = mounted.letter.clone();
    rec.state = "mounted".into();
    write(rec_path, &rec)?;
    crate::applog::log(&format!("mounted {} #{version} on {}", file.display(), rec.letter));

    let _ = control.set_nonblocking(true);
    loop {
        // Told to unmount over the socket, or the record was deleted.
        let mut asked: Option<TcpStream> = None;
        let mut gone = false;
        loop {
            if !rec_path.exists() {
                gone = true;
                break;
            }
            match control.accept() {
                Ok((s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut line = String::new();
                    let _ = BufReader::new(&s).read_line(&mut line);
                    if line.trim() == format!("unmount {}", rec.token) {
                        asked = Some(s);
                        break;
                    }
                    let mut s = s;
                    let _ = writeln!(s, "error: refused");
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
        let r = mounted.unmount();
        crate::applog::log(&match &r {
            Ok(()) => format!("unmounted {} ({})", rec.letter, file.display()),
            Err(e) => format!("unmounting {}: {e}", rec.letter),
        });
        if let Some(mut s) = asked {
            let _ = match &r {
                Ok(()) => writeln!(s, "ok"),
                Err(e) => writeln!(s, "error: {e}"),
            };
        }
        match r {
            Ok(()) => {
                let _ = std::fs::remove_file(rec_path);
                return Ok(());
            }
            // Still mounted: keep serving. A deleted record is written again.
            Err(_) if gone => {
                let _ = write(rec_path, &rec);
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::plain_path;
    use std::path::{Path, PathBuf};

    #[test]
    fn plain_paths() {
        assert_eq!(plain_path(Path::new(r"\\?\C:\a\b.btu")), PathBuf::from(r"C:\a\b.btu"));
        assert_eq!(
            plain_path(Path::new(r"\\?\UNC\192.0.2.1\d$\t c.btu")),
            PathBuf::from(r"\\192.0.2.1\d$\t c.btu")
        );
        assert_eq!(plain_path(Path::new(r"T:\x.btu")), PathBuf::from(r"T:\x.btu"));
    }
}
