//! Running as administrator: check whether we are, and start an elevated
//! copy of ourselves (the Windows "Run as administrator" prompt).

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError, HANDLE};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};

/// UTF-16, NUL-terminated.
pub(crate) fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Is this process running with administrator rights (an elevated token)?
pub fn is_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo-handle from GetCurrentProcess is always valid;
    // `token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    // SAFETY: `elev` is a TOKEN_ELEVATION of the size passed; `token` is open.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    // SAFETY: we opened `token` above.
    unsafe { CloseHandle(token) };
    ok != 0 && elev.TokenIsElevated != 0
}

/// Quote one argument so CommandLineToArgvW (and Rust's std::env::args)
/// gives it back unchanged.
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return a.to_string();
    }
    let mut out = String::from('"');
    let mut slashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// Start this program again as administrator with `args` (Windows asks the
/// user first). Ok means the elevated copy started, so the caller should
/// exit; Err says why not (for example, the user said no).
pub fn relaunch_elevated(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("could not find this program's file: {e}"))?;
    let mut args = args.to_vec();
    args.extend(net_drive_args());
    run_as_admin(&exe, &args, 1)
}

/// Start this program as administrator with `args`, with no window
/// (Windows asks the user first). Ok: it started.
pub fn start_elevated_hidden(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("could not find this program's file: {e}"))?;
    let mut args = args.to_vec();
    args.extend(net_drive_args());
    run_as_admin(&exe, &args, 0)
}

/// The elevated copy runs in its own logon session and can't see drives
/// mapped in ours (a NAS on T:, say), so we tell it which ones to map again.
pub const NET_DRIVE: &str = "--net-drive=";

fn net_drive_args() -> Vec<String> {
    if is_elevated() {
        return Vec::new();
    }
    btu_scan::drives::network_mappings()
        .into_iter()
        .map(|(letter, unc)| format!("{NET_DRIVE}{letter}:={unc}"))
        .collect()
}

/// Drives `--net-drive=` asked for that couldn't be mapped silently yet.
static PENDING: std::sync::Mutex<Vec<(char, String)>> = std::sync::Mutex::new(Vec::new());
/// A drive was mapped after the window read the drive list.
static MAPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Take the `--net-drive=` arguments out of `args` and map those drives
/// here with saved credentials, waiting a few seconds at most. Those that
/// need a password wait for the window ([`map_pending`]).
pub fn take_net_drives(args: &mut Vec<String>) {
    let wanted: Vec<(char, String)> = args
        .iter()
        .filter_map(|a| a.strip_prefix(NET_DRIVE))
        .filter_map(|v| {
            let (l, unc) = v.split_once(":=")?;
            let mut c = l.chars();
            let letter = c.next().filter(|_| c.next().is_none())?;
            Some((letter, unc.to_string()))
        })
        .collect();
    args.retain(|a| !a.starts_with(NET_DRIVE));
    if wanted.is_empty() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (letter, unc) in wanted {
            match btu_scan::drives::reconnect(letter, &unc, None) {
                Ok(()) => {
                    crate::applog::log(&format!("mapped {letter}: to {unc}"));
                    MAPPED.store(true, std::sync::atomic::Ordering::Release);
                }
                Err(e) => {
                    crate::applog::log(&format!("{e} (will ask for a password)"));
                    PENDING.lock().expect("pending lock").push((letter, unc));
                }
            }
        }
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
}

/// Once the window is up: map the drives that need a password, with the
/// Windows sign-in prompt in front of `hwnd`.
pub fn map_pending(hwnd: isize) {
    std::thread::spawn(move || {
        let pending = std::mem::take(&mut *PENDING.lock().expect("pending lock"));
        for (letter, unc) in pending {
            match btu_scan::drives::reconnect(letter, &unc, Some(hwnd)) {
                Ok(()) => {
                    crate::applog::log(&format!("mapped {letter}: to {unc}"));
                    MAPPED.store(true, std::sync::atomic::Ordering::Release);
                }
                Err(e) => crate::applog::log(&e),
            }
        }
    });
}

/// True once if a drive was mapped since the last call.
pub fn drives_mapped() -> bool {
    MAPPED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

fn run_as_admin(exe: &Path, args: &[String], show: i32) -> Result<(), String> {
    let params = args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
    let verb = wide("runas");
    let file = wide(exe);
    let params = wide(&params);
    let dir = std::env::current_dir().ok().map(wide);
    // SAFETY: an all-zero SHELLEXECUTEINFOW is a valid "nothing set" value.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.lpDirectory = dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr());
    info.nShow = show; // SW_SHOWNORMAL (1) or SW_HIDE (0)
    // SAFETY: every string pointer in `info` outlives the call.
    if unsafe { ShellExecuteExW(&mut info) } != 0 {
        return Ok(());
    }
    // SAFETY: no preconditions.
    let err = unsafe { GetLastError() };
    if err == ERROR_CANCELLED {
        Err("declined: administrator rights were not given (the Windows prompt was cancelled)".into())
    } else {
        Err(format!(
            "could not start as administrator: {}",
            std::io::Error::from_raw_os_error(err as i32)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r"C:\Program Files\x"), r#""C:\Program Files\x""#);
        assert_eq!(quote_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
    }
}
