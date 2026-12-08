//! The Windows side: start the Microsoft iSCSI initiator service, log in to
//! our loopback target, find the disk and volume it made, and log out.
//! All of it needs administrator rights.

use std::ffi::OsStr;
use std::os::windows::process::CommandExt;
use std::os::windows::ffi::OsStrExt;
use std::process::Command;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SERVICE_ALREADY_RUNNING, GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose,
    GetVolumePathNamesForVolumeNameW, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
};
use windows_sys::Win32::Storage::IscsiDisc::{
    AddIScsiStaticTargetW, GetDevicesForIScsiSessionW, ISCSI_DEVICE_ON_SESSIONW, ISCSI_TARGET_PORTAL_GROUPW,
    ISCSI_TARGET_PORTALW, ISCSI_UNIQUE_SESSION_ID, LoginIScsiTargetW, LogoutIScsiTarget, RemoveIScsiStaticTargetW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, VOLUME_DISK_EXTENTS};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, StartServiceW,
};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const ALL_INITIATOR_PORTS: u32 = u32::MAX;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

fn from_wide(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

fn fill(dst: &mut [u16], s: &str) {
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().chain(Some(0))) {
        *d = c;
    }
}

fn iscsi_err(what: &str, code: u32) -> String {
    let why = match code {
        5 => "access denied: needs administrator rights".to_string(),
        // ISDSC_DEVICE_BUSY_ON_SESSION: a program holds the disk.
        0xEFFF_0040 => "the drive is in use".into(),
        _ => {
            if code < 0x1_0000 {
                format!("{} ({code})", std::io::Error::from_raw_os_error(code as i32))
            } else {
                format!("iSCSI error {code:#010x}")
            }
        }
    };
    format!("{what}: {why}")
}

/// Start the Microsoft iSCSI Initiator service if it isn't running. Its
/// start type is left as it is.
pub fn start_service() -> Result<(), String> {
    let name = wide("MSiSCSI");
    // SAFETY: plain SCM calls; every handle opened is closed below.
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format!("opening the service manager: {}", std::io::Error::last_os_error()));
        }
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS);
        if svc.is_null() {
            let e = std::io::Error::last_os_error();
            CloseServiceHandle(scm);
            return Err(format!("the Microsoft iSCSI Initiator service: {e}"));
        }
        let mut r = Ok(());
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        if QueryServiceStatus(svc, &mut st) == 0 || st.dwCurrentState != SERVICE_RUNNING {
            if StartServiceW(svc, 0, std::ptr::null()) == 0 && GetLastError() != ERROR_SERVICE_ALREADY_RUNNING {
                r = Err(format!("starting the Microsoft iSCSI Initiator service: {}", std::io::Error::last_os_error()));
            } else {
                let until = Instant::now() + Duration::from_secs(30);
                loop {
                    if QueryServiceStatus(svc, &mut st) != 0 && st.dwCurrentState == SERVICE_RUNNING {
                        break;
                    }
                    if Instant::now() > until {
                        r = Err("the Microsoft iSCSI Initiator service did not start".into());
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
        r
    }
}

/// A logged-in session to our target.
pub struct Session {
    id: ISCSI_UNIQUE_SESSION_ID,
    target: String,
}

fn portal(port: u16) -> ISCSI_TARGET_PORTALW {
    let mut p = ISCSI_TARGET_PORTALW::default();
    fill(&mut p.Address, "127.0.0.1");
    p.Socket = port;
    p
}

/// Tell the initiator about the target at 127.0.0.1:`port` and log in.
pub fn login(target: &str, port: u16) -> Result<Session, String> {
    let name = wide(target);
    let mut group = ISCSI_TARGET_PORTAL_GROUPW { Count: 1, Portals: [portal(port)] };
    // SAFETY: `name` and `group` outlive the call.
    let r = unsafe {
        AddIScsiStaticTargetW(
            name.as_ptr(),
            std::ptr::null(),
            0,
            false,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut group,
        )
    };
    if r != 0 {
        return Err(iscsi_err("adding the iSCSI target", r));
    }
    let mut p = portal(port);
    let mut id = ISCSI_UNIQUE_SESSION_ID::default();
    let mut conn = ISCSI_UNIQUE_SESSION_ID::default();
    // SAFETY: every pointer is valid for the call.
    let r = unsafe {
        LoginIScsiTargetW(
            name.as_ptr(),
            false,
            std::ptr::null(),
            ALL_INITIATOR_PORTS,
            &mut p,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            false,
            &mut id,
            &mut conn,
        )
    };
    if r != 0 {
        // SAFETY: `name` is NUL-terminated.
        unsafe { RemoveIScsiStaticTargetW(name.as_ptr()) };
        return Err(iscsi_err("logging in to the iSCSI target", r));
    }
    Ok(Session { id, target: target.to_string() })
}

impl Session {
    /// The disk number Windows gave the target's LUN, once it has one.
    pub fn disk_number(&mut self) -> Option<u32> {
        let mut n = 4u32;
        let mut devs = vec![ISCSI_DEVICE_ON_SESSIONW::default(); n as usize];
        // SAFETY: `devs` holds `n` entries.
        let r = unsafe { GetDevicesForIScsiSessionW(&mut self.id, &mut n, devs.as_mut_ptr()) };
        if r != 0 || n == 0 {
            return None;
        }
        Some(devs[0].StorageDeviceNumber.DeviceNumber)
    }

    /// Log out and forget the target. Volumes on it are dismounted and the
    /// disk taken offline first, so open handles don't hold it. Err: still
    /// logged in (Windows refused to remove the disk).
    pub fn logout(&mut self, disk: Option<u32>) -> Result<(), String> {
        if let Some(d) = disk {
            for v in volumes_on(d) {
                dismount(&v);
            }
            set_disk_offline(d, true);
        }
        // SAFETY: `id` came from LoginIScsiTargetW.
        let r = unsafe { LogoutIScsiTarget(&mut self.id) };
        if r != 0 {
            if let Some(d) = disk {
                set_disk_offline(d, false);
            }
            return Err(match (r, blocker()) {
                (0xEFFF_0040, Some(b)) => format!("the drive is in use by {b}"),
                _ => iscsi_err("unmounting", r),
            });
        }
        let name = wide(&self.target);
        // SAFETY: `name` is NUL-terminated.
        unsafe { RemoveIScsiStaticTargetW(name.as_ptr()) };
        Ok(())
    }
}

/// The program that just refused to let our disk go, from the event Windows
/// logs for it ("Taskmgr.exe (9676)").
fn blocker() -> Option<String> {
    let out = powershell(
        r"$e = Get-WinEvent -MaxEvents 1 -ErrorAction SilentlyContinue -FilterHashtable @{
            LogName = 'System'; ProviderName = 'Microsoft-Windows-Kernel-PnP'; Id = 225;
            StartTime = (Get-Date).AddSeconds(-30) };
          if ($e -and $e.Message -match 'Ven_BTU' -and $e.Message -match 'application (\S+) with process id (\d+)') {
            '{0} ({1})' -f (Split-Path $Matches[1] -Leaf), $Matches[2] }",
    )
    .ok()?;
    (!out.is_empty()).then_some(out)
}

/// `\\?\Volume{...}\` names of the volumes on disk `disk`.
pub fn volumes_on(disk: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = [0u16; 64];
    // SAFETY: `buf` is valid for its length.
    let h = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if h == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let name = from_wide(&buf);
        if on_disk(&name) == Some(disk) {
            out.push(name);
        }
        // SAFETY: `h` is a valid find handle.
        if unsafe { FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: `h` is a valid find handle.
    unsafe { FindVolumeClose(h) };
    out
}

fn open_volume(name: &str, access: u32) -> Option<windows_sys::Win32::Foundation::HANDLE> {
    let path = wide(name.trim_end_matches('\\'));
    // SAFETY: `path` is NUL-terminated.
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    (h != INVALID_HANDLE_VALUE).then_some(h)
}

/// The disk a single-extent volume lives on.
fn on_disk(volume: &str) -> Option<u32> {
    let h = open_volume(volume, 0)?;
    // SAFETY: an all-zero VOLUME_DISK_EXTENTS is valid.
    let mut ext: VOLUME_DISK_EXTENTS = unsafe { std::mem::zeroed() };
    let mut got = 0u32;
    // SAFETY: `ext` is the output buffer of the size given.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            std::ptr::null(),
            0,
            (&mut ext as *mut VOLUME_DISK_EXTENTS).cast(),
            size_of::<VOLUME_DISK_EXTENTS>() as u32,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: we opened `h`.
    unsafe { CloseHandle(h) };
    (ok != 0 && ext.NumberOfDiskExtents >= 1).then_some(ext.Extents[0].DiskNumber)
}

/// Drive letters and folders the volume is mounted on (`E:\`).
pub fn mount_points(volume: &str) -> Vec<String> {
    let name = wide(volume);
    let mut buf = vec![0u16; 1024];
    let mut len = 0u32;
    // SAFETY: `buf` is valid for its length.
    if unsafe { GetVolumePathNamesForVolumeNameW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut len) } == 0 {
        return Vec::new();
    }
    buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

/// Make Windows let go of the volume (it is read-only: nothing to flush).
fn dismount(volume: &str) {
    let Some(h) = open_volume(volume, GENERIC_READ | GENERIC_WRITE) else { return };
    let mut got = 0u32;
    // SAFETY: no buffers; `h` is open.
    unsafe {
        DeviceIoControl(h, FSCTL_LOCK_VOLUME, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut got, std::ptr::null_mut());
        DeviceIoControl(h, FSCTL_DISMOUNT_VOLUME, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut got, std::ptr::null_mut());
        CloseHandle(h);
    }
}

/// Take the disk offline (its volumes go away) or back online. Not kept
/// across restarts.
fn set_disk_offline(disk: u32, offline: bool) {
    use windows_sys::Win32::System::Ioctl::{DISK_ATTRIBUTE_OFFLINE, IOCTL_DISK_SET_DISK_ATTRIBUTES, SET_DISK_ATTRIBUTES};
    let Some(h) = open_volume(&format!(r"\\.\PhysicalDrive{disk}"), GENERIC_READ | GENERIC_WRITE) else { return };
    let attrs = SET_DISK_ATTRIBUTES {
        Version: size_of::<SET_DISK_ATTRIBUTES>() as u32,
        Persist: false,
        Reserved1: [0; 3],
        Attributes: if offline { DISK_ATTRIBUTE_OFFLINE } else { 0 },
        AttributesMask: DISK_ATTRIBUTE_OFFLINE,
        Reserved2: [0; 4],
    };
    let mut got = 0u32;
    // SAFETY: `attrs` is the input buffer of the size given; `h` is open.
    unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_SET_DISK_ATTRIBUTES,
            (&attrs as *const SET_DISK_ATTRIBUTES).cast(),
            size_of::<SET_DISK_ATTRIBUTES>() as u32,
            std::ptr::null_mut(),
            0,
            &mut got,
            std::ptr::null_mut(),
        );
        CloseHandle(h);
    }
}

fn powershell(script: &str) -> Result<String, String> {
    let full = format!("$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; {script}");
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &full])
        .stdin(std::process::Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .map_err(|e| format!("could not run PowerShell: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("PowerShell failed").to_string())
    }
}

/// Wait for the disk's volume to get a drive letter: bring the disk online
/// and give it a letter if Windows doesn't on its own. Returns `E:`.
pub fn wait_for_letter(session: &mut Session, timeout: Duration) -> Result<(u32, String), String> {
    let until = Instant::now() + timeout;
    let mut disk = None;
    let mut nudged = false;
    let started = Instant::now();
    loop {
        if disk.is_none() {
            disk = session.disk_number();
        }
        if let Some(d) = disk {
            for v in volumes_on(d) {
                if let Some(l) = mount_points(&v).into_iter().find(|p| p.len() == 3 && p.ends_with(":\\")) {
                    return Ok((d, l[..2].to_string()));
                }
            }
            // No letter after a few seconds: the disk may be offline (SAN
            // policy) or automount off. Online it and ask for a letter.
            if !nudged && started.elapsed() > Duration::from_secs(4) {
                nudged = true;
                let _ = powershell(&format!(
                    "$d = Get-Disk -Number {d}; if ($d.IsOffline) {{ Set-Disk -Number {d} -IsOffline $false }}; \
                     Start-Sleep -Milliseconds 500; \
                     Get-Partition -DiskNumber {d} | Where-Object {{ -not $_.DriveLetter }} | \
                     Add-PartitionAccessPath -AssignDriveLetter"
                ));
            }
        }
        if Instant::now() > until {
            return Err(match disk {
                None => "Windows did not add a disk for the backup".into(),
                Some(d) => format!("disk {d} was added but its partition got no drive letter"),
            });
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}
