//! Network shares the service signs in to by itself.
//!
//! The service runs as LocalSystem. It sees neither the drive letters a
//! signed-in user mapped (a NAS on T:, say) nor the passwords saved in that
//! user's Credential Manager. So each share a job uses gets an entry here:
//! the drive letter (if the job names it by one), the share, and an account
//! and password for it.
//!
//! The list is one LSA secret, the store Windows keeps service passwords in:
//! encrypted on disk, readable only by LocalSystem and administrators.
//!
//! Before a job runs, [`connect`] maps the job's missing drive letters and
//! signs in to its `\\server\share` paths with what is stored. Mapping a
//! letter in LocalSystem's own logon session would show it to every user, so
//! there the job first moves to a logon session of its own (see
//! `btu run`); [`needs_own_session`] says when.

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows_sys::Win32::NetworkManagement::WNet::{
    CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection2W,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING, LsaClose, LsaFreeMemory,
    LsaNtStatusToWinError, LsaOpenPolicy, LsaRetrievePrivateData, LsaStorePrivateData,
    POLICY_CREATE_SECRET, POLICY_GET_PRIVATE_INFORMATION,
};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::config::{Job, Kind};

/// One share and how the service signs in to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    /// The drive letter jobs name it by, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub letter: Option<char>,
    /// `\\server\share` (or a folder in it, as a letter can be mapped to).
    pub unc: String,
    /// `DOMAIN\name`, `PC\name`, `name@domain` or `name`.
    pub user: String,
    pub password: String,
}

impl Share {
    /// `T:` or the share, for messages.
    pub fn shown(&self) -> String {
        match self.letter {
            Some(l) => format!("{l}: ({})", self.unc),
            None => self.unc.clone(),
        }
    }
}

/// Where a job's path lives: a drive letter or a `\\server\share`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Letter(char),
    Unc(String),
}

/// `\\server\share` of a UNC path, lowercased; None for other paths.
pub fn unc_root(path: &str) -> Option<String> {
    let p = path.replace('/', "\\");
    let rest = p.strip_prefix(r"\\")?;
    if rest.starts_with(r"?\") || rest.starts_with(r".\") {
        return None;
    }
    let mut it = rest.split('\\').filter(|s| !s.is_empty());
    let (server, share) = (it.next()?, it.next()?);
    Some(format!(r"\\{server}\{share}").to_lowercase())
}

fn letter_of(path: &str) -> Option<char> {
    let mut c = path.chars();
    let l = c.next()?;
    (l.is_ascii_alphabetic() && c.next() == Some(':')).then(|| l.to_ascii_uppercase())
}

/// The drive letters and shares `job` reads or writes.
pub fn places(job: &Job) -> Vec<Place> {
    let mut paths: Vec<&str> = Vec::new();
    if job.kind != Kind::Partition {
        paths.extend(job.sources.iter().map(String::as_str));
    }
    paths.push(&job.destination);
    let mut out: Vec<Place> = Vec::new();
    for p in paths {
        let place = match (letter_of(p), unc_root(p)) {
            (Some(l), _) => Place::Letter(l),
            (None, Some(u)) => Place::Unc(u),
            _ => continue,
        };
        if !out.contains(&place) {
            out.push(place);
        }
    }
    out
}

/// Is drive `letter:` there for this process?
pub fn drive_present(letter: char) -> bool {
    let i = letter.to_ascii_uppercase() as u8 - b'A';
    // SAFETY: no arguments.
    i < 26 && unsafe { GetLogicalDrives() } & (1 << i) != 0
}

/// The stored share for `place`: by letter, or by the share a UNC path is on.
pub fn find<'a>(shares: &'a [Share], place: &Place) -> Option<&'a Share> {
    match place {
        Place::Letter(l) => shares.iter().find(|s| s.letter == Some(*l)),
        Place::Unc(root) => shares
            .iter()
            .find(|s| unc_root(&s.unc).as_deref() == Some(root.as_str())),
    }
}

// ---------------------------------------------------------------- the store

/// The LSA secret's name. `L$` keeps it on this PC. Test services
/// (`BTU_SERVICE_NAME`) get their own.
fn secret_name() -> String {
    match std::env::var("BTU_SERVICE_NAME") {
        Ok(n) if !n.trim().is_empty() && n != "BackThatUp" => format!("L$BackThatUp_shares_{n}"),
        _ => "L$BackThatUp_shares".into(),
    }
}

struct Policy(LSA_HANDLE);

impl Drop for Policy {
    fn drop(&mut self) {
        // SAFETY: we own this open policy handle.
        unsafe { LsaClose(self.0) };
    }
}

fn nt_error(what: &str, status: i32) -> String {
    // SAFETY: plain conversion.
    let code = unsafe { LsaNtStatusToWinError(status) };
    if code == 5 {
        format!("{what}: needs administrator rights")
    } else {
        format!("{what}: {}", std::io::Error::from_raw_os_error(code as i32))
    }
}

fn open_policy(access: i32, what: &str) -> Result<Policy, String> {
    // SAFETY: all-zero attributes are what LsaOpenPolicy expects.
    let mut attrs: LSA_OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    attrs.Length = size_of::<LSA_OBJECT_ATTRIBUTES>() as u32;
    let mut h: LSA_HANDLE = 0;
    // SAFETY: null system name is this PC; `attrs` and `h` are valid.
    let st = unsafe { LsaOpenPolicy(std::ptr::null(), &attrs, access as u32, &mut h) };
    if st != 0 {
        return Err(nt_error(what, st));
    }
    Ok(Policy(h))
}

fn lsa_string(w: &mut [u16]) -> LSA_UNICODE_STRING {
    let bytes = (w.len() * 2) as u16;
    LSA_UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: w.as_mut_ptr(),
    }
}

/// The stored shares. Needs administrator rights (or LocalSystem).
pub fn load() -> Result<Vec<Share>, String> {
    const NOT_FOUND: u32 = 2;
    let what = "could not read the service's network sign-ins";
    let p = open_policy(POLICY_GET_PRIVATE_INFORMATION, what)?;
    let mut name: Vec<u16> = secret_name().encode_utf16().collect();
    let key = lsa_string(&mut name);
    let mut data: *mut LSA_UNICODE_STRING = std::ptr::null_mut();
    // SAFETY: `p` is open; `key` points at `name`, alive for the call.
    let st = unsafe { LsaRetrievePrivateData(p.0, &key, &mut data) };
    if st != 0 {
        // SAFETY: plain conversion.
        if unsafe { LsaNtStatusToWinError(st) } == NOT_FOUND {
            return Ok(Vec::new());
        }
        return Err(nt_error(what, st));
    }
    if data.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: LSA returned a valid string of `Length` bytes.
    let text = unsafe {
        let s = &*data;
        let chars = std::slice::from_raw_parts(s.Buffer, s.Length as usize / 2);
        let t = String::from_utf16_lossy(chars);
        // The buffer held passwords: wipe it before handing it back.
        std::ptr::write_bytes(s.Buffer, 0, s.Length as usize / 2);
        LsaFreeMemory(data.cast());
        t
    };
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text).map_err(|e| format!("{what}: {e}"))
}

/// Replace the stored shares (an empty list removes the secret). Needs
/// administrator rights.
pub fn save(shares: &[Share]) -> Result<(), String> {
    let what = "could not save the service's network sign-ins";
    let p = open_policy(POLICY_CREATE_SECRET | POLICY_GET_PRIVATE_INFORMATION, what)?;
    let mut name: Vec<u16> = secret_name().encode_utf16().collect();
    let key = lsa_string(&mut name);
    let mut text: Vec<u16> = if shares.is_empty() {
        Vec::new()
    } else {
        serde_json::to_string(shares)
            .map_err(|e| format!("{what}: {e}"))?
            .encode_utf16()
            .collect()
    };
    let data = lsa_string(&mut text);
    // SAFETY: `p` is open; `key` and `data` point at live buffers. A null
    // value deletes the secret.
    let st = unsafe {
        LsaStorePrivateData(p.0, &key, if shares.is_empty() { std::ptr::null() } else { &data })
    };
    text.iter_mut().for_each(|c| *c = 0);
    // Deleting a secret that isn't there is fine.
    if st != 0 && !(shares.is_empty() && unsafe { LsaNtStatusToWinError(st) } == 2) {
        return Err(nt_error(what, st));
    }
    Ok(())
}

/// Store `share`, replacing one for the same letter (or, without a letter,
/// the same share).
pub fn put(share: Share) -> Result<(), String> {
    let mut all = load()?;
    all.retain(|s| match share.letter {
        Some(l) => s.letter != Some(l),
        None => s.letter.is_some() || unc_root(&s.unc) != unc_root(&share.unc),
    });
    all.push(share);
    all.sort_by(|a, b| (a.letter.is_none(), a.letter, &a.unc).cmp(&(b.letter.is_none(), b.letter, &b.unc)));
    save(&all)
}

/// Forget the share for `place`. False if none was stored.
pub fn remove(place: &Place) -> Result<bool, String> {
    let mut all = load()?;
    let before = all.len();
    all.retain(|s| match place {
        Place::Letter(l) => s.letter != Some(*l),
        Place::Unc(root) => s.letter.is_some() || unc_root(&s.unc).as_deref() != Some(root.as_str()),
    });
    if all.len() == before {
        return Ok(false);
    }
    save(&all)?;
    Ok(true)
}

// ---------------------------------------------------------------- sessions

/// Does this process run in LocalSystem's own logon session (the service)?
/// Drive letters mapped there show up for every user.
pub fn in_system_session() -> bool {
    const SYSTEM_LUID: LUID = LUID { LowPart: 0x3e7, HighPart: 0 };
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle needs no closing; `token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    // SAFETY: all-zero is a valid TOKEN_STATISTICS.
    let mut st: TOKEN_STATISTICS = unsafe { std::mem::zeroed() };
    let mut len = 0u32;
    // SAFETY: `token` is open with TOKEN_QUERY; `st` is sized as passed.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenStatistics,
            (&mut st as *mut TOKEN_STATISTICS).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut len,
        )
    } != 0;
    // SAFETY: we own `token`.
    unsafe { CloseHandle(token) };
    ok && st.AuthenticationId.LowPart == SYSTEM_LUID.LowPart && st.AuthenticationId.HighPart == SYSTEM_LUID.HighPart
}

/// The stored shares `jobs` need a drive letter mapped for, because the
/// letter isn't there.
pub fn letters_needed(jobs: &[Job], shares: &[Share]) -> Vec<Share> {
    let mut out: Vec<Share> = Vec::new();
    for job in jobs {
        for place in places(job) {
            if let Place::Letter(l) = place
                && !drive_present(l)
                && let Some(s) = find(shares, &place)
                && !out.iter().any(|o| o.letter == Some(l))
            {
                out.push(s.clone());
            }
        }
    }
    out
}

/// Must `jobs` run in a logon session of their own to map drive letters?
/// Only in LocalSystem's session, and only for letters that are stored.
pub fn needs_own_session(jobs: &[Job]) -> bool {
    if !in_system_session() {
        return false;
    }
    let shares = load().unwrap_or_default();
    !letters_needed(jobs, &shares).is_empty()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Connect `letter:` (or, with None, no letter) to `share` with its account.
fn add_connection(letter: Option<char>, share: &Share) -> Result<(), String> {
    const ERROR_ALREADY_ASSIGNED: u32 = 85;
    const ERROR_SESSION_CREDENTIAL_CONFLICT: u32 = 1219;
    let remote_s = match letter {
        Some(_) => share.unc.trim_end_matches('\\').to_string(),
        None => unc_root(&share.unc).unwrap_or_else(|| share.unc.clone()),
    };
    let mut remote = wide(&remote_s);
    let mut local = letter.map(|l| wide(&format!("{l}:")));
    let (user, pass) = (wide(&share.user), wide(&share.password));
    // SAFETY: all-zero is a valid empty NETRESOURCEW.
    let mut res: NETRESOURCEW = unsafe { std::mem::zeroed() };
    res.dwType = RESOURCETYPE_DISK;
    res.lpRemoteName = remote.as_mut_ptr();
    if let Some(l) = local.as_mut() {
        res.lpLocalName = l.as_mut_ptr();
    }
    // SAFETY: `res` and the strings it points at outlive the call.
    let err = unsafe { WNetAddConnection2W(&res, pass.as_ptr(), user.as_ptr(), CONNECT_TEMPORARY) };
    match err {
        0 | ERROR_ALREADY_ASSIGNED | ERROR_SESSION_CREDENTIAL_CONFLICT => Ok(()),
        e => Err(format!(
            "could not sign in to {} as {}: {}",
            remote_s,
            share.user,
            std::io::Error::from_raw_os_error(e as i32)
        )),
    }
}

/// Before `job` runs: map its drive letters that aren't there, and sign in
/// to its shares, with what is stored. Without administrator rights nothing
/// is stored for us and this does nothing.
pub fn connect(job: &Job) -> Result<(), String> {
    let places = places(job);
    let missing: Vec<char> = places
        .iter()
        .filter_map(|p| match p {
            Place::Letter(l) if !drive_present(*l) => Some(*l),
            _ => None,
        })
        .collect();
    let uncs = places.iter().any(|p| matches!(p, Place::Unc(_)));
    if missing.is_empty() && !uncs {
        return Ok(());
    }
    let shares = load().unwrap_or_default();
    let system = in_system_session();
    for l in &missing {
        match find(&shares, &Place::Letter(*l)) {
            // In LocalSystem's session the letter would show for everyone;
            // `btu run` moves the job to a session of its own first.
            Some(s) if !system => add_connection(Some(*l), s)?,
            Some(s) => {
                return Err(format!(
                    "{l}: is {}; it can only be mapped for a job running in its own process",
                    s.unc
                ));
            }
            None if system => {
                return Err(format!(
                    "{l}: is not a drive for the BackThatUp service. If it is a network drive, \
                     sign the service in to it: Settings, Background service (or 'btu service sign-in {l}:')"
                ));
            }
            None => {}
        }
    }
    for p in &places {
        if let Place::Unc(_) = p
            && let Some(s) = find(&shares, p)
        {
            add_connection(None, s)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(kind: Kind, sources: &[&str], dest: &str) -> Job {
        let mut j: Job = serde_json::from_str(r#"{"name":"j","kind":"versioned","sources":[],"destination":""}"#)
            .expect("job");
        j.kind = kind;
        j.sources = sources.iter().map(|s| s.to_string()).collect();
        j.destination = dest.into();
        j
    }

    #[test]
    fn unc_roots() {
        assert_eq!(unc_root(r"\\NAS\Backups\pc\x").as_deref(), Some(r"\\nas\backups"));
        assert_eq!(unc_root(r"\\nas\b$").as_deref(), Some(r"\\nas\b$"));
        assert_eq!(unc_root(r"\\nas"), None);
        assert_eq!(unc_root(r"\\?\C:\x"), None);
        assert_eq!(unc_root(r"C:\x"), None);
    }

    #[test]
    fn places_of_a_job() {
        let j = job(Kind::Versioned, &[r"C:\a", r"t:\b", r"\\nas\s\c"], r"T:\files");
        assert_eq!(
            places(&j),
            vec![Place::Letter('C'), Place::Letter('T'), Place::Unc(r"\\nas\s".into())]
        );
        let p = job(Kind::Partition, &["disk:1234"], r"\\NAS\S\img");
        assert_eq!(places(&p), vec![Place::Unc(r"\\nas\s".into())]);
    }

    #[test]
    fn finding_shares() {
        let shares = vec![
            Share { letter: Some('T'), unc: r"\\nas\dest$".into(), user: "u".into(), password: "p".into() },
            Share { letter: None, unc: r"\\Other\Share".into(), user: "v".into(), password: "q".into() },
        ];
        assert_eq!(find(&shares, &Place::Letter('T')).map(|s| s.user.as_str()), Some("u"));
        assert_eq!(find(&shares, &Place::Letter('U')), None);
        // A UNC path on a lettered share uses the same account.
        assert_eq!(find(&shares, &Place::Unc(r"\\nas\dest$".into())).map(|s| s.user.as_str()), Some("u"));
        assert_eq!(find(&shares, &Place::Unc(r"\\other\share".into())).map(|s| s.user.as_str()), Some("v"));
        assert_eq!(shares[0].shown(), r"T: (\\nas\dest$)");
    }
}
