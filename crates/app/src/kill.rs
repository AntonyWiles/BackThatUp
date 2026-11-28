//! Stop: kill every other BackThatUp process at once.

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

/// Terminate every process running the same executable as this one, except
/// this one. Returns (killed, could not kill).
pub fn all_others() -> (usize, usize) {
    let Some(me) = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
    else {
        return (0, 0);
    };
    let own = std::process::id();
    let (mut killed, mut failed) = (0, 0);
    // SAFETY: plain Toolhelp enumeration; the snapshot handle is closed below
    // and `e` is a correctly sized PROCESSENTRY32W.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return (0, 0);
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
            if name == me && e.th32ProcessID != own {
                let h = OpenProcess(PROCESS_TERMINATE, 0, e.th32ProcessID);
                if !h.is_null() && TerminateProcess(h, btu_jobs::runner::STOPPED_CODE) != 0 {
                    killed += 1;
                } else {
                    failed += 1;
                }
                if !h.is_null() {
                    CloseHandle(h);
                }
            }
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    (killed, failed)
}
