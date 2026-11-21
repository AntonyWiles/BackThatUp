# Dot-source this to point the current shell at the project-local Rust toolchain:
#     . .\tools\env.ps1
# Everything (toolchain, crate cache, temp files) stays under .tools\ in this repo.

$root  = Split-Path $PSScriptRoot -Parent
# BTU_TOOLS puts the toolchain somewhere else. The test-vm VM, which works on
# this folder over the network share (vmrepo-setup.ps1), keeps its own in
# C:\btu\.tools, and its build output in CARGO_TARGET_DIR on its own disk.
$tools = if ($env:BTU_TOOLS) { $env:BTU_TOOLS } else { Join-Path $root '.tools' }

$env:RUSTUP_HOME = Join-Path $tools 'rustup'
$env:CARGO_HOME  = Join-Path $tools 'cargo'
$env:TEMP        = Join-Path $tools 'tmp'
$env:TMP         = $env:TEMP
$env:RUSTUP_INIT_SKIP_PATH_CHECK = 'yes'

New-Item -ItemType Directory -Force $env:TEMP | Out-Null

$cargoBin = Join-Path $env:CARGO_HOME 'bin'
if (($env:PATH -split ';') -notcontains $cargoBin) {
    $env:PATH = "$cargoBin;$env:PATH"
}

# windows-sys imports DLL functions via raw-dylib, which needs dlltool. The one
# bundled with the GNU toolchain can't run standalone, so point rustc at
# llvm-mingw's instead.
#
# Linking uses llvm-mingw's ld.lld (with Rust's own self-contained MinGW CRT
# and libraries). Rust's bundled GNU ld mis-links the mix of llvm-dlltool
# raw-dylib imports and the prebuilt windows-targets 0.52 import libraries
# that the GUI crates pull in: the result crashed at startup with an
# unpatched KERNEL32 import. lld handles both.
$dlltool = Join-Path $tools 'llvm-mingw\bin\llvm-dlltool.exe'
$lld = Join-Path $tools 'llvm-mingw\bin\ld.lld.exe'
if (Test-Path $dlltool) {
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS = "-Cdlltool=$dlltool"
}
if (Test-Path $lld) {
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $lld
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS += " -Clink-self-contained=yes"
}

# C dependencies (zstd) are compiled with llvm-mingw's clang, so no system
# compiler is needed.
$llvmBin = Join-Path $tools 'llvm-mingw\bin'
if (Test-Path $llvmBin) {
    $env:CC_x86_64_pc_windows_gnu = Join-Path $llvmBin 'x86_64-w64-mingw32-clang.exe'
    $env:AR_x86_64_pc_windows_gnu = Join-Path $llvmBin 'llvm-ar.exe'
}
