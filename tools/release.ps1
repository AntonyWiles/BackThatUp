# Build the release and put it in its one place: dist\btu.exe.
#
#     .\tools\release.ps1
#
# cargo writes target\release\btu.exe; it is moved into dist, never copied,
# so there is only ever one btu.exe. Running copies are stopped first so
# the file can be replaced.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
. (Join-Path $PSScriptRoot 'env.ps1')

Push-Location $root
try {
    # cargo reports progress on stderr, which Windows PowerShell turns into
    # errors under 'Stop': judge it by its exit code instead.
    $ErrorActionPreference = 'Continue'
    cargo build --release
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($code -ne 0) { throw "cargo build failed ($code)" }

    $built = Join-Path $root 'target\release\btu.exe'
    $dist = Join-Path $root 'dist\btu.exe'
    Get-Process btu -ErrorAction SilentlyContinue | ForEach-Object {
        $p = $_.Id
        try {
            Stop-Process -Id $p -Force -ErrorAction Stop
            Wait-Process -Id $p -Timeout 10 -ErrorAction SilentlyContinue
        } catch {
            # Never leave a second btu.exe behind in target.
            Remove-Item $built -Force -ErrorAction SilentlyContinue
            throw "btu (pid $p) is running as administrator; close it and run this again"
        }
    }
    New-Item -ItemType Directory -Force (Split-Path $dist) | Out-Null
    Move-Item $built $dist -Force
    # Left by renaming a locked exe aside; never kept.
    Remove-Item (Join-Path $root 'target\release\btu.old*.exe') -Force -ErrorAction SilentlyContinue
    Write-Output "dist\btu.exe ($([math]::Round((Get-Item $dist).Length / 1MB, 1)) MB)"
} finally {
    Pop-Location
}
