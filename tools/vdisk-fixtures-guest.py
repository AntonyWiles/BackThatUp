"""Guest half of tools\\vdisk-fixtures.ps1 (runs inside the Alpine live guest
started by tools\\vdisk-alpine.py, needs e2fsprogs e2fsprogs-extra python3).

    python3 vdisk-fixtures-guest.py build      mkfs + fill every fixture in $DRIVES,
                                               then make ext4-dirty and print the crash marker
    python3 vdisk-fixtures-guest.py manifest   write /out/manifest.json for every drive, tar to $OUT

Content is generated from fixed seeds, so every image holds the same bytes.
"""
import hashlib, json, os, random, stat, subprocess, sys, time

FIXTURES = {
    # stem: mkfs command line (device appended)
    'ext4_plain': ['mkfs.ext4', '-F', '-q', '-b', '4096', '-I', '256', '-L', 'plain',
                   '-U', '11111111-0000-4000-8000-000000000001'],
    'ext4_nojournal_32bit': ['mkfs.ext4', '-F', '-q', '-b', '4096', '-I', '256', '-O', '^has_journal,^64bit,^metadata_csum',
                             '-L', 'nojournal32', '-U', '11111111-0000-4000-8000-000000000002'],
    'ext3': ['mkfs.ext3', '-F', '-q', '-b', '4096', '-L', 'ext3', '-U', '11111111-0000-4000-8000-000000000003'],
    'ext2': ['mkfs.ext2', '-F', '-q', '-L', 'ext2', '-U', '11111111-0000-4000-8000-000000000004'],
    'ext4_1k': ['mkfs.ext4', '-F', '-q', '-b', '1024', '-I', '256', '-L', 'ext4-1k',
                '-U', '11111111-0000-4000-8000-000000000005'],
    'ext4_inline': ['mkfs.ext4', '-F', '-q', '-b', '4096', '-I', '256', '-O', 'inline_data', '-L', 'inline',
                    '-U', '11111111-0000-4000-8000-000000000006'],
    'ext4_dirty': ['mkfs.ext4', '-F', '-q', '-b', '4096', '-I', '256', '-L', 'dirty',
                   '-U', '11111111-0000-4000-8000-000000000007'],
}
CRASH = '@@CRASH' + '-NOW@@'


def sh(*cmd, check=True):
    print('+', ' '.join(cmd), flush=True)
    r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if check and r.returncode:
        raise SystemExit('failed (%d): %s\n%s' % (r.returncode, ' '.join(cmd), r.stdout))
    return r.stdout


def drives():
    return dict(d.split('=') for d in os.environ['DRIVES'].split())


def rnd(seed, n):
    return random.Random(seed).randbytes(n)


def put(path, data, mode=None):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, 'wb') as f:
        f.write(data)
    if mode is not None:
        os.chmod(path, mode)


def populate(r):
    j = lambda *p: os.path.join(r, *p)
    # nested dirs
    put(j('nested/a/b/c/d/e/deep.txt'), b'deep\n')
    put(j('nested/a/sib1.txt'), b'sibling one\n')
    put(j('nested/a/b/sib2.txt'), b'sibling two\n' * 100)
    os.makedirs(j('nested/empty-dir'))
    # 3000 files in one directory (htree)
    os.makedirs(j('many'))
    for i in range(3000):
        with open(j('many', 'f%05d.txt' % i), 'wb') as f:
            f.write(('file %d\n' % i).encode() * (i % 7))
    # empty file and odd sizes
    put(j('empty'), b'')
    for n in (1, 59, 60, 61, 150, 511, 512, 513, 1023, 1025, 4095, 4096, 4097, 65537, 1000003):
        put(j('sizes', 'size-%d' % n), rnd(n, n))
    # large files: 20 MB, and 4.5 MB (past single-indirect on 4K blockmaps)
    put(j('big', '20mb.bin'), rnd(20, 20 << 20))
    put(j('big', '4.5mb.bin'), rnd(45, 4718592))
    # sparse files
    with open(j('sparse.bin'), 'wb') as f:
        f.truncate(64 << 20)
        f.seek(0); f.write(rnd(100, 4096))
        f.seek(10 << 20); f.write(rnd(101, 1 << 20))
        f.seek(40 << 20 | 12345); f.write(rnd(102, 777))
        f.seek((64 << 20) - 4096); f.write(rnd(103, 4096))
    with open(j('sparse-allhole.bin'), 'wb') as f:
        f.truncate(16 << 20)
    # symlinks
    longdir = j('nested', 'L' * 100, 'M' * 100)
    put(os.path.join(longdir, 'target.txt'), b'long link target\n')
    os.makedirs(j('links'))
    os.symlink('../sizes/size-1', j('links', 'short'))
    os.symlink('../nested/' + 'L' * 100 + '/' + 'M' * 100 + '/target.txt', j('links', 'long'))
    os.symlink('/does/not/exist', j('links', 'dangling'))
    os.symlink('../nested', j('links', 'dirlink'))
    # hard link
    put(j('links', 'hard1'), b'hard linked content\n')
    os.link(j('links', 'hard1'), j('nested', 'hard2'))
    # fifo
    os.makedirs(j('special'))
    os.mkfifo(j('special', 'fifo'))
    # unicode and Windows-invalid names
    names = ['a:b', 'x?', 'trail.', 'trail ', 'Case', 'case', 'star*', 'quote"', 'lt<gt>', 'pipe|',
             'back\\slash', 'con', 'nul.txt', 'ünïcödé.txt', '日本語.txt', 'emoji-😀.txt', 'tab\tname']
    for n in names:
        put(j('names', n), ('name %s\n' % n).encode())
    # ownership and modes
    put(j('owners', 'u1000'), b'owned by 1000\n')
    os.chown(j('owners', 'u1000'), 1000, 1000)
    put(j('owners', 'u65534'), b'nobody\n')
    os.chown(j('owners', 'u65534'), 65534, 65534)
    put(j('owners', 'setuid'), b'#!/bin/sh\n', 0o4755)
    put(j('owners', 'readonly'), b'ro\n', 0o400)
    os.makedirs(j('owners', 'private'))
    os.chmod(j('owners', 'private'), 0o700)
    # set mtimes
    times = {'t-2001': 981173106123456789, 't-1970': 0, 't-1960': -315619200 * 10**9,
             't-2030': 1893456000 * 10**9 + 999999999, 't-2100': 4102444800 * 10**9}
    for n, ns in times.items():
        put(j('times', n), n.encode() + b'\n')
        os.utime(j('times', n), ns=(ns, ns))
    os.utime(j('times'), ns=(1000000000 * 10**9, 1000000000 * 10**9))
    os.utime(j('nested', 'a', 'b', 'c', 'd', 'e', 'deep.txt'), ns=(1234567890 * 10**9 + 5, 1234567890 * 10**9 + 5))


def junk(r):
    # fill free space with junk, then delete it: free blocks hold stale data
    p = os.path.join(r, 'junk.bin')
    with open(p, 'wb') as f:
        for i in range(40):
            f.write(rnd(1000 + i, 1 << 20))
        f.flush()
        os.fsync(f.fileno())
    os.remove(p)
    os.sync()


def fsync_path(p):
    fd = os.open(p, os.O_RDONLY)
    os.fsync(fd)
    os.close(fd)


def build():
    sh('modprobe', 'ext4')
    d = drives()
    os.makedirs('/mnt/fx', exist_ok=True)
    for stem, cmd in FIXTURES.items():
        dev = d[stem]
        sh(*cmd, dev)
        sh('mount', '-t', 'ext4', dev, '/mnt/fx')
        populate('/mnt/fx')
        os.sync()
        junk('/mnt/fx')
        sh('umount', '/mnt/fx')
        print(sh('dumpe2fs', '-h', dev, check=False).splitlines()[:8], flush=True)
    os.sync()
    # ext4-dirty: committed journal transactions that are never checkpointed.
    # No periodic writeback and a long commit interval, so the only journal
    # commits are the fsyncs below and the home locations stay stale.
    dev = d['ext4_dirty']
    with open('/proc/sys/vm/dirty_writeback_centisecs', 'w') as f:
        f.write('0')
    with open('/proc/sys/vm/dirty_expire_centisecs', 'w') as f:
        f.write('360000')
    sh('mount', '-t', 'ext4', '-o', 'commit=600', dev, '/mnt/fx')
    r = '/mnt/fx'
    os.makedirs(r + '/dirty')
    for i in range(20):  # transaction 1
        put(r + '/dirty/new-%02d.bin' % i, rnd(500 + i, 1000 * i + 17))
    fsync_path(r + '/dirty/new-19.bin')
    fsync_path(r + '/dirty')
    with open(r + '/sizes/size-4097', 'ab') as f:  # transaction 2
        f.write(b'APPENDED\n')
        f.flush()
    os.rename(r + '/empty', r + '/dirty/renamed-empty')
    for i in range(10, 20):
        os.remove(r + '/many/f%05d.txt' % i)
    os.chmod(r + '/owners/readonly', 0o644)
    fsync_path(r + '/sizes/size-4097')
    fsync_path(r)
    put(r + '/dirty/big.bin', rnd(600, 3 << 20))  # transaction 3
    os.makedirs(r + '/dirty/sub')
    os.symlink('../big.bin', r + '/dirty/sub/link')
    fsync_path(r + '/dirty/big.bin')
    fsync_path(r + '/dirty/sub')
    fsync_path(r + '/dirty')
    time.sleep(1)
    print(CRASH, flush=True)
    time.sleep(600)


TYPES = [(stat.S_ISREG, 'file'), (stat.S_ISDIR, 'dir'), (stat.S_ISLNK, 'symlink'), (stat.S_ISFIFO, 'fifo'),
         (stat.S_ISCHR, 'chardev'), (stat.S_ISBLK, 'blockdev'), (stat.S_ISSOCK, 'socket')]


def entry(p, rel):
    st = os.lstat(p)
    t = next(n for f, n in TYPES if f(st.st_mode))
    e = {'path': rel, 'type': t, 'size': st.st_size, 'mode': stat.S_IMODE(st.st_mode), 'uid': st.st_uid,
         'gid': st.st_gid, 'mtime_ns': st.st_mtime_ns, 'inode': st.st_ino, 'nlink': st.st_nlink,
         'blocks512': st.st_blocks}
    if t == 'file':
        h = hashlib.sha256()
        with open(p, 'rb') as f:
            for b in iter(lambda: f.read(1 << 20), b''):
                h.update(b)
        e['sha256'] = h.hexdigest()
    elif t == 'symlink':
        e['target'] = os.readlink(p)
    return e


def walk(root):
    out = [entry(root, '/')]
    for dp, dns, fns in os.walk(root):
        dns.sort()
        for n in sorted(dns + fns):
            p = os.path.join(dp, n)
            out.append(entry(p, '/' + os.path.relpath(p, root)))
    out.sort(key=lambda e: e['path'].encode())
    return out


def super_info(dev):
    h = {}
    for line in sh('dumpe2fs', '-h', dev, check=False).splitlines():
        if ':' in line:
            k, v = line.split(':', 1)
            h[k.strip()] = v.strip()
    bc, fb = int(h['Block count']), int(h['Free blocks'])
    return {'block_size': int(h['Block size']), 'block_count': bc, 'free_blocks': fb, 'used_blocks': bc - fb,
            'inode_count': int(h['Inode count']), 'free_inodes': int(h['Free inodes']),
            'inode_size': int(h.get('Inode size', '128')), 'features': h.get('Filesystem features', '').split(),
            'uuid': h.get('Filesystem UUID'), 'label': h.get('Filesystem volume name'),
            'state': h.get('Filesystem state'), 'first_data_block': int(h.get('First block', '0'))}


def manifest():
    sh('modprobe', 'ext4')
    d = drives()
    os.makedirs('/out', exist_ok=True)
    os.makedirs('/mnt/fx', exist_ok=True)
    allinfo = {}
    for stem in FIXTURES:
        name = stem.replace('_', '-')
        info = {'image': name + '.img'}
        dev = d[stem]
        if stem == 'ext4_dirty':
            # original (attached read-only): must still need recovery
            raw = super_info(dev)
            info['before_replay'] = raw
            info['before_replay']['needs_recovery'] = 'needs_recovery' in raw['features']
            info['before_replay']['journal_logdump'] = sh('debugfs', '-R', 'logdump', dev, check=False)
            info['before_replay']['debugfs_ls_dirty'] = sh('debugfs', '-R', 'ls -l /dirty', dev, check=False)
            info['before_replay']['debugfs_ls_root'] = sh('debugfs', '-R', 'ls -l /', dev, check=False)
            dev = d['ext4_dirty_copy']
            info['replay_fsck'] = sh('e2fsck', '-fy', dev, check=False)
            info['after_replay_fsck_n'] = sh('e2fsck', '-fn', dev, check=False)
        else:
            info['fsck'] = sh('e2fsck', '-fn', dev, check=False)
        info.update(super_info(dev))
        sh('mount', '-t', 'ext4', '-o', 'ro', dev, '/mnt/fx')
        info['entries'] = walk('/mnt/fx')
        sh('umount', '/mnt/fx')
        allinfo[name + '.img'] = info
        print('manifest', name, len(info['entries']), 'entries', flush=True)
    with open('/out/manifest.json', 'w', encoding='utf-8') as f:
        json.dump(allinfo, f, ensure_ascii=False, indent=1)
    sh('tar', '-cf', os.environ['OUT'], '-C', '/out', '.')


if __name__ == '__main__':
    {'build': build, 'manifest': manifest}[sys.argv[1]]()
