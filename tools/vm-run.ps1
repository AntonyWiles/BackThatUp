# Start a command on test-vm without waiting for it. Its output is written,
# line by line, to vmlink\test-vm\logs\<name>.log on this machine (through the
# VM link share), ending with an '=== exit N' line.
#
#     .\tools\vm-run.ps1 -Name preview clean --top 3      # btu command (copies the release build)
#     .\tools\vm-run.ps1 -Name tests -Shell 'C:\backthatup\.work\tests\clean-*.exe'
#     .\tools\vm-run.ps1 -Name preview -Wait clean        # ...and follow the log until it ends
#     .\tools\vm-log.ps1 preview                          # follow a run's log
[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Mandatory)][string]$Name,
    [string]$Shell,
    [switch]$Wait,
    [string]$VmHost = 'test-vm.local',
    [string]$User = 'test-vm',
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$BtuArgs
)

$ErrorActionPreference = 'Stop'
if ($Name -notmatch '^[\w.-]+$') { throw "Name must be letters, digits, '.', '-' or '_'." }
$root = Split-Path $PSScriptRoot -Parent
$kh = Join-Path $root '.tools\ssh\known_hosts'
$opts = @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
          '-o', 'StrictHostKeyChecking=accept-new', '-o', "UserKnownHostsFile=$kh")
. (Join-Path $PSScriptRoot 'vm-host.ps1')
$target = "$User@$(Resolve-VmHost $VmHost)"
$log = Join-Path $root "vmlink\test-vm\logs\$Name.log"

if ($Shell) {
    $command = $Shell
} else {
    if (-not $BtuArgs) { throw 'Give a btu command or -Shell.' }
    $exe = Join-Path $root 'target\release\btu.exe'
    if (-not (Test-Path $exe)) { throw 'Build first: cargo build --release' }
    scp -q @opts $exe "${target}:/C:/backthatup/.work/btu.exe"
    if ($LASTEXITCODE -ne 0) { throw "scp failed ($LASTEXITCODE)" }
    $quoted = ($BtuArgs | ForEach-Object { "'" + ($_ -replace "'", "''") + "'" }) -join ' '
    $command = "& 'C:\backthatup\.work\btu.exe' $quoted"
}

Remove-Item $log -ErrorAction SilentlyContinue
$cmdB64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
# Win32_Process.Create puts the run outside the SSH session, so it carries
# on after ssh returns.
$launch = "`$ProgressPreference = 'SilentlyContinue'; " +
    "`$r = Invoke-CimMethod Win32_Process -MethodName Create -Arguments @{ CommandLine = " +
    "'powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File C:\backthatup\.work\run.ps1 -Name $Name -Command $cmdB64' }; " +
    "if (`$r.ReturnValue -ne 0) { Write-Error ('start failed: ' + `$r.ReturnValue); exit 1 }; 'started pid ' + `$r.ProcessId"
$b64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($launch))
ssh @opts $target "powershell -NoProfile -NonInteractive -EncodedCommand $b64"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Output "log: $log"
if ($Wait) {
    & (Join-Path $PSScriptRoot 'vm-log.ps1') $Name
    exit $LASTEXITCODE
}
