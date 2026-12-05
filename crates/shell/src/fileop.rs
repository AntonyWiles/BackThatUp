//! Copy, move, delete and rename through `SHFileOperationW`: Explorer's own
//! engine, so the progress window, "replace or skip" questions, recycle bin
//! and Ctrl+Z in Explorer all behave as they do there.
//!
//! Call from a worker thread: the shell's progress window runs its own
//! message loop, and the GUI keeps drawing meanwhile.

use windows_sys::Win32::UI::Shell::{
    FO_COPY, FO_DELETE, FO_MOVE, FO_RENAME, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOCONFIRMMKDIR,
    FOF_RENAMEONCOLLISION, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
};

use crate::{com_init, owner};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Copy,
    Move,
    /// To the recycle bin (true) or gone for good (false, which the shell
    /// asks about first).
    Delete { recycle: bool },
}

/// Paths as the shell wants them: each null-terminated, then one more null.
fn double_null<S: AsRef<str>>(paths: &[S]) -> Vec<u16> {
    let mut v = Vec::new();
    for p in paths {
        v.extend(p.as_ref().encode_utf16());
        v.push(0);
    }
    v.push(0);
    v
}

/// What became of an operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Done,
    /// The user stopped it or skipped something in the shell's dialogs.
    Aborted,
}

fn run(func: u32, from: &[String], to: Option<&str>, flags: u32) -> Result<Outcome, String> {
    if from.is_empty() {
        return Ok(Outcome::Done);
    }
    com_init();
    let from_w = double_null(from);
    let to_w = to.map(|t| double_null(&[t]));
    // SAFETY: zeroed is a valid empty struct; the path buffers live until
    // the call returns.
    let (code, aborted) = unsafe {
        let mut op: SHFILEOPSTRUCTW = std::mem::zeroed();
        op.hwnd = owner();
        op.wFunc = func;
        op.pFrom = from_w.as_ptr();
        op.pTo = to_w.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
        op.fFlags = flags as u16;
        let code = SHFileOperationW(&mut op);
        (code, op.fAnyOperationsAborted != 0)
    };
    match code {
        0 if aborted => Ok(Outcome::Aborted),
        0 => Ok(Outcome::Done),
        // ERROR_CANCELLED, and the shell's own "user cancelled" code.
        0x4C7 | 0x75 => Ok(Outcome::Aborted),
        c => Err(describe(c)),
    }
}

/// `SHFileOperation` returns its own DE_ codes for some failures.
fn describe(code: i32) -> String {
    match code {
        0x71 => "the source and destination are the same file".into(),
        0x7C => "a path is not valid".into(),
        0x402 => "a source can't be read (in use, or gone)".into(),
        0x10000 => "the destination can't be written".into(),
        c => format!("the shell couldn't do it (error {c:#x}: {})", std::io::Error::from_raw_os_error(c)),
    }
}

/// Copy, move or delete `from`. Copies and moves go into the folder `to`;
/// copying a file into the folder it is already in makes "name - Copy".
pub fn transfer(op: Op, from: &[String], to: &str) -> Result<Outcome, String> {
    match op {
        Op::Copy | Op::Move => {
            let mut flags = FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR;
            let same = from.iter().any(|f| {
                std::path::Path::new(f)
                    .parent()
                    .is_some_and(|p| same_dir(&p.to_string_lossy(), to))
            });
            if same {
                if op == Op::Move {
                    return Ok(Outcome::Done);
                }
                flags |= FOF_RENAMEONCOLLISION;
            }
            run(if op == Op::Copy { FO_COPY } else { FO_MOVE }, from, Some(to), flags)
        }
        Op::Delete { recycle } => {
            // The shell strips a trailing space or dot from every name it
            // is given, so it can't find such items: those go directly,
            // for good, once the user agrees.
            let (odd, plain): (Vec<String>, Vec<String>) = from.iter().cloned().partition(|p| odd_name(p));
            let mut outcome = if recycle {
                run(FO_DELETE, &plain, None, FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING)?
            } else {
                run(FO_DELETE, &plain, None, 0)?
            };
            if !odd.is_empty() && outcome == Outcome::Done {
                outcome = delete_odd(&odd, recycle)?;
            }
            Ok(outcome)
        }
    }
}

/// Whether some part of `path` ends in a space or a dot: names Windows
/// allows on disk but the shell and ordinary paths can't reach.
pub fn odd_name(path: &str) -> bool {
    path.trim_end_matches('\\')
        .split('\\')
        .skip(1)
        .any(|c| !c.is_empty() && c != "." && c != ".." && (c.ends_with(' ') || c.ends_with('.')))
}

/// `path` as it should be handed to the file system: ordinary paths stay
/// as they are, and one with an odd name in it (see `odd_name`) gets `\\?\`
/// so Windows doesn't trim the name and look up a different item.
pub fn disk_path(path: &str) -> std::path::PathBuf {
    let absolute = path.starts_with(r"\\") || path.as_bytes().get(1..3) == Some(b":\\");
    if absolute && odd_name(path) { verbatim(path) } else { path.into() }
}

/// `path` with `\\?\` in front, which keeps every name exactly as written.
/// For walking a tree: every path read below it keeps the prefix, so
/// names further down that end in a space or a dot are reached too.
/// `path` must be absolute and use backslashes.
pub fn verbatim(path: &str) -> std::path::PathBuf {
    if path.starts_with(r"\\?\") {
        path.into()
    } else if let Some(unc) = path.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}").into()
    } else {
        format!(r"\\?\{path}").into()
    }
}

/// Delete items the shell can't reach, after asking: they can't go to the
/// recycle bin.
fn delete_odd(paths: &[String], recycle: bool) -> Result<Outcome, String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONWARNING, MB_YESNO, MessageBoxW,
    };
    let names: Vec<String> = paths
        .iter()
        .map(|p| format!("\u{201C}{}\u{201D}", p.trim_end_matches('\\').rsplit('\\').next().unwrap_or(p)))
        .collect();
    let text = if names.len() == 1 {
        let why = if recycle { ", so it can't go to the Recycle Bin" } else { "" };
        format!(
            "The name {} ends in a space or a dot, which Windows' shell can't handle{why}.\n\n\
             Delete it for good?",
            names[0]
        )
    } else {
        let why = if recycle { ", so they can't go to the Recycle Bin" } else { "" };
        format!(
            "These names end in a space or a dot, which Windows' shell can't handle{why}:\n\n{}\n\n\
             Delete them for good?",
            names.join("\n")
        )
    };
    // SAFETY: plain message box; the strings live until it returns.
    let answer = unsafe {
        MessageBoxW(
            owner(),
            crate::wide(&text).as_ptr(),
            crate::wide("Delete").as_ptr(),
            MB_YESNO | MB_ICONWARNING,
        )
    };
    if answer != IDYES {
        return Ok(Outcome::Aborted);
    }
    remove_for_good(paths)?;
    Ok(Outcome::Done)
}

/// Delete `paths` and everything in them, names kept exactly as written.
fn remove_for_good(paths: &[String]) -> Result<(), String> {
    for p in paths {
        let v = verbatim(p);
        let r = match std::fs::symlink_metadata(&v) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&v),
            Ok(m) => {
                let mut perm = m.permissions();
                if perm.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = std::fs::set_permissions(&v, perm);
                }
                std::fs::remove_file(&v)
            }
            Err(e) => Err(e),
        };
        r.map_err(|e| format!("{p} couldn't be deleted: {e}"))?;
    }
    Ok(())
}

/// Rename `from` to `new_name` in the same folder.
pub fn rename(from: &str, new_name: &str) -> Result<Outcome, String> {
    let bad = |c: char| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
    let name = new_name.trim_end_matches([' ', '.']);
    if name.trim().is_empty() {
        return Err("a name can't be empty".into());
    }
    if name.chars().any(bad) {
        return Err("a name can't contain any of \\ / : * ? \" < > |".into());
    }
    let p = std::path::Path::new(from);
    let Some(parent) = p.parent() else {
        return Err(format!("{from} can't be renamed"));
    };
    let to = parent.join(name).to_string_lossy().into_owned();
    if to == from {
        return Ok(Outcome::Done);
    }
    if odd_name(from) {
        // The shell can't find it (see `odd_name`); rename it directly,
        // never over something already there.
        if !to.eq_ignore_ascii_case(from) && std::fs::symlink_metadata(verbatim(&to)).is_ok() {
            return Err(format!("{to} already exists"));
        }
        return std::fs::rename(verbatim(from), verbatim(&to))
            .map(|()| Outcome::Done)
            .map_err(|e| format!("{from} couldn't be renamed: {e}"));
    }
    run(FO_RENAME, &[from.to_string()], Some(&to), FOF_ALLOWUNDO)
}

fn same_dir(a: &str, b: &str) -> bool {
    let n = |s: &str| s.trim_end_matches('\\').to_lowercase();
    n(a) == n(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_double_null_terminated() {
        let v = double_null(&["a", "bc"]);
        assert_eq!(v, vec![97, 0, 98, 99, 0, 0]);
    }

    #[test]
    fn odd_names_are_spotted() {
        assert!(odd_name(r"C:\x\Podcasts "));
        assert!(odd_name(r"C:\x\dot.\a.txt"));
        assert!(odd_name(r"C:\x\Podcasts \"));
        assert!(!odd_name(r"C:\x\a.txt"));
        assert!(!odd_name(r"C:\"));
        assert!(!odd_name(r"\\server\share\a"));
        assert_eq!(verbatim(r"C:\x").to_string_lossy(), r"\\?\C:\x");
        assert_eq!(verbatim(r"\\s\sh\x").to_string_lossy(), r"\\?\UNC\s\sh\x");
        assert_eq!(disk_path(r"C:\x\a.txt").to_string_lossy(), r"C:\x\a.txt");
        assert_eq!(disk_path(r"D:\x\Mazda ").to_string_lossy(), r"\\?\D:\x\Mazda ");
        assert_eq!(disk_path(r"D:\x\Mazda \a").to_string_lossy(), r"\\?\D:\x\Mazda \a");
        assert_eq!(disk_path(r"x\Mazda ").to_string_lossy(), r"x\Mazda ");
    }

    #[test]
    fn trailing_space_names_rename_and_delete() {
        let base = std::env::temp_dir().join(format!("btu-shell-odd-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let b = base.to_string_lossy().into_owned();
        let odd = format!(r"{b}\Podcasts ");
        std::fs::create_dir_all(verbatim(&format!(r"{odd}\inner."))).unwrap();
        let f = format!(r"{odd}\inner.\ep.mp3");
        std::fs::write(verbatim(&f), "x").unwrap();
        let mut perm = std::fs::metadata(verbatim(&f)).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(verbatim(&f), perm).unwrap();

        // Renaming onto an existing name is refused, otherwise it works.
        std::fs::create_dir(base.join("Podcasts")).unwrap();
        assert!(rename(&odd, "Podcasts").is_err());
        std::fs::remove_dir(base.join("Podcasts")).unwrap();
        // A read-only file with a trailing-dot folder in its path.
        remove_for_good(std::slice::from_ref(&f)).unwrap();
        assert!(std::fs::symlink_metadata(verbatim(&f)).is_err());
        assert_eq!(rename(&odd, "Podcasts").unwrap(), Outcome::Done);
        let odd2 = format!(r"{b}\Podcasts\inner.");
        assert!(std::fs::symlink_metadata(verbatim(&odd2)).is_ok());
        // And a whole odd folder.
        remove_for_good(std::slice::from_ref(&odd2)).unwrap();
        assert!(std::fs::symlink_metadata(verbatim(&odd2)).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn rename_refuses_bad_names() {
        assert!(rename("C:\\x\\a.txt", "b?.txt").is_err());
        assert!(rename("C:\\x\\a.txt", "  ").is_err());
    }

    #[test]
    fn copy_move_and_rename_on_disk() {
        let base = std::env::temp_dir().join(format!("btu-shell-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let f = a.join("one.txt");
        std::fs::write(&f, "hi").unwrap();
        let fs = f.to_string_lossy().into_owned();
        let bs = b.to_string_lossy().into_owned();

        assert_eq!(transfer(Op::Copy, &[fs.clone()], &bs).unwrap(), Outcome::Done);
        assert!(b.join("one.txt").is_file() && f.is_file());
        // Copying into its own folder makes a renamed copy.
        let as_ = a.to_string_lossy().into_owned();
        transfer(Op::Copy, &[fs.clone()], &as_).unwrap();
        assert_eq!(std::fs::read_dir(&a).unwrap().count(), 2);

        rename(&fs, "two.txt").unwrap();
        assert!(a.join("two.txt").is_file() && !f.exists());

        let moved = b.join("one.txt").to_string_lossy().into_owned();
        transfer(Op::Move, &[moved], &as_).unwrap();
        assert!(a.join("one.txt").is_file() && !b.join("one.txt").exists());

        transfer(Op::Delete { recycle: false }, &[], "").unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }
}
