"""Draw the BTU icon: a rounded violet-to-teal tile with a white arrow
rising up out of a drive.

    python tools/make-icon.py

Writes crates/app/assets/btu.ico (16-256 px) and btu-256.png, plus a preview
sheet of every size on light and dark in .work\\icon-preview.png. Each size
is drawn on its own (supersampled), with the shapes made bolder and simpler
at small sizes so they stay readable in the taskbar and Explorer.
"""

import os

import numpy as np
from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.join(HERE, "..")
OUT = os.path.join(ROOT, "crates", "app", "assets")

TOP_LEFT = np.array([124, 77, 255]) / 255.0     # violet
BOTTOM_RIGHT = np.array([0, 184, 196]) / 255.0  # teal
WHITE = np.array([1.0, 1.0, 1.0])
SHADOW = np.array([20, 16, 60]) / 255.0


def rounded_rect(x, y, x0, y0, x1, y1, r):
    """Inside a rectangle with rounded corners of radius r."""
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
    hx, hy = (x1 - x0) / 2 - r, (y1 - y0) / 2 - r
    qx = np.maximum(np.abs(x - cx) - hx, 0)
    qy = np.maximum(np.abs(y - cy) - hy, 0)
    return qx * qx + qy * qy <= r * r


def triangle(x, y, p0, p1, p2):
    def side(a, b):
        return (b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0])

    s0, s1, s2 = side(p0, p1), side(p1, p2), side(p2, p0)
    return ((s0 >= 0) & (s1 >= 0) & (s2 >= 0)) | ((s0 <= 0) & (s1 <= 0) & (s2 <= 0))


def shapes(x, y, size):
    """The tile, the white mark, and the drive's light, in a unit square."""
    small = size <= 24
    inset = 0.02 if small else 0.055
    tile = rounded_rect(x, y, inset, inset, 1 - inset, 1 - inset, 0.18 if small else 0.2)

    # The arrow: a head and a shaft, pointing up.
    half_shaft = 0.095 if small else 0.075
    head_half = 0.27 if small else 0.215
    tip, base = (0.11, 0.42) if small else (0.17, 0.42)
    head = triangle(x, y, (0.5, tip), (0.5 - head_half, base), (0.5 + head_half, base))
    shaft_end = 0.56 if small else 0.585
    shaft = (np.abs(x - 0.5) <= half_shaft) & (y >= base - 0.02) & (y <= shaft_end)

    # The drive it rises out of.
    d0, d1 = (0.65, 0.88) if small else (0.66, 0.81)
    dx = 0.13 if small else 0.2
    drive = rounded_rect(x, y, dx, d0, 1 - dx, d1, 0.05 if small else 0.045)
    light = np.zeros_like(drive)
    if not small:
        ly = (d0 + d1) / 2
        light = (x - 0.68) ** 2 + (y - ly) ** 2 <= 0.028 ** 2
        slot = rounded_rect(x, y, 0.27, ly - 0.014, 0.52, ly + 0.014, 0.014)
        light |= slot
    mark = head | shaft | drive
    return tile, mark & ~light, light


def render(size, ss=8):
    n = size * ss
    c = (np.arange(n) + 0.5) / n
    x, y = np.meshgrid(c, c)
    tile, mark, light = shapes(x, y, size)

    # Diagonal gradient, top-left to bottom-right.
    g = np.clip((x + y - 0.1) / 1.8, 0, 1)[..., None]
    rgb = TOP_LEFT * (1 - g) + BOTTOM_RIGHT * g
    # A soft sheen over the upper half.
    sheen = np.clip(1 - y / 0.55, 0, 1)[..., None] * 0.10
    rgb = np.clip(rgb + sheen, 0, 1)
    if size >= 32:
        # The mark casts a small shadow down and to the right.
        o = 0.018
        _, shifted, _ = shapes(x - o, y - o, size)
        shadow = shifted & ~mark
        rgb = np.where(shadow[..., None], rgb * 0.55 + SHADOW * 0.45, rgb)
    rgb = np.where(mark[..., None], WHITE, rgb)
    alpha = tile.astype(float)

    # Average each ss x ss block (premultiplied).
    pre = rgb * alpha[..., None]
    pre = pre.reshape(size, ss, size, ss, 3).mean(axis=(1, 3))
    a = alpha.reshape(size, ss, size, ss).mean(axis=(1, 3))
    col = np.where(a[..., None] > 0, pre / np.maximum(a[..., None], 1e-6), 0)
    img = np.dstack([col, a])
    return Image.fromarray((img * 255 + 0.5).astype(np.uint8))


def main():
    os.makedirs(OUT, exist_ok=True)
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    imgs = [render(s) for s in sizes]
    big = imgs[-1]
    big.save(os.path.join(OUT, "btu-256.png"))
    big.save(
        os.path.join(OUT, "btu.ico"),
        format="ICO",
        sizes=[(s, s) for s in sizes],
        append_images=imgs[:-1],
    )
    # A preview sheet of every size, on light and dark.
    w = sum(sizes) + 10 * (len(sizes) + 1)
    sheet = Image.new("RGBA", (w, 2 * 276), (255, 255, 255, 255))
    sheet.paste((32, 32, 36, 255), (0, 276, w, 552))
    xo = 10
    for s, im in zip(sizes, imgs):
        sheet.alpha_composite(im, (xo, 10))
        sheet.alpha_composite(im, (xo, 286))
        xo += s + 10
    work = os.path.join(ROOT, ".work")
    os.makedirs(work, exist_ok=True)
    sheet.save(os.path.join(work, "icon-preview.png"))
    print("wrote", os.path.normpath(os.path.join(OUT, "btu.ico")))


if __name__ == "__main__":
    main()
