//! Win+E opens BackThatUp instead of File Explorer.
//!
//! Win+E runs the "open new window" verb of the This PC folder object. Each
//! user may override that verb in their own part of the registry (no
//! administrator rights needed): a `command` key whose default value is what
//! to run, with an empty `DelegateExecute` so Windows runs the command line
//! instead of Explorer's own handler. Removing the key gives Win+E back to
//! File Explorer.

use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegGetValueW, RegOpenKeyExW,
    RegQueryInfoKeyW, RegSetValueExW,
};
use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

use crate::elevate::wide;

/// The This PC folder object, under `HKCU`.
pub const THIS_PC: &str = r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}";

/// The command line Win+E should run. btu.exe is a console program: run
/// straight from Explorer it would flash a console window (or Windows
/// Terminal) each time, so it is started under Windows' own console host
/// with no window (`conhost --headless`).
pub fn command_for(system: &Path, exe: &Path) -> String {
    format!("\"{}\" --headless \"{}\" open", system.join("conhost.exe").display(), exe.display())
}

/// The command line for this copy of the program.
pub fn own_command() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find this program's path: {e}"))?;
    let root = std::env::var_os("SystemRoot").ok_or("SystemRoot isn't set")?;
    Ok(command_for(&Path::new(&root).join("System32"), &exe))
}

/// What Win+E runs now, when it has been taken over (None: File Explorer).
pub fn current() -> Option<String> {
    current_at(THIS_PC)
}

/// Make Win+E run this copy of the program.
pub fn take() -> Result<(), String> {
    set_at(THIS_PC, &own_command()?)?;
    notify();
    Ok(())
}

/// Give Win+E back to File Explorer.
pub fn give_back() -> Result<(), String> {
    clear_at(THIS_PC)?;
    notify();
    Ok(())
}

/// When Win+E should open us but runs something else (the program moved),
/// point it here again. Returns whether it was changed.
pub fn refresh() -> Result<bool, String> {
    let want = own_command()?;
    if current().as_deref() == Some(want.as_str()) {
        return Ok(false);
    }
    take()?;
    Ok(true)
}

/// Tell the shell its verbs changed, so the next Win+E reads them again.
fn notify() {
    // SAFETY: no item lists are passed with SHCNE_ASSOCCHANGED.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

fn command_key(base: &str) -> String {
    format!(r"{base}\shell\opennewwindow\command")
}

fn err(what: &str, code: u32) -> String {
    format!("{what}: {}", std::io::Error::from_raw_os_error(code as i32))
}

pub(crate) fn current_at(base: &str) -> Option<String> {
    let key = wide(command_key(base));
    let mut len = 0u32;
    // SAFETY: `key` is NUL-terminated; a null buffer asks for the size.
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), std::ptr::null(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut len)
    };
    if r != ERROR_SUCCESS || len < 2 {
        return None;
    }
    let mut buf = vec![0u16; len as usize / 2];
    // SAFETY: `buf` holds `len` bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    let s = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())]);
    (!s.is_empty()).then_some(s)
}

pub(crate) fn set_at(base: &str, command: &str) -> Result<(), String> {
    let key = wide(command_key(base));
    let mut h: HKEY = std::ptr::null_mut();
    // SAFETY: `key` is NUL-terminated and `h` is a valid out pointer.
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut h,
            std::ptr::null_mut(),
        )
    };
    if r != ERROR_SUCCESS {
        return Err(err("can't write the Win+E setting", r));
    }
    let set = |name: Option<&str>, value: &str| -> u32 {
        let name = name.map(wide);
        let data = wide(value);
        // SAFETY: `h` is open; `data` is `data.len() * 2` bytes, NUL included.
        unsafe {
            RegSetValueExW(
                h,
                name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        }
    };
    let mut r = set(None, command);
    if r == ERROR_SUCCESS {
        r = set(Some("DelegateExecute"), "");
    }
    // SAFETY: opened above.
    unsafe { RegCloseKey(h) };
    if r != ERROR_SUCCESS {
        return Err(err("can't write the Win+E setting", r));
    }
    Ok(())
}

/// Remove our verb, then the keys above it that were only there for it
/// (left alone if anything else is in them).
pub(crate) fn clear_at(base: &str) -> Result<(), String> {
    let verb = wide(format!(r"{base}\shell\opennewwindow"));
    // SAFETY: `verb` is NUL-terminated.
    let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, verb.as_ptr()) };
    if r != ERROR_SUCCESS && r != ERROR_FILE_NOT_FOUND {
        return Err(err("can't remove the Win+E setting", r));
    }
    // SAFETY: deleting the now-removed verb's key (RegDeleteTree leaves it).
    unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, verb.as_ptr()) };
    for k in [format!(r"{base}\shell"), base.to_string()] {
        if is_empty(&k) {
            let w = wide(&k);
            // SAFETY: `w` is NUL-terminated; it has no subkeys or values.
            unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, w.as_ptr()) };
        }
    }
    Ok(())
}

/// The key exists and has no subkeys and no values.
fn is_empty(key: &str) -> bool {
    let w = wide(key);
    let mut h: HKEY = std::ptr::null_mut();
    // SAFETY: `w` is NUL-terminated and `h` is a valid out pointer.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, w.as_ptr(), 0, KEY_READ, &mut h) } != ERROR_SUCCESS {
        return false;
    }
    let (mut subkeys, mut values) = (0u32, 0u32);
    // SAFETY: `h` is open; the two counts are valid out pointers, the rest null.
    let r = unsafe {
        RegQueryInfoKeyW(
            h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut subkeys,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut values,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // SAFETY: opened above.
    unsafe { RegCloseKey(h) };
    r == ERROR_SUCCESS && subkeys == 0 && values == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key of its own per test (tests run side by side), removed afterwards.
    fn base(name: &str) -> String {
        format!(r"Software\BackThatUp-test-{}-{name}\obj", std::process::id())
    }

    fn cleanup(name: &str) {
        let _ = clear_at(&base(name));
        let root = wide(format!(r"Software\BackThatUp-test-{}-{name}", std::process::id()));
        // SAFETY: NUL-terminated.
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, root.as_ptr()) };
        unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, root.as_ptr()) };
    }

    #[test]
    fn command_quotes_the_path() {
        assert_eq!(
            command_for(Path::new(r"C:\Windows\System32"), Path::new(r"C:\Program Files\btu\btu.exe")),
            r#""C:\Windows\System32\conhost.exe" --headless "C:\Program Files\btu\btu.exe" open"#
        );
    }

    #[test]
    fn set_read_and_clear() {
        let b = base("set");
        assert_eq!(current_at(&b), None);
        set_at(&b, r#""C:\x\btu.exe" open"#).unwrap();
        assert_eq!(current_at(&b).as_deref(), Some(r#""C:\x\btu.exe" open"#));
        // Overwriting keeps one value.
        set_at(&b, r#""D:\y\btu.exe" open"#).unwrap();
        assert_eq!(current_at(&b).as_deref(), Some(r#""D:\y\btu.exe" open"#));
        clear_at(&b).unwrap();
        assert_eq!(current_at(&b), None);
        // The keys made only for it are gone too.
        assert!(!is_empty(&b) && !is_empty(&format!(r"{b}\shell")));
        let w = wide(&b);
        let mut h: HKEY = std::ptr::null_mut();
        assert_ne!(unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, w.as_ptr(), 0, KEY_READ, &mut h) }, ERROR_SUCCESS);
        cleanup("set");
    }

    #[test]
    fn clear_keeps_what_else_is_there() {
        let b = base("keep");
        set_at(&b, "x").unwrap();
        // Something else under the same object.
        set_at(&format!(r"{b}\other"), "y").unwrap();
        clear_at(&b).unwrap();
        assert_eq!(current_at(&b), None);
        assert_eq!(current_at(&format!(r"{b}\other")).as_deref(), Some("y"));
        cleanup("keep");
    }

    #[test]
    fn clear_when_never_set() {
        clear_at(&base("never")).unwrap();
        cleanup("never");
    }
}
