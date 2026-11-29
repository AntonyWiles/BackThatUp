"""Drive a QEMU VM over QMP (tcp 127.0.0.1:4444), e.g. one started by recovery-vm.ps1.

qmp.py shot out.png              screenshot
qmp.py click X Y [right|double]  click at screen pixel (needs usb-tablet; screen size from last shot)
qmp.py move X Y
qmp.py key ctrl-alt-delete       sendkey (qcodes joined by -)
qmp.py type "text"               type text
qmp.py quit
"""
import json, socket, sys, time, struct, zlib, os

HERE = os.path.dirname(os.path.abspath(__file__))
SIZE = os.path.join(HERE, 'screen-size.txt')


def connect():
    s = socket.create_connection(('127.0.0.1', 4444), timeout=60)
    f = s.makefile('rwb')
    json.loads(f.readline())
    send(f, {'execute': 'qmp_capabilities'})
    return f


def send(f, msg):
    f.write((json.dumps(msg) + '\n').encode())
    f.flush()
    while True:
        r = json.loads(f.readline())
        if 'return' in r or 'error' in r:
            if 'error' in r:
                raise SystemExit(r['error'])
            return r['return']


def ppm_to_png(ppm, png):
    data = open(ppm, 'rb').read()
    parts = data.split(b'\n', 3)
    w, h = map(int, parts[1].split())
    px = parts[3]
    raw = b''.join(b'\x00' + px[y * w * 3:(y + 1) * w * 3] for y in range(h))
    def chunk(t, d):
        return struct.pack('>I', len(d)) + t + d + struct.pack('>I', zlib.crc32(t + d) & 0xffffffff)
    out = b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 2, 0, 0, 0))
    out += chunk(b'IDAT', zlib.compress(raw, 6)) + chunk(b'IEND', b'')
    open(png, 'wb').write(out)
    open(SIZE, 'w').write(f'{w} {h}')


def screen():
    try:
        w, h = map(int, open(SIZE).read().split())
    except Exception:
        w, h = 1024, 768
    return w, h


def abs_move(f, x, y):
    w, h = screen()
    send(f, {'execute': 'input-send-event', 'arguments': {'events': [
        {'type': 'abs', 'data': {'axis': 'x', 'value': int(x * 32767 / (w - 1))}},
        {'type': 'abs', 'data': {'axis': 'y', 'value': int(y * 32767 / (h - 1))}}]}})


def btn(f, b, down):
    send(f, {'execute': 'input-send-event', 'arguments': {'events': [
        {'type': 'btn', 'data': {'down': down, 'button': b}}]}})


KEYS = {' ': 'spc', '\\': 'backslash', '.': 'dot', ',': 'comma', '/': 'slash', '-': 'minus', ':': 'shift-semicolon',
        '_': 'shift-minus', '\n': 'ret', '=': 'equal', ';': 'semicolon', '|': 'shift-backslash',
        '"': 'shift-apostrophe', "'": 'apostrophe', '(': 'shift-9', ')': 'shift-0', '*': 'shift-8'}


def main():
    a = sys.argv[1:]
    f = connect()
    if a[0] == 'shot':
        a[1] = os.path.abspath(a[1]); ppm = a[1] + '.ppm'
        send(f, {'execute': 'screendump', 'arguments': {'filename': ppm}})
        ppm_to_png(ppm, a[1])
        os.remove(ppm)
    elif a[0] in ('click', 'move'):
        x, y = int(a[1]), int(a[2])
        abs_move(f, x, y)
        time.sleep(0.2)
        if a[0] == 'click':
            b = 'right' if 'right' in a[3:] else 'left'
            for _ in range(2 if 'double' in a[3:] else 1):
                btn(f, b, True)
                time.sleep(0.1)
                btn(f, b, False)
                time.sleep(0.1)
    elif a[0] == 'key':
        send(f, {'execute': 'send-key', 'arguments': {'keys': [{'type': 'qcode', 'data': k} for k in a[1].split('-')]}})
    elif a[0] == 'type':
        for c in a[1]:
            if c in KEYS:
                ks = KEYS[c].split('-')
            elif c.isupper():
                ks = ['shift', c.lower()]
            else:
                ks = [c]
            send(f, {'execute': 'send-key', 'arguments': {'keys': [{'type': 'qcode', 'data': k} for k in ks]}})
            time.sleep(0.05)
    elif a[0] == 'quit':
        send(f, {'execute': 'quit'})


main()
