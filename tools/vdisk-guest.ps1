# Boot a test guest straight from its virtual disk file in QEMU (software
# emulation), e.g. one of the disks in .work\vdisk\guests, so it can be
# backed up while it runs.
#
#     .\tools\vdisk-guest.ps1 -Disk .work\vdisk\guests\alpine-bios.vhdx [-Uefi] [-Writer]
#         [-Bus ahci|virtio] [-Headless] [-Snapshot] [-Mem 768] [-Qmp 4445] [-Wait]
#
# Format from the extension: .vhdx -> vhdx, .vhd -> vpc, .img/.raw -> raw,
# .qcow2. QEMU cannot open differencing vhdx (.avhdx). -Writer tells the guest
# (through SMBIOS: system version "btu-writer") to keep writing numbered files
# into /data (Alpine) or C:\data (WinPE); check a restored copy with
# tools\vdisk-check.py. Serial console goes to .work\vdisk\scratch\<disk>.serial.log
# (Alpine guests log in as root, no password; the writer also logs there).
# -Snapshot keeps the disk file unchanged. QMP listens on 127.0.0.1:<Qmp>
# (drive it with tools\qmp.py after changing its port, or just close the window).
param(
    [Parameter(Mandatory)][string]$Disk,
    [switch]$Uefi,
    [switch]$Writer,
    [ValidateSet('ahci', 'virtio')][string]$Bus = 'ahci',
    [switch]$Headless,
    [switch]$Snapshot,
    [int]$Mem = 768,
    [int]$Qmp = 4445,
    [switch]$Wait
)
$root = Split-Path $PSScriptRoot -Parent
$q = Join-Path $root '.tools\qemu'
$Disk = (Resolve-Path $Disk).Path
$ext = [IO.Path]::GetExtension($Disk).ToLower()
$fmt = @{ '.vhdx' = 'vhdx'; '.avhdx' = 'vhdx'; '.vhd' = 'vpc'; '.qcow2' = 'qcow2'; '.img' = 'raw'; '.raw' = 'raw' }[$ext]
if (-not $fmt) { throw "unknown disk format: $Disk" }
$scratch = Join-Path $root '.work\vdisk\scratch'
New-Item -ItemType Directory -Force $scratch | Out-Null
$name = [IO.Path]::GetFileNameWithoutExtension($Disk)
$serial = Join-Path $scratch "$name.serial.log"

$drive = "file=$Disk,format=$fmt,if=none,id=d0,cache=writeback"
if ($Snapshot) { $drive += ',snapshot=on' }
$a = @('-machine', 'q35', '-m', "$Mem", '-smp', '4', '-accel', 'tcg,thread=multi,tb-size=512', '-cpu', 'max',
       '-name', $name, '-qmp', "tcp:127.0.0.1:$Qmp,server,wait=off", '-serial', "file:$serial",
       '-netdev', 'user,id=n0', '-device', 'e1000e,netdev=n0', '-usb', '-device', 'usb-tablet',
       '-drive', $drive)
if ($Bus -eq 'virtio') { $a += @('-device', 'virtio-blk-pci,drive=d0,bootindex=0') }
else { $a += @('-device', 'ide-hd,drive=d0,bus=ide.0,bootindex=0') }
if ($Headless) { $a += @('-display', 'none') } else { $a += @('-vga', 'std', '-display', 'sdl') }
if ($Writer) { $a += @('-smbios', 'type=1,version=btu-writer') }
if ($Uefi) {
    $vars = Join-Path $scratch "$name-vars.fd"
    Copy-Item "$q\share\edk2-i386-vars.fd" $vars -Force
    $a += @('-drive', "if=pflash,format=raw,readonly=on,file=$q\share\edk2-x86_64-code.fd",
            '-drive', "if=pflash,format=raw,file=$vars")
}
$p = Start-Process -FilePath "$q\qemu-system-x86_64.exe" -ArgumentList $a -PassThru
"QEMU pid $($p.Id), serial log $serial, QMP 127.0.0.1:$Qmp"
if ($Wait) { $p.WaitForExit(); if ($Uefi) { Remove-Item $vars -ErrorAction SilentlyContinue } }
