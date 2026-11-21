# Installs the Rust toolchain into .tools\ inside this repo.
# Nothing is installed system-wide: PATH and the registry are not touched,
# and no Visual Studio / MSVC is needed (uses the self-contained GNU target).
#
#     .\tools\bootstrap.ps1
param(
    [string]$Toolchain = 'stable'
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'env.ps1')

# rustup and tar write progress to stderr. In Windows PowerShell 5.1, with
# the output redirected (`*> log`) and ErrorActionPreference = Stop, the
# first stderr line becomes a terminating error and the script stops halfway.
# So run native tools with Continue and judge them by their exit code.
function Invoke-Native([string]$What, [scriptblock]$Command) {
    $ErrorActionPreference = 'Continue'
    # Print stderr lines as plain text, not as red error records.
    & $Command 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { throw "$What failed ($LASTEXITCODE)" }
}

$host_triple = 'x86_64-pc-windows-gnu'
$dl   = Join-Path (Split-Path $env:CARGO_HOME -Parent) 'download'
$init = Join-Path $dl 'rustup-init.exe'

if (-not (Test-Path (Join-Path $env:CARGO_HOME 'bin\rustup.exe'))) {
    New-Item -ItemType Directory -Force $dl | Out-Null
    Write-Host "Downloading rustup-init..."
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -UseBasicParsing `
        -Uri "https://static.rust-lang.org/rustup/dist/$host_triple/rustup-init.exe" `
        -OutFile $init

    Invoke-Native 'rustup-init' {
        & $init -y --no-modify-path --profile minimal `
            --default-host $host_triple --default-toolchain $Toolchain
    }
} else {
    Write-Host "rustup already present; updating $Toolchain"
    Invoke-Native 'rustup update' { rustup update $Toolchain }
}

Invoke-Native 'rustup component add' { rustup component add clippy rustfmt }

# The GNU toolchain's bundled dlltool can't run on its own (it shells out to an
# assembler that isn't shipped). windows-sys needs dlltool, so fetch a portable
# llvm-mingw, whose dlltool is self-contained. Pinned for reproducibility.
$llvmVer = '20261117'
$llvmDir = Join-Path (Split-Path $env:CARGO_HOME -Parent) 'llvm-mingw'
if (-not (Test-Path (Join-Path $llvmDir 'bin\llvm-dlltool.exe'))) {
    New-Item -ItemType Directory -Force $dl | Out-Null
    $zip = Join-Path $dl "llvm-mingw-$llvmVer-ucrt-x86_64.zip"
    if (-not (Test-Path $zip)) {
        Write-Host "Downloading llvm-mingw $llvmVer (~190 MB)..."
        Invoke-WebRequest -UseBasicParsing -OutFile $zip `
            -Uri "https://github.com/mstorsjo/llvm-mingw/releases/download/$llvmVer/llvm-mingw-$llvmVer-ucrt-x86_64.zip"
    }
    $tmp = Join-Path $dl 'llvm-extract'
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force $tmp | Out-Null
    Invoke-Native 'extracting llvm-mingw' { tar -xf $zip -C $tmp }
    Move-Item (Get-ChildItem $tmp -Directory | Select-Object -First 1).FullName $llvmDir
    Remove-Item -Recurse -Force $tmp
}
rustc --version
cargo --version
