"""Draws the leaf icons. Run: python3 scripts/icons.py (needs Pillow), then npm run icons.

The app icon is the veined leaf; the tray uses the O-leaf, a circle with one pointed
corner, which stays clear at 16 px. Both are drawn on a 24-unit grid, as in
docs/logo.svg and docs/tray.svg.
"""
import math, os
from PIL import Image, ImageDraw

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, '..', 'src-tauri', 'icons')
GREEN = (46, 125, 79)
# Bright enough for light and dark menu bars
TRAY = {'ok': (52, 168, 83), 'warning': (242, 153, 0), 'problem': (220, 53, 69), 'unknown': (140, 140, 140)}
SCALE = 8  # drawn large, then scaled down for smooth edges


def bezier(p0, p1, p2, p3, steps=48):
    return [tuple((1 - t) ** 3 * a + 3 * (1 - t) ** 2 * t * b + 3 * (1 - t) * t ** 2 * c + t ** 3 * d
                  for a, b, c, d in zip(p0, p1, p2, p3)) for t in (i / steps for i in range(steps + 1))]


def veined_leaf():
    outline = bezier((4, 20), (4, 10), (10, 4), (20, 4)) + bezier((20, 4), (20, 14), (14, 20), (4, 20))
    veins = [((6.5, 17.5), (15.5, 8.5)), ((8.5, 15.5), (8.5, 11.5)), ((8.5, 15.5), (12.5, 15.5)),
             ((12, 12), (12, 8.5)), ((12, 12), (15.5, 12))]
    return outline, veins


def o_leaf():
    arc = [(12 + 8 * math.cos(math.radians(a)), 12 + 8 * math.sin(math.radians(a))) for a in range(0, 271, 3)]
    return [(20, 4)] + arc, [((7.5, 16.5), (17, 7))]


def draw(shape, size, colour, unit, offset, tile=None):
    """The shape in colour, its veins cut out, on a transparent or rounded-tile background."""
    big = size * SCALE
    u = unit * SCALE
    at = lambda p: (offset * SCALE + p[0] * u, offset * SCALE + p[1] * u)
    outline, veins = shape
    mask = Image.new('L', (big, big), 0)
    pen = ImageDraw.Draw(mask)
    pen.polygon([at(p) for p in outline], fill=255)
    width = 1.8 * u
    for a, b in veins:  # round-ended lines
        pen.line([at(a), at(b)], fill=0, width=round(width))
        for p in (a, b):
            x, y = at(p)
            pen.ellipse([x - width / 2, y - width / 2, x + width / 2, y + width / 2], fill=0)
    image = Image.new('RGBA', (big, big), (0, 0, 0, 0))
    if tile:
        margin, colour_tile = tile
        ImageDraw.Draw(image).rounded_rectangle(
            [margin * SCALE, margin * SCALE, big - margin * SCALE - 1, big - margin * SCALE - 1],
            radius=(big - 2 * margin * SCALE) * 0.225, fill=colour_tile)
    image.paste(Image.new('RGBA', (big, big), colour + (255,)), (0, 0), mask)
    return image.resize((size, size), Image.LANCZOS)


os.makedirs(OUT, exist_ok=True)
for name, colour in TRAY.items():
    # 44 px = 22 points on Retina screens; the leaf spans units 4 to 20, with 2 px to spare
    draw(o_leaf(), 44, colour, unit=40 / 16, offset=2 - 4 * 40 / 16).save(os.path.join(OUT, f'tray-{name}.png'))
# The macOS grid: an 824 px tile in a 1024 px canvas, the leaf filling 60% of the tile
draw(veined_leaf(), 1024, (255, 255, 255), unit=824 * 0.62 / 16, offset=512 - 824 * 0.62 / 16 * 12,
     tile=(100, GREEN)).save(os.path.join(OUT, 'app-icon.png'))
print('icons written to', os.path.normpath(OUT))
