# Drive the GUI on the test-vm VM's desktop (the logged-in session), from the
# old host. Not needed now the checkout lives in the VM: run btu.exe directly.
#
#     .\tools\vm-gui.ps1 -Start                  # copy btu.exe, open the window (with --api)
#     .\tools\vm-gui.ps1 -Ctl state              # drive it through the control API ('btu ctl')
#     .\tools\vm-gui.ps1 -Ctl tab,tab=restore    # command plus key=value arguments
#     .\tools\vm-gui.ps1 -Ctl screenshot -Shot x # API screenshot, fetched to scratch\vm-x.png
#     .\tools\vm-gui.ps1 -Click 300,47 -Shot tab # click (window coords), screenshot
#     .\tools\vm-gui.ps1 -Type 'C:\data'         # type text into the focused field
#     .\tools\vm-gui.ps1 -Stop
#
# Screenshots are copied to scratch\vm-<name>.png. Uses a scheduled task with
# an interactive logon, because SSH sessions have no desktop.
[CmdletBinding()]
param(
    [switch]$Start,
    [string[]]$Ctl,
    [string]$Config = 'C:\backthatup\.work\cfg\config.json',
    [int[]]$Click,
    [string]$Type,
    [string]$Keys,
    [string]$Shot,
    [switch]$Stop,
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

function Invoke-Vm([string]$ps) {
    $b64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes("`$ProgressPreference='SilentlyContinue'`n$ps"))
    ssh @opts $target "powershell -NoProfile -NonInteractive -EncodedCommand $b64"
}

# Run a PowerShell script on the VM's desktop and wait for it to finish.
function Invoke-Desktop([string]$ps, [int]$wait = 20) {
    $b64 = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($ps))
    Invoke-Vm @"
`$a = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NoProfile -WindowStyle Hidden -EncodedCommand $b64'
`$p = New-ScheduledTaskPrincipal -UserId "`$env:USERDOMAIN\`$env:USERNAME" -LogonType Interactive
Register-ScheduledTask -TaskName btu-desktop -Action `$a -Principal `$p -Force | Out-Null
Start-ScheduledTask -TaskName btu-desktop
for (`$i = 0; `$i -lt $wait * 4; `$i++) {
    Start-Sleep -Milliseconds 250
    if ((Get-ScheduledTask -TaskName btu-desktop).State -ne 'Running') { break }
}
Unregister-ScheduledTask -TaskName btu-desktop -Confirm:`$false
"@
}

$win32 = @'
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System; using System.Runtime.InteropServices;
public class W {
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(int f, int x, int y, int d, int e);
  public struct RECT { public int L, T, R, B; }
}
"@
$p = Get-Process btu -ErrorAction SilentlyContinue | Where-Object MainWindowTitle -eq 'BackThatUp' | Select-Object -First 1
if (-not $p) { 'no window' | Set-Content C:\backthatup\.work\gui-error.txt; exit 1 }
[W]::SetForegroundWindow($p.MainWindowHandle) | Out-Null
Start-Sleep -Milliseconds 300
$r = New-Object W+RECT; [W]::GetWindowRect($p.MainWindowHandle, [ref]$r) | Out-Null
'@

if ($Start) {
    # A running window locks btu.exe; close it before copying the new build.
    Invoke-Vm 'Get-Process btu -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep -Milliseconds 500'
    & (Join-Path $PSScriptRoot 'vm.ps1') version | Out-Null
    Invoke-Desktop "Get-Process btu -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Process C:\backthatup\.work\btu.exe -ArgumentList 'gui','--api','--config','$Config'" 10
    Start-Sleep 3
}

if ($Ctl) {
    $a = ($Ctl | ForEach-Object { "'" + ($_ -replace "'", "''") + "'" }) -join ' '
    if ($Ctl[0] -eq 'screenshot') { $a += " 'path=C:\backthatup\.work\shot.png'" }
    Invoke-Vm "& C:\backthatup\.work\btu.exe --config '$Config' ctl $a; exit `$LASTEXITCODE"
    if ($Ctl[0] -eq 'screenshot') {
        $name = if ($Shot) { $Shot } else { 'api' }
        $out = Join-Path $root "scratch\vm-$name.png"
        scp -q @opts "${target}:/C:/backthatup/.work/shot.png" $out
        if ($LASTEXITCODE -ne 0) { throw 'could not fetch the screenshot' }
        Write-Output $out
    }
} elseif ($Click -or $Type -or $Keys -or $Shot) {
    $ps = $win32
    if ($Click) {
        $ps += "`n[W]::SetCursorPos(`$r.L + $($Click[0]), `$r.T + $($Click[1])) | Out-Null; Start-Sleep -Milliseconds 100; [W]::mouse_event(2,0,0,0,0); [W]::mouse_event(4,0,0,0,0); Start-Sleep -Milliseconds 800"
    }
    if ($Type) {
        $escaped = $Type -replace "'", "''" -replace '([+^%~(){}\[\]])', '{$1}'
        $ps += "`nAdd-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('$escaped'); Start-Sleep -Milliseconds 500"
    }
    if ($Keys) {
        # Raw SendKeys syntax, e.g. '{ENTER}' or '{TAB}'.
        $ps += "`nAdd-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('$($Keys -replace "'", "''")'); Start-Sleep -Milliseconds 500"
    }
    if ($Shot) {
        $ps += "`n`$w = `$r.R - `$r.L; `$h = `$r.B - `$r.T; `$bmp = New-Object System.Drawing.Bitmap `$w, `$h; `$g = [System.Drawing.Graphics]::FromImage(`$bmp); `$g.CopyFromScreen(`$r.L, `$r.T, 0, 0, `$bmp.Size); `$bmp.Save('C:\backthatup\.work\shot.png')"
    }
    Invoke-Desktop $ps 20
    if ($Shot) {
        $out = Join-Path $root "scratch\vm-$Shot.png"
        scp -q @opts "${target}:/C:/backthatup/.work/shot.png" $out
        if ($LASTEXITCODE -ne 0) { throw 'could not fetch the screenshot' }
        Write-Output $out
    }
}

if ($Stop) {
    Invoke-Vm 'Get-Process btu -ErrorAction SilentlyContinue | Stop-Process -Force'
}
