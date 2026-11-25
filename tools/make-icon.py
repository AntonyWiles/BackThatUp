"""Draw the BackThatUp icon: a blue shield with a white circular arrow.

    python tools/make-icon.py

Writes crates/app/assets/btu.ico (16-256 px) and btu-256.png. Each size is
drawn on its own (supersampled), with the arrow made bolder at small sizes
so it stays readable in the taskbar and Explorer.
"""

import math
import os

import numpy as np
from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, "..", "crates", "app", "assets")

TOP = np.array([96, 160, 255]) / 255.0      # light end of the shield
BOTTOM = np.array([28, 78, 216]) / 255.0    # dark end
RIM = np.array([18, 44, 130]) / 255.0       # thin outline, for light backgrounds
WHITE = np.array([1.0, 1.0, 1.0])


def shield(x, y):
    """Inside the shield, in a unit square (y down)."""
    dx = np.abs(x - 0.5)
    half = 0.41
    top = 0.075 + 0.045 * (dx / half) ** 2          # top edge dips at the corners
    shoulder = 0.47
    t = np.clip((y - shoulder) / (0.955 - shoulder), 0, 1)
    width = np.where(y < shoulder, half, half * (1 - t ** 1.9) ** 0.9)
    return (y >= top) & (dx <= width) & (y <= 0.955)


def arrow(x, y, thick, size):
    """The circular arrow: a ring with a gap at the upper right, its head
    pointing clockwise into the gap."""
    cx, cy, r = 0.5, 0.47, 0.185 + (0.01 if size <= 24 else 0)
    ux, uy = x - cx, cy - y                          # y up
    d = np.hypot(ux, uy)
    ang = (np.degrees(np.arctan2(uy, ux)) + 360) % 360
    gap_lo, gap_hi = (-15.0, 90.0) if size <= 24 else (15.0, 85.0)
    ring = (np.abs(d - r) <= thick / 2) & ~((ang > gap_lo) & (ang < gap_hi))
    # Arrowhead at the ring's end by the top of the gap, pointing clockwise.
    a = math.radians(gap_hi)
    px, py = cx + r * math.cos(a), cy - r * math.sin(a)
    tx, ty = math.sin(a), math.cos(a)                # clockwise tangent, y down
    nx, ny = math.cos(a), -math.sin(a)               # outward normal, y down
    w = thick * 1.45                                 # half the head's base
    length = thick * 1.75
    p0 = (px + nx * w, py + ny * w)
    p1 = (px - nx * w, py - ny * w)
    p2 = (px + tx * length, py + ty * length)

    def side(a, b):
        return (b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0])

    s0, s1, s2 = side(p0, p1), side(p1, p2), side(p2, p0)
    head = ((s0 >= 0) & (s1 >= 0) & (s2 >= 0)) | ((s0 <= 0) & (s1 <= 0) & (s2 <= 0))
    return ring | head


def render(size, ss=8):
    n = size * ss
    c = (np.arange(n) + 0.5) / n
    x, y = np.meshgrid(c, c)
    inside = shield(x, y)
    # The rim: inside the shield but not inside a slightly smaller one.
    rim_w = max(0.022, 1.0 / size)
    shrunk = inside.copy()
    for k in range(8):
        a = k * math.pi / 4
        shrunk &= shield(x + rim_w * math.cos(a), y + rim_w * math.sin(a))
    rim = inside & ~shrunk
    thick = 0.085 if size >= 48 else (0.10 if size >= 32 else (0.105 if size >= 24 else 0.115))
    mark = inside & arrow(x, y, thick, size)

    g = np.clip((y - 0.07) / 0.89, 0, 1)[..., None]
    rgb = TOP * (1 - g) + BOTTOM * g
    # The classic two-tone shield: the left half a little lighter.
    hl = (x < 0.5).astype(float)[..., None] * 0.05
    rgb = np.clip(rgb + hl, 0, 1)
    if size >= 24:
        rgb = np.where(rim[..., None], RIM, rgb)
    rgb = np.where(mark[..., None], WHITE, rgb)
    alpha = inside.astype(float)

    # Average each ss x ss block (premultiplied).
    pre = rgb * alpha[..., None]
    pre = pre.reshape(size, ss, size, ss, 3).mean(axis=(1, 3))
    a = alpha.reshape(size, ss, size, ss).mean(axis=(1, 3))
    col = np.where(a[..., None] > 0, pre / np.maximum(a[..., None], 1e-6), 0)
    img = np.dstack([col, a])
    return Image.fromarray((img * 255 + 0.5).astype(np.uint8), "RGBA")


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
    sheet.save(os.path.join(HERE, "..", "target", "icon-preview.png"))
    print("wrote", os.path.normpath(os.path.join(OUT, "btu.ico")))


if __name__ == "__main__":
    main()
