# Follow a VM run's log (vmlink\test-vm\logs\<name>.log) as it is written,
# until its '=== exit N' line; exits with N. Without a name, lists the logs.
#
#     .\tools\vm-log.ps1 preview
#     .\tools\vm-log.ps1 preview -TimeoutSec 600
[CmdletBinding()]
param(
    [string]$Name,
    [int]$TimeoutSec = 1800
)

$root = Split-Path $PSScriptRoot -Parent
$dir = Join-Path $root 'vmlink\test-vm\logs'
if (-not $Name) {
    Get-ChildItem $dir -Filter *.log | Sort-Object LastWriteTime |
        Format-Table Name, Length, LastWriteTime -AutoSize
    exit 0
}
$log = Join-Path $dir "$Name.log"
$deadline = (Get-Date).AddSeconds($TimeoutSec)
while (-not (Test-Path $log)) {
    if ((Get-Date) -gt $deadline) { Write-Error "no log at $log"; exit 1 }
    Start-Sleep -Milliseconds 300
}
$seen = 0
while ($true) {
    $lines = @(Get-Content $log -Encoding UTF8 -ErrorAction SilentlyContinue)
    for ($i = $seen; $i -lt $lines.Count; $i++) {
        Write-Output $lines[$i]
        if ($lines[$i] -match '^=== exit (-?\d+)') { exit [int]$Matches[1] }
    }
    $seen = $lines.Count
    if ((Get-Date) -gt $deadline) { Write-Error 'timed out (the run may still be going)'; exit 1 }
    Start-Sleep -Milliseconds 300
}
