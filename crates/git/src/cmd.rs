//! Running `git` and `gh`, with no console window and no prompts.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What a command printed, and whether it worked (by exit code only: git
/// and gh write progress to stderr).
pub struct Out {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

impl Out {
    /// Non-empty lines of standard output.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.out.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.is_empty())
    }

    /// Why it failed, on one line.
    pub fn message(&self) -> String {
        let text = if self.err.trim().is_empty() { &self.out } else { &self.err };
        let s: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if s.is_empty() { "no output".into() } else { s.join(" ") }
    }
}

/// Run `exe` with `args`, waiting for it.
pub fn run(exe: &str, args: &[&str]) -> Out {
    let r = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        // Never wait for a password or a sign-in window.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GH_PROMPT_DISABLED", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match r {
        Ok(o) => Out {
            ok: o.status.success(),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Err(e) => Out {
            ok: false,
            out: String::new(),
            err: format!("could not run {exe}: {e}"),
        },
    }
}

/// `git` on the bare repository `git_dir`. The git server's repos belong to
/// its own account, so git's ownership check is relaxed for this command
/// only, or every command fails with "dubious ownership".
pub fn git(git_dir: &Path, args: &[&str]) -> Out {
    let dir = format!("--git-dir={}", git_dir.display());
    let mut all = vec!["-c", "safe.directory=*", "-c", "core.quotePath=false", dir.as_str()];
    all.extend_from_slice(args);
    run("git", &all)
}

/// The arguments that make git sign in to GitHub through the GitHub CLI.
pub const GH_CREDENTIALS: [&str; 4] = ["-c", "credential.helper=", "-c", "credential.helper=!gh auth git-credential"];

/// Whether `exe` can be run at all.
pub fn found(exe: &str) -> bool {
    run(exe, &["--version"]).ok
}
