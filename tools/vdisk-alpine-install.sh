#!/bin/sh
# Guest half of tools\vdisk-linux.ps1: runs in the Alpine live guest
# (tools\vdisk-alpine.py) with the target disk as the first $DRIVES entry.
#
#     sh vdisk-alpine-install.sh bios|uefi|lvm|wsl
#
# bios: MBR, /boot + root ext4, extlinux.   uefi: GPT, FAT32 ESP + root ext4, grub-efi
# lvm:  MBR/BIOS, /boot ext4 + LVM PV (vg0/lv_root ext4, linear), extlinux
# wsl:  ext4 on the whole disk, no partition table, test files (manifest to $OUT)
# The target should be a qcow2/raw scratch disk (QEMU's vhdx driver lost
# writes on fresh vhdx files during mkfs here); convert it to vhdx afterwards.
# libata.force=noncq: one request at a time on AHCI, for the same reason.
# Installed systems: root without password, serial console on ttyS0, and
# /usr/local/bin/btu-writer started at boot (writes /data when QEMU passes
# -smbios type=1,version=btu-writer).
set -e
mode=$1
dev=${DRIVES%% *}
dev=${dev#*=}
echo "target $dev mode $mode"
modprobe ext4

if [ "$mode" = wsl ]; then
    mkfs.ext4 -F -q -L wsl -U 22222222-0000-4000-8000-000000000001 "$dev"
    mkdir -p /mnt/t
    mount -t ext4 "$dev" /mnt/t
    python3 - <<'EOF'
import importlib.util, json, os
s = importlib.util.spec_from_file_location('fx', '/job/vdisk-fixtures-guest.py')
fx = importlib.util.module_from_spec(s); s.loader.exec_module(fx)
fx.populate('/mnt/t')
os.makedirs('/mnt/t/data')
os.sync()
fx.junk('/mnt/t')
EOF
    umount /mnt/t
    python3 - <<'EOF'
import importlib.util, json, os, subprocess
s = importlib.util.spec_from_file_location('fx', '/job/vdisk-fixtures-guest.py')
fx = importlib.util.module_from_spec(s); s.loader.exec_module(fx)
dev = os.environ['DRIVES'].split()[0].split('=')[1]
info = {'image': 'wsl-ext4.vhdx', 'fsck': fx.sh('e2fsck', '-fn', dev, check=False)}
info.update(fx.super_info(dev))
fx.sh('mount', '-t', 'ext4', '-o', 'ro', dev, '/mnt/t')
info['entries'] = fx.walk('/mnt/t')
fx.sh('umount', '/mnt/t')
os.makedirs('/out', exist_ok=True)
json.dump(info, open('/out/wsl-ext4.manifest.json', 'w', encoding='utf-8'), ensure_ascii=False, indent=1)
EOF
    tar -cf "$OUT" -C /out .
    exit 0
fi

export ERASE_DISKS="$dev" BOOTFS=ext4 ROOTFS=ext4 SWAP_SIZE=0
OPTS="console=tty0 console=ttyS0,115200 libata.force=noncq"
export KERNELOPTS="$OPTS"
case $mode in
    bios) export BOOTLOADER=syslinux; setup-disk -m sys -s 0 "$dev" ;;
    lvm)  export BOOTLOADER=syslinux; setup-disk -m sys -s 0 -L "$dev" ;;
    uefi) export BOOTLOADER=grub USE_EFI=1; setup-disk -m sys -s 0 "$dev" ;;
esac

# find and mount the installed root
[ "$mode" = lvm ] && vgchange -ay >/dev/null
mkdir -p /mnt/t
for p in /dev/mapper/vg0-lv_root "$dev"[0-9]*; do
    [ -b "$p" ] || continue
    mount "$p" /mnt/t 2>/dev/null || continue
    [ -f /mnt/t/etc/alpine-release ] && break
    umount /mnt/t
done
[ -f /mnt/t/etc/alpine-release ] || { echo "installed root not found"; exit 1; }
echo "root is $p"
for b in "$dev"[0-9]*; do
    [ "$b" = "$p" ] && continue
    blkid "$b" | grep -q ext4 && { mkdir -p /mnt/t/boot; mount "$b" /mnt/t/boot; echo "boot is $b"; break; }
done
grep -q ttyS0 /mnt/t/etc/inittab || echo 'ttyS0::respawn:/sbin/getty -L 115200 ttyS0 vt100' >> /mnt/t/etc/inittab
grep -qx ttyS0 /mnt/t/etc/securetty 2>/dev/null || echo ttyS0 >> /mnt/t/etc/securetty
echo "btu-$mode" > /mnt/t/etc/hostname
mkdir -p /mnt/t/data /mnt/t/usr/local/bin /mnt/t/etc/local.d
cat > /mnt/t/usr/local/bin/btu-writer <<'EOF'
#!/bin/sh
# btu test writer: numbered files in /data while QEMU says "btu-writer"
# (SMBIOS system version). File format: "btu-seq N LEN SHA256\n" + LEN bytes
# of base64 payload. Checked by tools/vdisk-check.py.
grep -qx btu-writer /sys/class/dmi/id/product_version 2>/dev/null || exit 0
mkdir -p /data
cd /data
n=$(cat last 2>/dev/null || echo 0)
case $n in ''|*[!0-9]*) n=$(ls | grep -E '^[0-9]{8}\.txt$' | tail -n 1 | cut -c1-8 | sed 's/^0*//'); n=${n:-0} ;; esac
echo "btu-writer: continuing after $n" > /dev/ttyS0
while :; do
    n=$((n + 1))
    p=$(printf %08d $n)
    head -c $((1000 + RANDOM % 60000)) /dev/urandom | base64 -w 0 > .pay
    h=$(sha256sum .pay | cut -d' ' -f1)
    l=$(stat -c %s .pay)
    { echo "btu-seq $n $l $h"; cat .pay; } > .tmp
    fsync .tmp
    mv .tmp $p.txt
    fsync .
    echo $n > .last
    fsync .last
    mv .last last
    echo "$n $(date +%s) $h" >> log
    fsync log
    [ $((n % 50)) -eq 0 ] && echo "btu-writer: $n" > /dev/ttyS0
    sleep 0.2
done
EOF
chmod +x /mnt/t/usr/local/bin/btu-writer
cat > /mnt/t/etc/local.d/btu.start <<'EOF'
#!/bin/sh
echo "btu-guest booted $(hostname) $(date)" > /dev/ttyS0
/usr/local/bin/btu-writer > /dev/null 2>&1 &
EOF
chmod +x /mnt/t/etc/local.d/btu.start
chroot /mnt/t rc-update add local default
# serial console in the boot loader config too
if [ -f /mnt/t/boot/extlinux.conf ]; then
    grep -q 'libata.force' /mnt/t/boot/extlinux.conf || sed -i "s/^\(\s*APPEND .*\)$/\1 $OPTS/" /mnt/t/boot/extlinux.conf
    sed -i 's/^TIMEOUT .*/TIMEOUT 10/' /mnt/t/boot/extlinux.conf
    grep -i append /mnt/t/boot/extlinux.conf
fi
if [ "$mode" = uefi ]; then
    mount | grep /mnt/t/boot/efi || { esp=$(blkid | grep -i vfat | grep "$dev" | cut -d: -f1); mkdir -p /mnt/t/boot/efi; mount "$esp" /mnt/t/boot/efi; }
    find /mnt/t/boot/efi
    if [ ! -f /mnt/t/boot/efi/EFI/BOOT/BOOTX64.EFI ]; then
        mkdir -p /mnt/t/boot/efi/EFI/BOOT
        cp /mnt/t/boot/efi/EFI/alpine/grubx64.efi /mnt/t/boot/efi/EFI/BOOT/BOOTX64.EFI
    fi
    grep -q 'libata.force' /mnt/t/boot/grub/grub.cfg || sed -i "s/^\(\s*linux\s.*\)$/\1 $OPTS/" /mnt/t/boot/grub/grub.cfg
    grep -E '^\s*linux' /mnt/t/boot/grub/grub.cfg
    umount /mnt/t/boot/efi
fi
mountpoint -q /mnt/t/boot && umount /mnt/t/boot
umount /mnt/t
[ "$mode" = lvm ] && vgchange -an >/dev/null
sfdisk -l "$dev" || true
blkid | grep "$dev" || true
echo "install $mode done"
