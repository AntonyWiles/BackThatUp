"""Run a shell job inside a throwaway Alpine live guest (QEMU, software emulation,
serial console only), with disk files attached as virtio disks.

    python tools\\vdisk-alpine.py --file job.sh [--file helper.py ...] --run "sh job.sh"
        [--drive disk.vhdx[:vhdx|raw|vpc|qcow2][:ro|:snap] ...] [--pkgs "e2fsprogs python3"]
        [--out DIR] [--out-size 64] [--crash-on MARKER] [--port 4555] [--mem 768]
        [--timeout 3600] [--log run.log] [--no-net]

The --file files are packed into a tar on a raw disk (vda) and unpacked in the
guest to /job, where --run runs (cwd /job). Each --drive becomes the next
virtio disk (vdb, vdc, ...); the guest gets DRIVES="stem=/dev/vdb stem2=/dev/vdc"
(stem = file name without extension, '-' -> '_'); :snap sends the
guest's writes to a throwaway overlay (journal replay without touching the file). With --out, OUT is a raw
scratch disk: the job writes a tar to it (tar -cf $OUT ...), unpacked into DIR
afterwards. Packages are installed with apk over the QEMU user network.
With --crash-on, QEMU is killed (power cut) as soon as MARKER appears on the
console; otherwise the guest is synced and powered off when the job ends.
Exit status: the job's. Needs the Alpine virt ISO in .tools\\download and
QEMU in .tools\\qemu.
"""
import argparse, io, os, re, socket, subprocess, sys, tarfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
Q = os.path.join(ROOT, '.tools', 'qemu')
ISO = os.path.join(ROOT, '.tools', 'download', 'alpine-virt-3.24.4-x86_64.iso')
KDIR = os.path.join(ROOT, '.work', 'vdisk', 'alpine')
SEVENZ = os.path.join(ROOT, '.tools', '7zip', 'Files', '7-Zip', '7z.exe')


def kernel():
    os.makedirs(KDIR, exist_ok=True)
    k, i = os.path.join(KDIR, 'vmlinuz-virt'), os.path.join(KDIR, 'initramfs-virt')
    if not (os.path.exists(k) and os.path.exists(i)):
        subprocess.check_call([SEVENZ, 'e', '-y', '-o' + KDIR, ISO, 'boot/vmlinuz-virt', 'boot/initramfs-virt'],
                              stdout=subprocess.DEVNULL)
    return k, i


class Console:
    def __init__(self, port, log, proc):
        self.buf = b''
        self.log = log
        self.proc = proc
        t = time.time()
        while True:
            try:
                self.s = socket.create_connection(('127.0.0.1', port), timeout=1)
                break
            except OSError:
                if proc.poll() is not None or time.time() - t > 60:
                    raise SystemExit('QEMU did not start')
                time.sleep(0.5)
        self.s.settimeout(1)

    def pump(self):
        try:
            d = self.s.recv(65536)
        except socket.timeout:
            return True
        except OSError:
            return False
        if not d:
            return False
        self.buf += d
        txt = d.decode('utf-8', 'replace').replace('\r', '')
        sys.stdout.write(txt)
        sys.stdout.flush()
        if self.log:
            self.log.write(txt)
            self.log.flush()
        return True

    def wait(self, pat, timeout, poke=None):
        rx = re.compile(pat)
        end = time.time() + timeout
        last = 0
        while time.time() < end:
            m = rx.search(self.buf)
            if m:
                self.buf = self.buf[m.end():]
                return m
            if poke and time.time() - last > 5:
                self.send(poke)
                last = time.time()
            if not self.pump():
                raise SystemExit('console closed while waiting for %r' % pat)
        raise SystemExit('timeout waiting for %r' % pat)

    def send(self, text):
        self.s.sendall(text.encode())

    def run(self, cmd, timeout=600, crash_on=None):
        self.buf = b''
        self.send(cmd + '; echo "@@RC=$?@@"\n')
        pat = rb'@@RC=(\d+)@@'
        if crash_on:
            pat = rb'@@RC=(\d+)@@|' + re.escape(crash_on.encode())
        m = self.wait(pat, timeout)
        return None if m.group(1) is None else int(m.group(1))


def main():
    sys.stdout.reconfigure(encoding='utf-8', errors='replace')
    ap = argparse.ArgumentParser()
    ap.add_argument('--file', action='append', default=[])
    ap.add_argument('--run', required=True)
    ap.add_argument('--drive', action='append', default=[])
    ap.add_argument('--pkgs', default='')
    ap.add_argument('--out')
    ap.add_argument('--out-size', type=int, default=64)
    ap.add_argument('--crash-on')
    ap.add_argument('--port', type=int, default=4555)
    ap.add_argument('--mem', type=int, default=768)
    ap.add_argument('--timeout', type=int, default=3600)
    ap.add_argument('--log')
    ap.add_argument('--no-net', action='store_true')
    a = ap.parse_args()

    scratch = os.path.join(ROOT, '.work', 'vdisk', 'scratch')
    os.makedirs(scratch, exist_ok=True)
    tag = str(a.port)
    jobdisk = os.path.join(scratch, 'job-%s.tar' % tag)
    with tarfile.open(jobdisk, 'w', format=tarfile.GNU_FORMAT) as t:
        for f in a.file:
            t.add(f, arcname=os.path.basename(f))
    with open(jobdisk, 'r+b') as f:
        f.truncate(max(1 << 20, (os.path.getsize(jobdisk) + 0xFFFFF) & ~0xFFFFF))

    k, i = kernel()
    args = [os.path.join(Q, 'qemu-system-x86_64.exe'), '-machine', 'q35', '-m', str(a.mem), '-smp', '4',
            '-accel', 'tcg,thread=multi,tb-size=512', '-cpu', 'max', '-display', 'none', '-no-reboot',
            '-serial', 'tcp:127.0.0.1:%d,server,wait=off' % a.port, '-monitor', 'none',
            '-kernel', k, '-initrd', i,
            '-append', 'console=ttyS0,115200 modules=loop,squashfs,sd-mod,usb-storage,virtio_blk',
            '-drive', 'file=%s,media=cdrom,if=none,id=cd,readonly=on' % ISO, '-device', 'ide-cd,drive=cd,bus=ide.0',
            '-drive', 'file=%s,format=raw,if=virtio' % jobdisk]
    if not a.no_net:
        args += ['-netdev', 'user,id=n0', '-device', 'virtio-net-pci,netdev=n0']
    drives = []
    for n, spec in enumerate(a.drive):
        parts = spec.split(':')
        # allow drive letters (C:\...)
        if len(parts) > 1 and len(parts[0]) == 1:
            parts = [parts[0] + ':' + parts[1]] + parts[2:]
        path, opts = parts[0], parts[1:]
        fmt = next((o for o in opts if o in ('raw', 'vhdx', 'vpc', 'qcow2')), None)
        if not fmt:
            ext = os.path.splitext(path)[1].lower()
            fmt = {'.vhdx': 'vhdx', '.avhdx': 'vhdx', '.vhd': 'vpc', '.qcow2': 'qcow2'}.get(ext, 'raw')
        d = 'file=%s,format=%s,if=virtio,cache=writeback' % (path, fmt)
        if 'ro' in opts:
            d += ',readonly=on'
        if 'snap' in opts:
            d += ',snapshot=on'
        args += ['-drive', d]
        stem = os.path.splitext(os.path.basename(path))[0].replace('-', '_').replace('.', '_')
        drives.append('%s=/dev/vd%s' % (stem, chr(ord('b') + n)))
    outdisk = None
    if a.out:
        outdisk = os.path.join(scratch, 'out-%s.raw' % tag)
        with open(outdisk, 'wb') as f:
            f.truncate(a.out_size << 20)
        args += ['-drive', 'file=%s,format=raw,if=virtio' % outdisk]
        outdev = '/dev/vd%s' % chr(ord('b') + len(a.drive))

    log = open(a.log, 'w', encoding='utf-8') if a.log else None
    proc = subprocess.Popen(args)
    rc = 1
    try:
        c = Console(a.port, log, proc)
        c.wait(rb'login: ', 600, poke='\n')
        c.send('root\n')
        c.wait(rb'# ', 60)
        c.send('stty -echo; export PS1="# "\n')
        time.sleep(1)
        if not a.no_net:
            if c.run('ip link set eth0 up && udhcpc -i eth0 -q -n -t 20') != 0:
                raise SystemExit('no network in guest')
            if a.pkgs:
                v = 'v=$(cut -d. -f1,2 /etc/alpine-release); '
                rep = 'echo http://dl-cdn.alpinelinux.org/alpine/v$v/main >> /etc/apk/repositories; ' \
                      'echo http://dl-cdn.alpinelinux.org/alpine/v$v/community >> /etc/apk/repositories; '
                if c.run(v + rep + 'apk update -q --no-progress && apk add -q --no-progress ' + a.pkgs, 900) != 0:
                    raise SystemExit('apk add failed')
        env = 'DRIVES="%s"' % ' '.join(drives)
        if outdisk:
            env += ' OUT=%s' % outdev
        c.run('mkdir -p /job && tar -xf /dev/vda -C /job')
        rc = c.run('cd /job && export %s && %s' % (env, a.run), a.timeout, a.crash_on)
        if rc is None:
            print('\n[vdisk-alpine] crash marker seen: killing QEMU')
            time.sleep(0.5)
            proc.kill()
            rc = 0
        else:
            c.run('cd /; sync', 600)
            c.send('echo o > /proc/sysrq-trigger\n')
        proc.wait(120)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        if log:
            log.close()
        os.remove(jobdisk)
        if outdisk:
            os.makedirs(a.out, exist_ok=True)
            try:
                with tarfile.open(outdisk, 'r:') as t:
                    t.extractall(a.out, filter='data')
            except tarfile.ReadError as e:
                print('[vdisk-alpine] no output tar: %s' % e)
            os.remove(outdisk)
    print('\n[vdisk-alpine] job exit status %s' % rc)
    sys.exit(rc)


if __name__ == '__main__':
    main()
