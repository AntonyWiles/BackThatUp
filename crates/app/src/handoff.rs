//! `btu open` hands its request to a window that is already open, instead
//! of starting a second one (so Win+E opens a tab, not another program).
//!
//! The open window listens on a named pipe whose name comes from this
//! user's account and the settings folder, so only a window using the same
//! settings answers. Only this user (and SYSTEM) may connect, and the pipe
//! is marked medium integrity so a normal `btu open` can reach a window
//! running as administrator. The request is one line: the folder to open,
//! or nothing for Home.

use std::path::Path;
use std::sync::mpsc::{Receiver, channel};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
    WriteFile,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::elevate::wide;

/// Longest request read (a path, with room to spare).
const MAX: usize = 64 * 1024;

/// This user's SID, as text (`S-1-5-21-...`).
fn user_sid() -> Option<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo-handle is always valid; `token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut buf = vec![0u64; 64];
    let mut len = 0u32;
    // SAFETY: `buf` is 512 bytes, 8-aligned, enough for a TOKEN_USER.
    let ok = unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), 512, &mut len) };
    // SAFETY: opened above.
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return None;
    }
    // SAFETY: filled in as a TOKEN_USER above.
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: the SID points into `buf`; `text` gets a LocalAlloc'd string.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
        return None;
    }
    // SAFETY: `text` is NUL-terminated.
    let s = unsafe {
        let n = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, n))
    };
    // SAFETY: allocated by ConvertSidToStringSidW.
    unsafe { LocalFree(text.cast()) };
    Some(s)
}

/// A stable hash (FNV-1a), so every copy of the program agrees on it.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// The pipe for windows using the settings in `dir`, for user `sid`.
pub fn pipe_name(sid: &str, dir: &Path) -> String {
    let d = dir.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    format!(r"\\.\pipe\btu-open-{sid}-{:016x}", fnv(&d))
}

fn own_pipe(dir: &Path) -> Option<String> {
    user_sid().map(|sid| pipe_name(&sid, dir))
}

/// The request's text: the folder, or empty for Home.
pub fn request(folder: Option<&str>) -> String {
    format!("{}\n", folder.unwrap_or("").trim())
}

/// What a request asks for (None: Home).
pub fn parse(line: &str) -> Option<String> {
    let t = line.trim_end_matches(['\r', '\n']).trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Send `folder` (None: Home) to the open window using the settings in
/// `dir`. Ok(false): no window is open.
pub fn send(dir: &Path, folder: Option<&str>) -> Result<bool, String> {
    let Some(name) = own_pipe(dir) else { return Ok(false) };
    send_to(&name, &request(folder))
}

fn send_to(name: &str, req: &str) -> Result<bool, String> {
    let w = wide(name);
    let mut h = INVALID_HANDLE_VALUE;
    for _ in 0..5 {
        // SAFETY: `w` is NUL-terminated.
        h = unsafe {
            CreateFileW(w.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
        };
        if h != INVALID_HANDLE_VALUE {
            break;
        }
        // SAFETY: plain call.
        if unsafe { GetLastError() } != ERROR_PIPE_BUSY {
            return Ok(false);
        }
        // SAFETY: `w` is NUL-terminated.
        unsafe { WaitNamedPipeW(w.as_ptr(), 1000) };
    }
    if h == INVALID_HANDLE_VALUE {
        return Err("the open window is busy".into());
    }
    // Let the window come to the front: this process was started by a key
    // press, so it may hand that on.
    let mut pid = 0u32;
    // SAFETY: `h` is an open pipe; `pid` is a valid out pointer.
    if unsafe { GetNamedPipeServerProcessId(h, &mut pid) } != 0 {
        // SAFETY: plain call.
        unsafe { AllowSetForegroundWindow(pid) };
    }
    let r = (|| {
        write_all(h, req.as_bytes())?;
        let reply = read_line(h)?;
        if reply.trim() == "ok" { Ok(true) } else { Err(format!("the open window answered '{}'", reply.trim())) }
    })();
    // SAFETY: opened above.
    unsafe { CloseHandle(h) };
    r
}

fn write_all(h: HANDLE, mut data: &[u8]) -> Result<(), String> {
    while !data.is_empty() {
        let mut n = 0u32;
        // SAFETY: `data` is valid for its length; `h` is an open pipe.
        if unsafe { WriteFile(h, data.as_ptr(), data.len() as u32, &mut n, std::ptr::null_mut()) } == 0 || n == 0 {
            return Err(format!("pipe: {}", std::io::Error::last_os_error()));
        }
        data = &data[n as usize..];
    }
    Ok(())
}

/// Read up to the first newline (or the end, or `MAX` bytes).
fn read_line(h: HANDLE) -> Result<String, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while out.len() < MAX && !out.contains(&b'\n') {
        let mut n = 0u32;
        // SAFETY: `buf` is valid for its length; `h` is an open pipe.
        if unsafe { ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut n, std::ptr::null_mut()) } == 0 || n == 0 {
            if out.is_empty() {
                return Err(format!("pipe: {}", std::io::Error::last_os_error()));
            }
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Listen for `btu open` requests for windows using the settings in `dir`.
/// Each request (None: Home) arrives on the receiver, after which `wake` is
/// called. None when another window already listens (or the pipe can't be
/// made).
pub fn serve(dir: &Path, wake: impl Fn() + Send + 'static) -> Option<Receiver<Option<String>>> {
    let sid = user_sid()?;
    serve_on(&pipe_name(&sid, dir), &sid, wake)
}

fn serve_on(name: &str, sid: &str, wake: impl Fn() + Send + 'static) -> Option<Receiver<Option<String>>> {
    // Only this user and SYSTEM; medium integrity so a normal process can
    // reach an elevated window.
    let sddl = wide(format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)S:(ML;;NW;;;ME)"));
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `sd` gets a LocalAlloc'd descriptor.
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) }
        == 0
    {
        return None;
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let w = wide(name);
    // SAFETY: `w` is NUL-terminated and `sa` points at a valid descriptor.
    let h = unsafe {
        CreateNamedPipeW(
            w.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            &sa,
        )
    };
    // SAFETY: allocated above; the pipe keeps its own copy.
    unsafe { LocalFree(sd) };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let (tx, rx) = channel();
    let h = h as usize;
    std::thread::Builder::new()
        .name("btu-open".into())
        .spawn(move || {
            let h = h as HANDLE;
            loop {
                // SAFETY: `h` is our pipe; this blocks until a client comes.
                let ok = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0
                    || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                if ok && let Ok(line) = read_line(h) {
                    let gone = tx.send(parse(&line)).is_err();
                    wake();
                    let _ = write_all(h, b"ok\n");
                    // SAFETY: `h` is connected.
                    unsafe { FlushFileBuffers(h) };
                    if gone {
                        // SAFETY: plain calls on our pipe.
                        unsafe {
                            DisconnectNamedPipe(h);
                            CloseHandle(h);
                        }
                        return;
                    }
                }
                // SAFETY: `h` is our pipe.
                unsafe { DisconnectNamedPipe(h) };
            }
        })
        .ok()?;
    Some(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        assert_eq!(parse(&request(None)), None);
        assert_eq!(parse(&request(Some(r"C:\Users\me\Documents"))).as_deref(), Some(r"C:\Users\me\Documents"));
        assert_eq!(parse("  \r\n"), None);
    }

    #[test]
    fn name_follows_user_and_settings_folder() {
        let a = pipe_name("S-1-5-21-1", Path::new(r"C:\x\btu"));
        assert_eq!(a, pipe_name("S-1-5-21-1", Path::new(r"C:\X\BTU\")));
        assert_ne!(a, pipe_name("S-1-5-21-2", Path::new(r"C:\x\btu")));
        assert_ne!(a, pipe_name("S-1-5-21-1", Path::new(r"C:\y\btu")));
        assert!(a.starts_with(r"\\.\pipe\btu-open-S-1-5-21-1-"));
    }

    #[test]
    fn hands_requests_to_the_listener() {
        let sid = user_sid().expect("user SID");
        let name = format!(r"\\.\pipe\btu-open-test-{}", std::process::id());
        let woke = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w2 = woke.clone();
        let rx = serve_on(&name, &sid, move || {
            w2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .expect("listening");
        // A second listener on the same name is refused.
        assert!(serve_on(&name, &sid, || {}).is_none());
        assert!(send_to(&name, &request(Some(r"C:\Users\me\Music"))).unwrap());
        assert_eq!(rx.recv().unwrap().as_deref(), Some(r"C:\Users\me\Music"));
        assert!(send_to(&name, &request(None)).unwrap());
        assert_eq!(rx.recv().unwrap(), None);
        assert_eq!(woke.load(std::sync::atomic::Ordering::SeqCst), 2);
        // Nobody listening on another name.
        assert!(!send_to(&format!("{name}-none"), &request(None)).unwrap());
    }
}
