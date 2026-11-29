# Set up the VM end of the VM link (after vmlink-setup.ps1 has run on the host).
# Puts the share password and the runner (C:\backthatup\.work\run.ps1) on test-vm, then
# checks the VM can write to the share.
#
#     .\tools\vmlink-vm.ps1
[CmdletBinding()]
param(
    [string]$VmHost = 'test-vm.local',
    [string]$User = 'test-vm',
    [string]$HostAddress = '192.0.2.1'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$passFile = Join-Path $root '.tools\vmlink\btu-vm.pass'
if (-not (Test-Path $passFile)) { throw "Run tools\vmlink-setup.ps1 elevated first ($passFile is missing)." }
$pass = (Get-Content $passFile -Raw).Trim()
$share = "\\$HostAddress\btu-vm`$"
$account = "$env:COMPUTERNAME\btu-vm"

# The runner: map the share, run a command, append its output to
# logs\<name>.log line by line (so the host sees it live), end with an
# '=== exit N' line.
$runner = @'
param([Parameter(Mandatory)][string]$Name, [Parameter(Mandatory)][string]$Command)
$ProgressPreference = 'SilentlyContinue'
$share = '__SHARE__'
$pass = (Get-Content 'C:\backthatup\.work\vmlink\pass' -Raw).Trim()
net use $share /user:__ACCOUNT__ $pass 2>&1 | Out-Null
$log = Join-Path $share "logs\$Name.log"
function Write-Log([string]$line) { Add-Content -Path $log -Value $line -Encoding UTF8 }
Set-Content -Path $log -Value "=== $Name started $(Get-Date -Format s) on $env:COMPUTERNAME" -Encoding UTF8
$code = 0
try {
    $text = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String($Command))
    Write-Log "> $text"
    $global:LASTEXITCODE = 0
    & ([scriptblock]::Create($text)) *>&1 | ForEach-Object { Write-Log ("{0}  {1}" -f (Get-Date -Format 'HH:mm:ss'), $_) }
    if ($LASTEXITCODE) { $code = $LASTEXITCODE }
} catch {
    Write-Log "ERROR: $_"
    $code = 1
}
Write-Log "=== exit $code $(Get-Date -Format s)"
'@
$runner = $runner.Replace('__SHARE__', $share).Replace('__ACCOUNT__', $account)

$kh = Join-Path $root '.tools\ssh\known_hosts'
$opts = @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
          '-o', 'StrictHostKeyChecking=accept-new', '-o', "UserKnownHostsFile=$kh")
. (Join-Path $PSScriptRoot 'vm-host.ps1')
$target = "$User@$(Resolve-VmHost $VmHost)"

$setup = @"
`$ProgressPreference = 'SilentlyContinue'
New-Item -ItemType Directory -Force C:\backthatup\.work\vmlink | Out-Null
Set-Content -Path C:\backthatup\.work\vmlink\pass -Value '$pass' -NoNewline -Encoding ascii
`$acl = New-Object Security.AccessControl.FileSecurity
`$acl.SetAccessRuleProtection(`$true, `$false)
foreach (`$sid in @([Security.Principal.WindowsIdentity]::GetCurrent().User, 'S-1-5-18', 'S-1-5-32-544')) {
    `$id = New-Object Security.Principal.SecurityIdentifier(`$sid)
    `$acl.AddAccessRule((New-Object Security.AccessControl.FileSystemAccessRule(`$id, 'FullControl', 'Allow')))
}
Set-Acl C:\backthatup\.work\vmlink\pass `$acl
[IO.File]::WriteAllText('C:\backthatup\.work\run.ps1', [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('$([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($runner)))')))
net use $share /user:$account '$pass' | Out-Null
Set-Content -Path '$share\logs\link-check.txt' -Value "written by `$env:COMPUTERNAME at `$(Get-Date -Format s)"
Get-Content '$share\logs\link-check.txt'
"@
$b64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($setup))
ssh @opts $target "powershell -NoProfile -NonInteractive -EncodedCommand $b64"
exit $LASTEXITCODE
