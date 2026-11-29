# Boot a recovery ISO in QEMU, to test it without a spare PC. Software
# emulation (no nested virtualisation needed), so WinPE takes 2-3 minutes
# to start. Drive it with tools\qmp.py (screenshots, clicks, typing).
#
#     .\tools\recovery-vm.ps1 -Iso D:\btu-recovery.iso [-Bios] [-Disk target.qcow2] [-Backups backups.vhd]
#
# QEMU is expected in $env:BTU_TOOLS\qemu (or .tools\qemu): extract the
# qemu.weilnetz.de Windows installer there with 7-Zip. -Disk is the disk to
# restore onto (made blank, 8 GB, when missing); -Backups a VHD holding .btu
# files. UEFI unless -Bios. QMP listens on 127.0.0.1:4444.
param(
    [Parameter(Mandatory)][string]$Iso,
    [switch]$Bios,
    [string]$Disk = (Join-Path $env:TEMP 'btu-recovery-target.qcow2'),
    [string]$Backups
)
$root = Split-Path $PSScriptRoot -Parent
$tools = if ($env:BTU_TOOLS) { $env:BTU_TOOLS } else { Join-Path $root '.tools' }
$q = Join-Path $tools 'qemu'
if (-not (Test-Path "$q\qemu-system-x86_64.exe")) { throw "QEMU is not in $q" }
if (-not (Test-Path $Disk)) { & "$q\qemu-img.exe" create -f qcow2 $Disk 8G | Out-Null }

$a = @('-machine', 'q35', '-m', '4096', '-smp', '4', '-accel', 'tcg,thread=multi,tb-size=1024', '-cpu', 'max',
       '-vga', 'std', '-display', 'sdl', '-qmp', 'tcp:127.0.0.1:4444,server,wait=off',
       '-usb', '-device', 'usb-tablet', '-netdev', 'user,id=n0', '-device', 'e1000e,netdev=n0',
       '-drive', "file=$Iso,media=cdrom,if=none,id=cd", '-device', 'ide-cd,drive=cd,bus=ide.0,bootindex=0',
       '-drive', "file=$Disk,if=none,id=d0", '-device', 'ide-hd,drive=d0,bus=ide.1')
if ($Backups) {
    $a += @('-drive', "file=$Backups,format=vpc,if=none,id=d1", '-device', 'ide-hd,drive=d1,bus=ide.2')
}
if (-not $Bios) {
    $vars = Join-Path $env:TEMP 'btu-recovery-vars.fd'
    Copy-Item "$q\share\edk2-i386-vars.fd" $vars -Force
    $a += @('-drive', "if=pflash,format=raw,readonly=on,file=$q\share\edk2-x86_64-code.fd",
            '-drive', "if=pflash,format=raw,file=$vars")
}
Start-Process -FilePath "$q\qemu-system-x86_64.exe" -ArgumentList $a
