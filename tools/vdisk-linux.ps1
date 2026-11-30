# Make the Alpine test guests in .work\vdisk\guests by installing Alpine from
# the live ISO onto fresh dynamic vhdx files (tools\vdisk-alpine.py runs
# tools\vdisk-alpine-install.sh in a throwaway guest), then boot each once
# (-Snapshot, headless) until its serial console says "btu-guest booted".
#
#     .\tools\vdisk-linux.ps1 [-Only bios,uefi,lvm,wsl,vhd] [-NoBootTest]
#
#   alpine-bios.vhdx  MBR, /boot + / ext4, extlinux (BIOS)
#   alpine-uefi.vhdx  GPT, FAT32 ESP + / ext4, grub-efi (UEFI)
#   alpine-lvm.vhdx   MBR, /boot ext4 + LVM (vg0/lv_root ext4), extlinux (BIOS)
#   wsl-ext4.vhdx     ext4 on the whole disk, no partition table, test files
#                     (manifest in guests\wsl-ext4.manifest.json)
#   alpine-bios.vhd / alpine-bios-fixed.vhd   alpine-bios as dynamic / fixed VHD
param([string[]]$Only = @('bios', 'uefi', 'lvm', 'wsl', 'vhd'), [switch]$NoBootTest)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$py = 'C:\Users\test-vm\AppData\Local\Programs\Python\Python314\python.exe'
$qi = Join-Path $root '.tools\qemu\qemu-img.exe'
$g = Join-Path $root '.work\vdisk\guests'
$scratch = Join-Path $root '.work\vdisk\scratch'
New-Item -ItemType Directory -Force $g, $scratch | Out-Null
$pkgs = 'e2fsprogs e2fsprogs-extra lvm2 syslinux grub grub-efi efibootmgr dosfstools sfdisk python3'

function Install([string]$mode, [string]$file, [string]$size = '1G') {
    Remove-Item $file -ErrorAction SilentlyContinue
    # install onto qcow2, then convert: QEMU's vhdx driver lost writes on fresh vhdx files
    $tmp = "$scratch\install-$mode.qcow2"
    Remove-Item $tmp -ErrorAction SilentlyContinue
    & $qi create -q -f qcow2 $tmp $size
    $extra = @()
    if ($mode -eq 'wsl') { $extra = @('--file', "$PSScriptRoot\vdisk-fixtures-guest.py", '--out', "$scratch\wsl-out") }
    & $py "$PSScriptRoot\vdisk-alpine.py" --file "$PSScriptRoot\vdisk-alpine-install.sh" @extra `
        --run "sh vdisk-alpine-install.sh $mode" --drive "${tmp}:qcow2" --pkgs $pkgs --timeout 3600 --port 4556
    if ($LASTEXITCODE) { throw "install $mode failed" }
    & $qi convert -O vhdx -o subformat=dynamic $tmp $file
    if ($LASTEXITCODE) { throw "convert $mode failed" }
    Remove-Item $tmp
    if ($mode -eq 'wsl') {
        Move-Item "$scratch\wsl-out\wsl-ext4.manifest.json" "$g\wsl-ext4.manifest.json" -Force
        Remove-Item -Recurse "$scratch\wsl-out"
    }
}

function Test-Boot([string]$file, [switch]$Uefi) {
    $name = [IO.Path]::GetFileNameWithoutExtension($file)
    $log = "$scratch\$name.serial.log"
    Remove-Item $log -ErrorAction SilentlyContinue
    $out = & "$PSScriptRoot\vdisk-guest.ps1" -Disk $file -Uefi:$Uefi -Headless -Snapshot -Qmp 4446
    $id = [int]([regex]::Match(($out -join ' '), 'pid (\d+)').Groups[1].Value)
    $ok = $false
    for ($i = 0; $i -lt 200 -and -not $ok; $i++) {
        Start-Sleep 3
        if ((Test-Path $log) -and (Select-String -Path $log -Pattern 'btu-guest booted' -Quiet)) { $ok = $true }
    }
    Stop-Process -Id $id -Force -ErrorAction SilentlyContinue
    Start-Sleep 1
    Remove-Item "$scratch\$name-vars.fd" -ErrorAction SilentlyContinue
    if (-not $ok) { Get-Content $log -Tail 30 -ErrorAction SilentlyContinue; throw "$name did not boot" }
    Remove-Item $log
    "$name boots"
}

if ($Only -contains 'bios') { Install bios "$g\alpine-bios.vhdx"; if (-not $NoBootTest) { Test-Boot "$g\alpine-bios.vhdx" } }
if ($Only -contains 'uefi') { Install uefi "$g\alpine-uefi.vhdx"; if (-not $NoBootTest) { Test-Boot "$g\alpine-uefi.vhdx" -Uefi } }
if ($Only -contains 'lvm') { Install lvm "$g\alpine-lvm.vhdx"; if (-not $NoBootTest) { Test-Boot "$g\alpine-lvm.vhdx" } }
if ($Only -contains 'wsl') { Install wsl "$g\wsl-ext4.vhdx" '512M' }
if ($Only -contains 'vhd') {
    Remove-Item "$g\alpine-bios.vhd", "$g\alpine-bios-fixed.vhd" -ErrorAction SilentlyContinue
    & $qi convert -O vpc "$g\alpine-bios.vhdx" "$g\alpine-bios.vhd"
    & $qi convert -O vpc -o subformat=fixed "$g\alpine-bios.vhdx" "$g\alpine-bios-fixed.vhd"
    if (-not $NoBootTest) { Test-Boot "$g\alpine-bios.vhd"; Test-Boot "$g\alpine-bios-fixed.vhd" }
}
