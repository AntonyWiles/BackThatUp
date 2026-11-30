"""Check the numbered files a test guest's writer left in its data folder
(tools\\vdisk-guest.ps1 -Writer), e.g. after restoring them from a backup
taken while the guest ran.

    python tools\\vdisk-check.py DIR [--allow-torn-last]
    python tools\\vdisk-check.py FILE ...

Files are NNNNNNNN.txt. Two formats:
  Alpine: "btu-seq N LEN SHA256\\n" then LEN bytes whose SHA-256 is SHA256
  WinPE:  "seq=N", 40 lines "N i digits", "end=N" (cmd has no checksum tool)
Every file must be internally consistent and carry its own number, and the
numbers must run 1..last without gaps. Other files (log, last, tmp) are
ignored. --allow-torn-last tolerates a bad highest-numbered file (WinPE's cmd
loop cannot flush before its rename). Exit 0 = good, 1 = problems.
"""
import hashlib, os, re, sys

NAME = re.compile(r'^(\d{8})\.txt$')


def check(path, n):
    data = open(path, 'rb').read()
    if data.startswith(b'btu-seq '):
        head, _, body = data.partition(b'\n')
        f = head.split()
        if len(f) != 4 or int(f[1]) != n:
            return 'bad header %r' % head[:80]
        if len(body) != int(f[2]):
            return 'torn: %d payload bytes, header says %s' % (len(body), f[2].decode())
        if hashlib.sha256(body).hexdigest() != f[3].decode():
            return 'payload checksum mismatch'
        return None
    if data.startswith(b'seq='):
        lines = data.replace(b'\r\n', b'\n').split(b'\n')
        if lines and lines[-1] == b'':
            lines.pop()
        if len(lines) != 42:
            return 'torn: %d lines, want 42' % len(lines)
        if lines[0] != b'seq=%d' % n or lines[-1] != b'end=%d' % n:
            return 'bad seq/end lines'
        for i, l in enumerate(lines[1:-1], 1):
            p = l.split()
            if len(p) != 3 or p[0] != b'%d' % n or p[1] != b'%d' % i or not p[2].isdigit():
                return 'bad line %d: %r' % (i, l[:60])
        return None
    if not data.strip(b'\0'):
        return 'torn: all zero (%d bytes)' % len(data)
    return 'unknown content %r' % data[:40]


def main():
    args = [a for a in sys.argv[1:] if not a.startswith('--')]
    allow = '--allow-torn-last' in sys.argv
    if not args:
        sys.exit(__doc__)
    files = {}
    for a in args:
        paths = [os.path.join(a, f) for f in os.listdir(a)] if os.path.isdir(a) else [a]
        for p in paths:
            m = NAME.match(os.path.basename(p))
            if m:
                files[int(m.group(1))] = p
    if not files:
        print('no numbered files')
        sys.exit(1)
    last = max(files)
    bad = []
    for n in sorted(files):
        e = check(files[n], n)
        if e:
            bad.append((n, e))
    gaps = [n for n in range(1, last + 1) if n not in files]
    for n, e in bad:
        print('%08d.txt: %s' % (n, e))
    if gaps:
        print('missing: %d files, first %s' % (len(gaps), ', '.join('%d' % g for g in gaps[:20])))
    if allow and bad and bad[-1][0] == last:
        print('(tolerating torn last file %d)' % last)
        bad.pop()
    ok = not bad and not gaps
    print('%s: %d files, 1..%d, %d bad, %d missing' % ('OK' if ok else 'FAIL', len(files), last, len(bad), len(gaps)))
    sys.exit(0 if ok else 1)


if __name__ == '__main__':
    main()
