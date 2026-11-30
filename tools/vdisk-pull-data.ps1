# Copy /data out of an Alpine test guest's disk (file left unchanged: the
# guest writes, e.g. journal replay, go to a QEMU snapshot overlay; through a
# throwaway Alpine live guest), to check a writer run with tools\vdisk-check.py.
#
#     .\tools\vdisk-pull-data.ps1 -Disk .work\vdisk\guests\alpine-bios.vhdx -Out .work\vdisk\scratch\data
#     python tools\vdisk-check.py .work\vdisk\scratch\data
#
# Works for any disk QEMU opens (vhdx, vhd, raw, qcow2) with the root
# filesystem on a partition or on LVM. The guest must not be running.
param([Parameter(Mandatory)][string]$Disk, [Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$py = 'C:\Users\test-vm\AppData\Local\Programs\Python\Python314\python.exe'
$scratch = Join-Path $root '.work\vdisk\scratch'
New-Item -ItemType Directory -Force $scratch | Out-Null
$job = Join-Path $scratch 'pull-data.sh'
[IO.File]::WriteAllText($job, @'
set -e
modprobe ext4
dev=${DRIVES%% *}; dev=${dev#*=}
vgchange -ay >/dev/null 2>&1 || true
mkdir -p /mnt/t
for p in /dev/mapper/*-* "$dev"[0-9]* "$dev"; do
    [ -b "$p" ] || continue
    mount "$p" /mnt/t 2>/dev/null || continue
    [ -d /mnt/t/data ] && break
    umount /mnt/t
done
[ -d /mnt/t/data ] || { echo "no /data found"; exit 1; }
echo "data from $p: $(ls /mnt/t/data | wc -l) entries"
tar -cf "$OUT" -C /mnt/t/data .
'@.Replace("`r`n", "`n"))
& $py "$PSScriptRoot\vdisk-alpine.py" --file $job --run 'sh pull-data.sh' --drive "${Disk}:snap" --pkgs 'lvm2' `
    --out $Out --out-size 512 --port 4558
$rc = $LASTEXITCODE
Remove-Item $job
if ($rc) { throw 'pull failed' }
