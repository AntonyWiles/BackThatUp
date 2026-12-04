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
        Op::Delete { recycle: true } => run(
            FO_DELETE,
            from,
            None,
            FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING,
        ),
        Op::Delete { recycle: false } => run(FO_DELETE, from, None, 0),
    }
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
