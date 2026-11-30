//! Network drives for the service: signing it in to a share, and running a
//! job in a logon session of its own so its drive letters can be mapped
//! without showing up for everyone (see `btu_jobs::netshares`).

use btu_jobs::Job;
use btu_jobs::netshares::{self, Share};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LUID, SetHandleInformation,
};
use windows_sys::Win32::Security::Credentials::{
    CRED_PACK_GENERIC_CREDENTIALS, CRED_TYPE_DOMAIN_PASSWORD, CREDENTIALW, CREDUI_INFOW,
    CREDUIWIN_GENERIC, CredFree, CredPackAuthenticationBufferW, CredReadW,
    CredUIPromptForWindowsCredentialsW, CredUnPackAuthenticationBufferW,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LOGON32_LOGON_NEW_CREDENTIALS, LOGON32_PROVIDER_WINNT50,
    LUID_AND_ATTRIBUTES, LogonUserW, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessAsUserW, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, OpenProcessToken, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
};

use crate::elevate::wide;

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: we own this handle.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn last_error(what: &str) -> String {
    // SAFETY: no preconditions.
    let e = unsafe { GetLastError() };
    format!("{what}: {}", std::io::Error::from_raw_os_error(e as i32))
}

/// `DOMAIN\name` -> (name, DOMAIN); `name@domain` -> (it, none); `name` ->
/// (name, no domain given).
fn split_user(user: &str) -> (String, Option<String>) {
    if let Some((d, n)) = user.split_once('\\') {
        (n.to_string(), Some(d.to_string()))
    } else if user.contains('@') {
        (user.to_string(), None)
    } else {
        (user.to_string(), Some(String::new()))
    }
}

/// Turn on a privilege the service account has (best effort).
fn enable_privilege(name: &str) {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle needs no closing; `token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) } == 0 {
        return;
    }
    let token = Handle(token);
    let mut luid = LUID { LowPart: 0, HighPart: 0 };
    let n = wide(name);
    // SAFETY: `n` is NUL-terminated; `luid` is a valid out pointer.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), n.as_ptr(), &mut luid) } == 0 {
        return;
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
    };
    // SAFETY: `token` is open for adjusting; `tp` is a valid one-entry list.
    unsafe { AdjustTokenPrivileges(token.0, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut()) };
}

/// In the service's own logon session, when `jobs` need drive letters
/// mapped: run this same command again in a logon session of its own (like
/// `runas /netonly`: still LocalSystem here, the stored accounts on the
/// network), and return its exit code. None: carry on here.
///
/// The new process shares our standard handles, so its progress and result
/// lines reach whoever reads ours, and it is killed if we are.
pub fn rerun_in_own_session(jobs: &[Job]) -> Option<Result<i32, String>> {
    if !netshares::in_system_session() {
        return None;
    }
    let shares = netshares::load().unwrap_or_default();
    let needed = netshares::letters_needed(jobs, &shares);
    let first = needed.first()?;
    Some(rerun(first))
}

fn rerun(share: &Share) -> Result<i32, String> {
    let what = "could not start the job in its own logon session";
    let (name, domain) = split_user(&share.user);
    let (wname, wpass) = (wide(&name), wide(&share.password));
    let wdomain = domain.as_deref().map(wide);
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: strings are NUL-terminated and outlive the call. A
    // new-credentials logon copies our token; the account and password are
    // only used on the network and are not checked here.
    let ok = unsafe {
        LogonUserW(
            wname.as_ptr(),
            wdomain.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            wpass.as_ptr(),
            LOGON32_LOGON_NEW_CREDENTIALS,
            LOGON32_PROVIDER_WINNT50,
            &mut token,
        )
    };
    if ok == 0 {
        return Err(last_error(what));
    }
    let token = Handle(token);
    enable_privilege("SeAssignPrimaryTokenPrivilege");
    enable_privilege("SeIncreaseQuotaPrivilege");

    // SAFETY: plain getters; the handles belong to this process.
    let std = unsafe {
        [GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE), GetStdHandle(STD_ERROR_HANDLE)]
    };
    for h in std {
        if !h.is_null() && h as isize != -1 {
            // SAFETY: `h` is one of our standard handles.
            unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        }
    }
    // SAFETY: all-zero is a valid STARTUPINFOW.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESTDHANDLES;
    (si.hStdInput, si.hStdOutput, si.hStdError) = (std[0], std[1], std[2]);
    // The same command line: `btu ... run <job> --progress`.
    // SAFETY: GetCommandLineW returns a NUL-terminated string owned by the process.
    let mut cmd: Vec<u16> = unsafe {
        let p = GetCommandLineW();
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        std::slice::from_raw_parts(p, n + 1).to_vec()
    };
    // SAFETY: all-zero is a valid PROCESS_INFORMATION.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `token` is a primary token; `cmd` is a writable NUL-terminated
    // buffer; `si` and `pi` are valid. A null environment and folder are ours.
    let ok = unsafe {
        CreateProcessAsUserW(
            token.0,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NO_WINDOW | CREATE_SUSPENDED,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(last_error(what));
    }
    let (process, thread) = (Handle(pi.hProcess), Handle(pi.hThread));
    // Kill it with us: if the window stops the job, it kills this process.
    // SAFETY: null attributes and name make an unnamed job object.
    let job = Handle(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) });
    if !job.0.is_null() {
        // SAFETY: all-zero is valid; we set one flag.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `job` and `process` are open; `info` is sized as passed.
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            AssignProcessToJobObject(job.0, process.0);
        }
    }
    // SAFETY: `thread` is the new process's suspended main thread.
    unsafe { ResumeThread(thread.0) };
    // SAFETY: `process` is open.
    unsafe { WaitForSingleObject(process.0, INFINITE) };
    let mut code = 1u32;
    // SAFETY: `process` is open; `code` is a valid out pointer.
    unsafe { GetExitCodeProcess(process.0, &mut code) };
    Ok(code as i32)
}

// ---------------------------------------------------------------- signing in

/// The account saved in this user's Credential Manager for the server of
/// `unc`, to fill in the sign-in prompt.
pub fn saved_user(unc: &str) -> Option<String> {
    let server = unc.trim_start_matches('\\').split('\\').next()?.to_string();
    let target = wide(&server);
    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `target` is NUL-terminated; `cred` is a valid out pointer.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_DOMAIN_PASSWORD, 0, &mut cred) } == 0 || cred.is_null() {
        return None;
    }
    // SAFETY: CredReadW returned a valid credential; freed right after.
    let user = unsafe {
        let p = (*cred).UserName;
        let u = if p.is_null() {
            String::new()
        } else {
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
        };
        CredFree(cred.cast());
        u
    };
    (!user.is_empty()).then_some(user)
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Ask for an account and password for `unc` with the Windows sign-in
/// prompt, in front of `owner`. Ok(None): cancelled.
pub fn prompt(unc: &str, user: Option<&str>, owner: Option<isize>) -> Result<Option<(String, String)>, String> {
    const ERROR_CANCELLED: u32 = 1223;
    let caption = wide("BackThatUp service");
    let message = wide(unc);
    let info = CREDUI_INFOW {
        cbSize: size_of::<CREDUI_INFOW>() as u32,
        hwndParent: owner.map_or(std::ptr::null_mut(), |h| h as *mut _),
        pszMessageText: message.as_ptr(),
        pszCaptionText: caption.as_ptr(),
        hbmBanner: std::ptr::null_mut(),
    };
    // The account, filled in.
    let mut inbuf: Vec<u8> = Vec::new();
    if let Some(u) = user {
        let (wu, empty) = (wide(u), wide(""));
        let mut size = 0u32;
        // SAFETY: a null buffer asks for the size needed.
        unsafe {
            CredPackAuthenticationBufferW(CRED_PACK_GENERIC_CREDENTIALS, wu.as_ptr(), empty.as_ptr(), std::ptr::null_mut(), &mut size)
        };
        inbuf.resize(size as usize, 0);
        // SAFETY: `inbuf` holds `size` bytes.
        let ok = unsafe {
            CredPackAuthenticationBufferW(CRED_PACK_GENERIC_CREDENTIALS, wu.as_ptr(), empty.as_ptr(), inbuf.as_mut_ptr(), &mut size)
        };
        if ok == 0 {
            inbuf.clear();
        }
    }
    let mut package = 0u32;
    let mut out: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut out_size = 0u32;
    // SAFETY: `info` and the strings it points at outlive the call; the in
    // buffer is empty or packed above.
    let err = unsafe {
        CredUIPromptForWindowsCredentialsW(
            &info,
            0,
            &mut package,
            if inbuf.is_empty() { std::ptr::null() } else { inbuf.as_ptr().cast() },
            inbuf.len() as u32,
            &mut out,
            &mut out_size,
            std::ptr::null_mut(),
            CREDUIWIN_GENERIC,
        )
    };
    if err == ERROR_CANCELLED {
        return Ok(None);
    }
    if err != 0 {
        return Err(format!("sign-in prompt: {}", std::io::Error::from_raw_os_error(err as i32)));
    }
    let (mut u, mut d, mut p) = ([0u16; 514], [0u16; 338], [0u16; 514]);
    let (mut ul, mut dl, mut pl) = (u.len() as u32, d.len() as u32, p.len() as u32);
    // SAFETY: `out` holds `out_size` bytes from the prompt; the buffers are
    // sized as passed.
    let ok = unsafe {
        CredUnPackAuthenticationBufferW(0, out, out_size, u.as_mut_ptr(), &mut ul, d.as_mut_ptr(), &mut dl, p.as_mut_ptr(), &mut pl)
    };
    // SAFETY: the prompt allocated `out` with CoTaskMemAlloc; wipe it first.
    unsafe {
        std::ptr::write_bytes(out.cast::<u8>(), 0, out_size as usize);
        CoTaskMemFree(out);
    }
    if ok == 0 {
        return Err(last_error("sign-in prompt"));
    }
    let (user, domain, pass) = (from_wide(&u), from_wide(&d), from_wide(&p));
    p.iter_mut().for_each(|c| *c = 0);
    let user = if domain.is_empty() { user } else { format!("{domain}\\{user}") };
    if user.trim().is_empty() {
        return Err("no account name given".into());
    }
    Ok(Some((user, pass)))
}

/// `T:` or `\\server\share` as typed.
pub fn parse_place(s: &str) -> Result<netshares::Place, String> {
    let t = s.trim().trim_end_matches('\\');
    let mut c = t.chars();
    if let (Some(l), Some(':'), None) = (c.next(), c.next(), c.next())
        && l.is_ascii_alphabetic()
    {
        return Ok(netshares::Place::Letter(l.to_ascii_uppercase()));
    }
    netshares::unc_root(t)
        .map(netshares::Place::Unc)
        .ok_or_else(|| format!("'{s}' is neither a drive letter (T:) nor a share (\\\\server\\share)"))
}

/// The share a drive letter is mapped to here.
pub fn mapped_unc(letter: char) -> Option<String> {
    btu_scan::drives::network_mappings()
        .into_iter()
        .find(|(l, _)| l.eq_ignore_ascii_case(&letter))
        .map(|(_, u)| u)
}

/// Store a sign-in for `letter` / `unc`, asking with the Windows prompt
/// (in front of `owner`) unless `given` has the account and password.
/// Ok(None): cancelled. Needs administrator rights.
pub fn sign_in(
    letter: Option<char>,
    unc: &str,
    given: Option<(String, String)>,
    owner: Option<isize>,
) -> Result<Option<String>, String> {
    if netshares::unc_root(unc).is_none() {
        return Err(format!("'{unc}' is not a share (\\\\server\\share)"));
    }
    // Fail before asking for a password if it couldn't be stored.
    let stored = netshares::load()?;
    let (user, password) = match given {
        Some(g) => g,
        None => {
            let place = letter.map_or_else(|| netshares::Place::Unc(netshares::unc_root(unc).unwrap_or_default()), netshares::Place::Letter);
            let hint = netshares::find(&stored, &place).map(|s| s.user.clone()).or_else(|| saved_user(unc));
            match prompt(unc, hint.as_deref(), owner)? {
                Some(c) => c,
                None => return Ok(None),
            }
        }
    };
    let share = Share { letter, unc: unc.trim_end_matches('\\').to_string(), user, password };
    let shown = format!("{} as {}", share.shown(), share.user);
    netshares::put(share)?;
    Ok(Some(shown))
}

/// The shares the jobs use that the service has no sign-in for: (letter, share).
/// Letters are looked up in this session's mapped drives.
pub fn unsigned(jobs: &[Job], stored: &[Share]) -> Vec<(Option<char>, String)> {
    used(jobs)
        .into_iter()
        .filter(|(l, u)| {
            let place = match l {
                Some(l) => netshares::Place::Letter(*l),
                None => netshares::Place::Unc(netshares::unc_root(u).unwrap_or_default()),
            };
            netshares::find(stored, &place).is_none()
        })
        .collect()
}

/// Every network share enabled jobs use: (letter, share). Letters that
/// aren't network drives here are left out.
pub fn used(jobs: &[Job]) -> Vec<(Option<char>, String)> {
    let maps = btu_scan::drives::network_mappings();
    let mut out: Vec<(Option<char>, String)> = Vec::new();
    for j in jobs.iter().filter(|j| j.enabled) {
        for p in netshares::places(j) {
            let item = match p {
                netshares::Place::Letter(l) => match maps.iter().find(|(m, _)| *m == l) {
                    Some((_, u)) => (Some(l), u.clone()),
                    None => continue,
                },
                netshares::Place::Unc(root) => (None, root),
            };
            let dup = out.iter().any(|(l, u)| match (l, item.0) {
                (Some(a), Some(b)) => *a == b,
                (None, None) => u.eq_ignore_ascii_case(&item.1),
                _ => false,
            });
            if !dup {
                out.push(item);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names() {
        assert_eq!(split_user(r"PC\bob"), ("bob".into(), Some("PC".into())));
        assert_eq!(split_user("bob@corp.example"), ("bob@corp.example".into(), None));
        assert_eq!(split_user("bob"), ("bob".into(), Some(String::new())));
    }

    #[test]
    fn places_typed() {
        assert_eq!(parse_place("t:").unwrap(), netshares::Place::Letter('T'));
        assert_eq!(parse_place(r"T:\").unwrap(), netshares::Place::Letter('T'));
        assert_eq!(parse_place(r"\\NAS\b$\").unwrap(), netshares::Place::Unc(r"\\nas\b$".into()));
        assert!(parse_place(r"C:\x").is_err());
    }
}
