# Run btu on the throwaway test VM over SSH.
#
#     .\tools\vm.ps1 drives              # copy target\release\btu.exe to the VM, run 'btu drives'
#     .\tools\vm.ps1 -Shell 'Get-Volume' # run an arbitrary PowerShell command on the VM
#
# The VM needs OpenSSH Server and this host's key in administrators_authorized_keys.
# known_hosts is kept in .tools\ssh so nothing is written to the host's C: drive.
[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$VmHost = 'test-vm.local',
    [string]$User = 'test-vm',
    [string]$Shell,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$BtuArgs
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$kh = Join-Path $root '.tools\ssh\known_hosts'
New-Item -ItemType Directory -Force (Split-Path $kh) | Out-Null
$opts = @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
          '-o', 'StrictHostKeyChecking=accept-new', '-o', "UserKnownHostsFile=$kh")
. (Join-Path $PSScriptRoot 'vm-host.ps1')
$target = "$User@$(Resolve-VmHost $VmHost)"
$remoteDir = 'C:\backthatup\.work'

if ($Shell) {
    # Send as -EncodedCommand: quotes in the command survive intact, which
    # they don't when passed through ssh.exe's own argument handling.
    $script = "`$ProgressPreference = 'SilentlyContinue'`n$Shell"
    $b64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
    ssh @opts $target "powershell -NoProfile -NonInteractive -EncodedCommand $b64"
    exit $LASTEXITCODE
}

$exe = Join-Path $root 'target\release\btu.exe'
if (-not (Test-Path $exe)) { throw "Build first: cargo build --release" }

ssh @opts $target "New-Item -ItemType Directory -Force $remoteDir | Out-Null"
scp -q @opts $exe "${target}:/$($remoteDir -replace '\\','/')/btu.exe"
if ($LASTEXITCODE -ne 0) { throw "scp failed ($LASTEXITCODE)" }

$quoted = ($BtuArgs | ForEach-Object { "'" + ($_ -replace "'", "''") + "'" }) -join ' '
ssh @opts $target "& '$remoteDir\btu.exe' $quoted; exit `$LASTEXITCODE"
exit $LASTEXITCODE
