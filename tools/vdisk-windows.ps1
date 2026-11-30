# Make the Windows-side test virtual disks in .work\vdisk\guests (needs admin:
# run it through .work\elev\run.sh). No Hyper-V needed: diskpart makes and
# attaches the vhd/vhdx files, including differencing children.
#
#     .\tools\vdisk-windows.ps1 [-Only winpe-bios,winpe-uefi,bitlocker,chain-vhdx,chain-vhd]
#     .\tools\vdisk-windows.ps1 -Only patch-bios|patch-uefi [-SaveData DIR]
#         (rewrite the guest script in an existing WinPE disk, empty its \data,
#          copying it to DIR first: how to collect a writer run)
#
#   winpe-bios.vhdx      MBR, one active NTFS partition, WinRE applied flat, bcdboot BIOS
#   winpe-uefi.vhdx      GPT: ESP (FAT32) + MSR + NTFS, WinRE applied flat, bcdboot UEFI
#   winpe-bitlocker.vhdx GPT: NTFS "Plain" + NTFS "Locked" (BitLocker, password, used space only)
#   chain-base.vhdx <- chain-child1.avhdx <- chain-child2.avhdx   (GPT, one NTFS partition)
#   chain-base.vhd  <- chain-child.vhd                            (MBR, one NTFS partition)
#
# WinRE comes from .work\vdisk\winre\Winre.wim (a copy of this PC's). The
# guests' winpeshl.ini starts \btu-guest.cmd instead of recovery; that script
# writes numbered files into C:\data when QEMU says -smbios type=1,version=btu-writer
# (tools\vdisk-guest.ps1 -Writer). File lists with SHA-256 go to guests\*.files.json.
param([string[]]$Only = @('winpe-bios', 'winpe-uefi', 'bitlocker', 'chain-vhdx', 'chain-vhd'), [string]$SaveData)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$g = Join-Path $root '.work\vdisk\guests'
$scratch = Join-Path $root '.work\vdisk\scratch'
$wim = Join-Path $root '.work\vdisk\winre\Winre.wim'
New-Item -ItemType Directory -Force $g, $scratch | Out-Null
$BitLockerPassword = -join ((48..57) + (65..90) + (97..122) | Get-Random -Count 24 | ForEach-Object { [char]$_ })

function Invoke-Diskpart([string]$text) {
    $f = Join-Path $scratch 'diskpart.txt'
    Set-Content -Path $f -Value $text -Encoding ascii
    $out = diskpart /s $f | Out-String
    Remove-Item $f
    if ($LASTEXITCODE) { throw "diskpart failed ($LASTEXITCODE): $text`n$out" }
    $out
}

function Get-VdiskLetter([string]$vhd, [string]$label) {
    # letters are given by "assign" without a letter (picked ones clash with
    # letters other sessions hold); look them up by volume label
    for ($i = 0; $i -lt 20; $i++) {
        $v = Get-DiskImage -ImagePath $vhd | Get-Disk | Get-Partition | Get-Volume -ErrorAction SilentlyContinue |
            Where-Object { $_.FileSystemLabel -eq $label -and $_.DriveLetter }
        if ($v) { return "$($v[0].DriveLetter)" }
        if ($i -eq 5) {
            Get-DiskImage -ImagePath $vhd | Get-Disk | Get-Partition |
                Where-Object { ($_ | Get-Volume -ErrorAction SilentlyContinue).FileSystemLabel -eq $label } |
                Add-PartitionAccessPath -AssignDriveLetter -ErrorAction SilentlyContinue
        }
        Start-Sleep 1
    }
    throw "no drive letter for $label on $vhd"
}

function Remove-Vdisk([string]$path) {
    if (Test-Path $path) {
        Invoke-Diskpart "select vdisk file=`"$path`"`ndetach vdisk noerr" | Out-Null
        Remove-Item $path -Force
    }
}

function Write-TestFiles([string]$dir, [string]$tag) {
    # small deterministic set of files; returns nothing
    New-Item -ItemType Directory -Force "$dir\docs\nested\deeper" | Out-Null
    Set-Content "$dir\docs\readme.txt" "level $tag readme" -Encoding ascii
    Set-Content "$dir\docs\nested\deeper\deep.txt" "deep file written at $tag" -Encoding ascii
    $rng = New-Object System.Random 42
    $buf = New-Object byte[] (3MB + 123)
    $rng.NextBytes($buf)
    [IO.File]::WriteAllBytes("$dir\big-3mb.bin", $buf)
}

function Get-FileList([string]$dir) {
    Get-ChildItem -LiteralPath $dir -Recurse -Force -File -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -notmatch '\\System Volume Information\\' } |
        ForEach-Object {
            [pscustomobject]@{ path = $_.FullName.Substring($dir.Length).Replace('\', '/'); size = $_.Length
                               sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLower() }
        } | Sort-Object path
}

$guestCmd = @'
@echo off
rem btu test guest: started by winpeshl.ini instead of Windows RE
set BV=
for /f "tokens=2,*" %%a in ('reg query HKLM\HARDWARE\DESCRIPTION\System\BIOS /v SystemVersion 2^>nul ^| find "SystemVersion"') do set BV=%%b
echo btu-guest booted %DATE% %TIME% bios-version=%BV%
echo btu-guest booted %DATE% %TIME% bios-version=%BV%>>%SYSTEMDRIVE%\boot-log.txt
if /i not "%BV%"=="btu-writer" goto :eof
if not exist %SYSTEMDRIVE%\data mkdir %SYSTEMDRIVE%\data
set n=0
if exist %SYSTEMDRIVE%\data\last.txt set /p n=<%SYSTEMDRIVE%\data\last.txt
echo writer: continuing after %n%
:loop
set /a n+=1
set p=00000000%n%
set p=%p:~-8%
(
  echo seq=%n%
  for /l %%i in (1,1,40) do echo %n% %%i %RANDOM%%RANDOM%%RANDOM%%RANDOM%%RANDOM%%RANDOM%%RANDOM%%RANDOM%
  echo end=%n%
) > %SYSTEMDRIVE%\data\tmp.txt
move /y %SYSTEMDRIVE%\data\tmp.txt %SYSTEMDRIVE%\data\%p%.txt >nul
>%SYSTEMDRIVE%\data\last.txt echo %n%
>>%SYSTEMDRIVE%\data\log.txt echo %n% %DATE% %TIME%
title writer %n%
ping -n 2 127.0.0.1 >nul
goto loop
'@

$winpeshl = "[LaunchApps]`r`n%SYSTEMROOT%\System32\wpeinit.exe`r`n%SYSTEMROOT%\System32\cmd.exe, /k %SYSTEMDRIVE%\btu-guest.cmd`r`n"

function New-WinPE([string]$name, [switch]$Uefi) {
    $vhd = "$g\$name.vhdx"
    Remove-Vdisk $vhd
    if ($Uefi) {
        $dp = "create vdisk file=`"$vhd`" maximum=2048 type=expandable`nattach vdisk`nconvert gpt`n" +
              "create partition efi size=100`nformat quick fs=fat32 label=SYSTEM`nassign`n" +
              "create partition msr size=16`ncreate partition primary`nformat quick fs=ntfs label=WinPE`nassign`n"
    } else {
        $dp = "create vdisk file=`"$vhd`" maximum=2048 type=expandable`nattach vdisk`nconvert mbr`n" +
              "create partition primary`nformat quick fs=ntfs label=WinPE`nactive`nassign`n"
    }
    Invoke-Diskpart $dp
    $w = Get-VdiskLetter $vhd 'WinPE'
    $s = if ($Uefi) { Get-VdiskLetter $vhd 'SYSTEM' } else { $w }
    "WinPE on ${w}:, system partition ${s}:"
    dism /English /Apply-Image /ImageFile:"$wim" /Index:1 /ApplyDir:"${w}:\" /Compact
    if ($LASTEXITCODE) { throw "dism failed ($LASTEXITCODE)" }
    $fw = if ($Uefi) { 'UEFI' } else { 'BIOS' }
    bcdboot "${w}:\Windows" /s "${s}:" /f $fw
    if ($LASTEXITCODE) { throw "bcdboot failed ($LASTEXITCODE)" }
    $ini = "${w}:\Windows\System32\winpeshl.ini"
    if (Test-Path $ini) { Copy-Item $ini "${w}:\Windows\System32\winpeshl.ini.winre" -Force }
    [IO.File]::WriteAllText($ini, $winpeshl, [Text.Encoding]::ASCII)
    [IO.File]::WriteAllText("${w}:\btu-guest.cmd", $guestCmd.Replace("`r`n", "`n").Replace("`n", "`r`n"), [Text.Encoding]::ASCII)
    New-Item -ItemType Directory -Force "${w}:\data" | Out-Null
    "has PowerShell: $(Test-Path "${w}:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")"
    "used on ${w}: $([math]::Round(((Get-Volume -DriveLetter $w).Size - (Get-Volume -DriveLetter $w).SizeRemaining) / 1MB)) MB"
    Invoke-Diskpart "select vdisk file=`"$vhd`"`ndetach vdisk`nattach vdisk readonly`ncompact vdisk`ndetach vdisk"
    "made $vhd ($([math]::Round((Get-Item $vhd).Length / 1MB)) MB on disk)"
}

function New-Bitlocker {
    $vhd = "$g\winpe-bitlocker.vhdx"
    Remove-Vdisk $vhd
    Invoke-Diskpart ("create vdisk file=`"$vhd`" maximum=1024 type=expandable`nattach vdisk`nconvert gpt`n" +
                     "create partition primary size=300`nformat quick fs=ntfs label=Plain`nassign`n" +
                     "create partition primary`nformat quick fs=ntfs label=Locked`nassign`n")
    $a = Get-VdiskLetter $vhd 'Plain'
    $b = Get-VdiskLetter $vhd 'Locked'
    Write-TestFiles "${a}:" 'plain'
    Write-TestFiles "${b}:" 'locked'
    Set-Content "${b}:\secret.txt" 'inside the bitlocker volume' -Encoding ascii
    $lists = [ordered]@{ plain = @(Get-FileList "${a}:"); locked = @(Get-FileList "${b}:") }
    $pw = ConvertTo-SecureString $BitLockerPassword -AsPlainText -Force
    Enable-BitLocker -MountPoint "${b}:" -PasswordProtector -Password $pw -UsedSpaceOnly -EncryptionMethod XtsAes128 | Out-Null
    do { Start-Sleep 3; $v = Get-BitLockerVolume -MountPoint "${b}:"; "bitlocker: $($v.VolumeStatus) $($v.EncryptionPercentage)%" } while ($v.VolumeStatus -ne 'FullyEncrypted')
    manage-bde -status "${b}:"
    $lists['password'] = $BitLockerPassword
    $lists['encryption'] = 'XtsAes128, used space only, password protector'
    $lists | ConvertTo-Json -Depth 5 | Set-Content "$g\winpe-bitlocker.files.json" -Encoding utf8
    Invoke-Diskpart "select vdisk file=`"$vhd`"`ndetach vdisk"
    "made $vhd"
}

function New-Chain([string]$ext) {
    $base = "$g\chain-base.$ext"
    if ($ext -eq 'vhdx') { $kids = "$g\chain-child1.avhdx", "$g\chain-child2.avhdx" } else { $kids = @("$g\chain-child.vhd") }
    foreach ($k in $kids) { Remove-Vdisk $k }
    Remove-Vdisk $base
    $pt = if ($ext -eq 'vhdx') { 'gpt' } else { 'mbr' }
    Invoke-Diskpart ("create vdisk file=`"$base`" maximum=1024 type=expandable`nattach vdisk`nconvert $pt`n" +
                     "create partition primary`nformat quick fs=ntfs label=Chain`nassign`n")
    $l = Get-VdiskLetter $base 'Chain'
    Write-TestFiles "${l}:" 'base'
    Set-Content "${l}:\level.txt" 'base' -Encoding ascii
    Set-Content "${l}:\only-in-base.txt" 'deleted in the first child' -Encoding ascii
    Set-Content "${l}:\changes.txt" "base`r`n" -Encoding ascii
    $levels = [ordered]@{}
    $levels[(Split-Path $base -Leaf)] = [ordered]@{ changes = 'created: docs\, big-3mb.bin, level.txt=base, only-in-base.txt, changes.txt'; files = @(Get-FileList "${l}:") }
    Invoke-Diskpart "select vdisk file=`"$base`"`ndetach vdisk" | Out-Null
    $parent = $base
    $i = 0
    foreach ($k in $kids) {
        $i++
        # diskpart wants .vhd/.vhdx names: make it as .vhdx, then name it .avhdx before anything points at it
        $made = if ($k.EndsWith('.avhdx')) { $k.Substring(0, $k.Length - 6) + '.vhdx' } else { $k }
        Invoke-Diskpart "create vdisk file=`"$made`" parent=`"$parent`""
        if ($made -ne $k) {
            try { Move-Item $made $k } catch { throw }
        }
        Invoke-Diskpart "select vdisk file=`"$k`"`nattach vdisk"
        $l = Get-VdiskLetter $k 'Chain'
        Set-Content "${l}:\level.txt" "child$i" -Encoding ascii
        Add-Content "${l}:\changes.txt" "child$i" -Encoding ascii
        Set-Content "${l}:\added-in-child$i.txt" "new in child $i" -Encoding ascii
        if ($i -eq 1) {
            Remove-Item "${l}:\only-in-base.txt"
            $fs = [IO.File]::Open("${l}:\big-3mb.bin", 'Open', 'ReadWrite')
            $fs.Position = 1MB; $fs.Write([byte[]](1..255), 0, 255); $fs.Close()
            $what = 'level.txt=child1, changes.txt += child1, added-in-child1.txt, deleted only-in-base.txt, big-3mb.bin bytes 1..255 written at offset 1 MiB'
        } else {
            Set-Content "${l}:\docs\readme.txt" "level child$i readme" -Encoding ascii
            $what = "level.txt=child$i, changes.txt += child$i, added-in-child$i.txt, docs\readme.txt rewritten"
        }
        $levels[(Split-Path $k -Leaf)] = [ordered]@{ parent = (Split-Path $parent -Leaf); changes = $what; files = @(Get-FileList "${l}:") }
        Invoke-Diskpart "select vdisk file=`"$k`"`ndetach vdisk" | Out-Null
        $parent = $k
    }
    $levels | ConvertTo-Json -Depth 6 | Set-Content "$g\chain-$ext.files.json" -Encoding utf8
    "made chain $ext"
}

function Update-GuestCmd([string]$name, [string]$saveData) {
    # rewrite btu-guest.cmd and winpeshl.ini in an existing WinPE disk and empty
    # its data folder (copied to $saveData first when given)
    $vhd = "$g\$name.vhdx"
    Invoke-Diskpart "select vdisk file=`"$vhd`"`nattach vdisk" | Out-Null
    $w = Get-VdiskLetter $vhd 'WinPE'
    if ($saveData) { Remove-Item -Recurse -Force $saveData -ErrorAction SilentlyContinue; Copy-Item -Recurse "${w}:\data" $saveData }
    [IO.File]::WriteAllText("${w}:\Windows\System32\winpeshl.ini", $winpeshl, [Text.Encoding]::ASCII)
    [IO.File]::WriteAllText("${w}:\btu-guest.cmd", $guestCmd.Replace("`r`n", "`n").Replace("`n", "`r`n"), [Text.Encoding]::ASCII)
    Remove-Item -Recurse -Force "${w}:\data\*", "${w}:\boot-log.txt" -ErrorAction SilentlyContinue
    Invoke-Diskpart "select vdisk file=`"$vhd`"`ndetach vdisk" | Out-Null
    "updated $vhd"
}

if ($Only -contains 'patch-bios') { Update-GuestCmd 'winpe-bios' $SaveData }
if ($Only -contains 'patch-uefi') { Update-GuestCmd 'winpe-uefi' $SaveData }
if ($Only -contains 'winpe-bios') { New-WinPE 'winpe-bios' }
if ($Only -contains 'winpe-uefi') { New-WinPE 'winpe-uefi' -Uefi }
if ($Only -contains 'bitlocker') { New-Bitlocker }
if ($Only -contains 'chain-vhdx') { New-Chain 'vhdx' }
if ($Only -contains 'chain-vhd') { New-Chain 'vhd' }
