//! Puts the program icon (assets/btu.ico) into btu.exe, so Explorer, the
//! desktop shortcut and the taskbar show it. The window loads it from there
//! too (resource 1). Also the manifest (assets/btu.manifest), so no console
//! window flashes up when it is started from Explorer.
//!
//! Uses llvm-windres from the project toolchain (`llvm-mingw`, next to
//! CARGO_HOME), or `BTU_WINDRES`, or `windres` on PATH. Without one the
//! build still works, just without the icon and manifest.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/btu.ico");
    println!("cargo:rerun-if-changed=assets/btu.rc");
    println!("cargo:rerun-if-changed=assets/btu.manifest");
    println!("cargo:rerun-if-env-changed=BTU_WINDRES");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("btu-icon.o");
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    for tool in windres() {
        let ok = Command::new(&tool)
            .current_dir(&assets)
            .args(["--no-preprocess", "-O", "coff", "-i", "btu.rc", "-o"])
            .arg(&out)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            println!("cargo:rustc-link-arg-bins={}", out.display());
            return;
        }
    }
    println!("cargo:warning=no windres found: btu.exe is built without its icon and manifest");
}

/// Where a resource compiler may be, best first.
fn windres() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("BTU_WINDRES") {
        v.push(PathBuf::from(p));
    }
    if let Ok(home) = std::env::var("CARGO_HOME")
        && let Some(tools) = Path::new(&home).parent()
    {
        let p = tools.join("llvm-mingw").join("bin").join("llvm-windres.exe");
        if p.is_file() {
            v.push(p);
        }
    }
    v.push("llvm-windres".into());
    v.push("windres".into());
    v
}
