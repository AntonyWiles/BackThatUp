# VM side of vmdest-setup.ps1: maps the host's test backup destination
# (\\<host>\btu-dest$, the host's D:\btu-test-dest) as a drive on test-vm,
# in the logged-in desktop session, now and at every logon. Uses the VM link
# password already on the VM (C:\backthatup\.work\vmlink\pass, put there by vmlink-vm.ps1).
#
#     .\tools\vmdest-vm.ps1            # set up and map T:
#     .\tools\vmdest-vm.ps1 -Remove    # unmap and remove the logon task
[CmdletBinding()]
param(
    [string]$Drive = 'T:',
    [string]$HostAddress = '192.0.2.1',
    [string]$Share = 'btu-dest$',
    [string]$Account = 'HOSTPC\btu-vm',
    [switch]$Remove,
    [string]$VmHost = 'test-vm.local',
    [string]$User = 'test-vm'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$kh = Join-Path $root '.tools\ssh\known_hosts'
$opts = @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
          '-o', 'StrictHostKeyChecking=accept-new', '-o', "UserKnownHostsFile=$kh")
. (Join-Path $PSScriptRoot 'vm-host.ps1')
$target = "$User@$(Resolve-VmHost $VmHost)"
$unc = "\\$HostAddress\$Share"

# Runs in the desktop session: map the drive, log the result.
$mapper = @"
`$pass = (Get-Content 'C:\backthatup\.work\vmlink\pass' -Raw).Trim()
net use $Drive /delete /y 2>&1 | Out-Null
# Saved in Credential Manager too, so an elevated BackThatUp (its own logon
# session, which can't see this mapping) can map the share again silently.
cmdkey /add:$HostAddress /user:$Account /pass:`$pass | Out-Null
`$out = net use $Drive '$unc' /user:$Account `$pass /persistent:no 2>&1
Set-Content C:\backthatup\.work\vmlink\map-dest.log -Value ("`$(Get-Date -Format s) exit `$LASTEXITCODE`r`n" + (`$out -join "`r`n"))
"@

$vm = if ($Remove) {
@"
Unregister-ScheduledTask -TaskName btu-map-dest -Confirm:`$false -ErrorAction SilentlyContinue
Remove-Item C:\backthatup\.work\map-dest.ps1 -ErrorAction SilentlyContinue
`$a = New-ScheduledTaskAction -Execute 'net.exe' -Argument 'use $Drive /delete /y'
`$p = New-ScheduledTaskPrincipal -UserId "`$env:USERDOMAIN\`$env:USERNAME" -LogonType Interactive
Register-ScheduledTask -TaskName btu-unmap-dest -Action `$a -Principal `$p -Force | Out-Null
Start-ScheduledTask -TaskName btu-unmap-dest; Start-Sleep 3
Unregister-ScheduledTask -TaskName btu-unmap-dest -Confirm:`$false
'removed'
"@
} else {
@"
[IO.File]::WriteAllText('C:\backthatup\.work\map-dest.ps1', [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('$([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($mapper)))')))
`$a = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\backthatup\.work\map-dest.ps1'
`$p = New-ScheduledTaskPrincipal -UserId "`$env:USERDOMAIN\`$env:USERNAME" -LogonType Interactive
`$t = New-ScheduledTaskTrigger -AtLogOn -User "`$env:USERDOMAIN\`$env:USERNAME"
Register-ScheduledTask -TaskName btu-map-dest -Action `$a -Principal `$p -Trigger `$t -Force | Out-Null
Remove-Item C:\backthatup\.work\vmlink\map-dest.log -ErrorAction SilentlyContinue
Start-ScheduledTask -TaskName btu-map-dest
for (`$i = 0; `$i -lt 60 -and -not (Test-Path C:\backthatup\.work\vmlink\map-dest.log); `$i++) { Start-Sleep -Milliseconds 250 }
Get-Content C:\backthatup\.work\vmlink\map-dest.log
# Check write access from this (SSH) session too, over the UNC path.
`$pass = (Get-Content 'C:\backthatup\.work\vmlink\pass' -Raw).Trim()
net use '$unc' /user:$Account `$pass 2>&1 | Out-Null
`$f = '$unc\vm-write-check.txt'
Set-Content `$f "written by `$env:COMPUTERNAME at `$(Get-Date -Format s)"
"write check: " + (Get-Content `$f)
Remove-Item `$f
net use '$unc' /delete /y 2>&1 | Out-Null
"@
}
$b64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes("`$ProgressPreference='SilentlyContinue'`n$vm"))
ssh @opts $target "powershell -NoProfile -NonInteractive -EncodedCommand $b64"
exit $LASTEXITCODE
