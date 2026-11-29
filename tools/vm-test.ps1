# Build the test executables on this machine and run them on the test-vm VM.
# Nothing is executed on the host: all testing happens on the VM.
#
#     .\tools\vm-test.ps1
#     .\tools\vm-test.ps1 -Detach       # start the run and return; follow it with vm-log.ps1 tests
[CmdletBinding()]
param(
    [switch]$Detach,
    [string]$Name = 'tests',
    [string]$VmHost = 'test-vm.local',
    [string]$User = 'test-vm'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
. (Join-Path $PSScriptRoot 'env.ps1')

# Build only; collect the test executables cargo produced. (cargo writes
# progress to stderr, which Windows PowerShell treats as an error under Stop.)
$ErrorActionPreference = 'Continue'
# No debug info and stripped: the executables get copied over the network.
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:CARGO_PROFILE_DEV_STRIP = 'symbols'
$json = cargo test --no-run --message-format=json 2>$null
$ErrorActionPreference = 'Stop'
$exes = $json |
    ForEach-Object { try { $_ | ConvertFrom-Json } catch {} } |
    Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable -and $_.profile.test } |
    ForEach-Object { $_.executable } | Sort-Object -Unique
if (-not $exes) { throw 'no test executables were built' }

$kh = Join-Path $root '.tools\ssh\known_hosts'
$opts = @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
          '-o', 'StrictHostKeyChecking=accept-new', '-o', "UserKnownHostsFile=$kh")
. (Join-Path $PSScriptRoot 'vm-host.ps1')
$target = "$User@$(Resolve-VmHost $VmHost)"
$remote = 'C:\backthatup\.work\tests'

ssh @opts $target "Remove-Item -Recurse -Force $remote -ErrorAction SilentlyContinue; New-Item -ItemType Directory -Force $remote | Out-Null"
foreach ($e in $exes) {
    scp -q @opts $e "${target}:/$($remote -replace '\\','/')/"
    if ($LASTEXITCODE -ne 0) { throw "scp failed for $e" }
}

$names = ($exes | ForEach-Object { "'" + (Split-Path $_ -Leaf) + "'" }) -join ','
$script = @"
`$ProgressPreference = 'SilentlyContinue'
`$failed = 0
foreach (`$n in @($names)) {
    `$out = & "$remote\`$n" 2>&1 | Out-String
    `$sum = (`$out -split "``n" | Where-Object { `$_ -match '^test result:' }) -join ' '
    if (`$LASTEXITCODE -ne 0) { `$failed++; Write-Output "FAILED `$n"; Write-Output `$out }
    else { Write-Output ("ok     {0,-40} {1}" -f (`$n -replace '-[0-9a-f]{16}\.exe$',''), `$sum) }
}
"@
if ($Detach) {
    # The runner turns LASTEXITCODE into the log's '=== exit N' line.
    & (Join-Path $PSScriptRoot 'vm-run.ps1') -Name $Name -Shell ($script + "`n`$global:LASTEXITCODE = `$failed")
    exit $LASTEXITCODE
}
$b64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script + "`nexit `$failed"))
ssh @opts $target "powershell -NoProfile -NonInteractive -EncodedCommand $b64"
exit $LASTEXITCODE
