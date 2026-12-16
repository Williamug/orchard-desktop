"""Draws the leaf icons. Run: python3 scripts/icons.py (needs Pillow)."""
import math, os
from PIL import Image, ImageDraw

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, '..', 'src-tauri', 'icons')
COLOURS = {'ok': (52, 168, 83), 'warning': (242, 153, 0), 'problem': (220, 53, 69), 'unknown': (140, 140, 140)}

def leaf(size, colour, background=None):
    s = 8  # drawn large, then scaled down for smooth edges
    big = size * s
    image = Image.new('RGBA', (big, big), background or (0, 0, 0, 0))
    draw = ImageDraw.Draw(image)
    if background:
        draw.rounded_rectangle([0, 0, big - 1, big - 1], radius=big * 0.22, fill=background)
    pad = big * (0.2 if background else 0.06)
    w = big - 2 * pad
    # The leaf: two arcs between its tip (top right) and its base (bottom left)
    points = []
    for side in (1, -1):
        for i in range(61):
            t = i / 60
            x = pad + w * t
            y = pad + w * (1 - t)
            bulge = math.sin(math.pi * t) * w * 0.30 * side
            points.append((x + bulge / math.sqrt(2), y + bulge / math.sqrt(2)))
        if side == 1:
            points.reverse()
    draw.polygon(points, fill=colour)
    # The vein, and a short stem
    vein = background if background else (255, 255, 255, 200)
    draw.line([(pad + w * 0.12, pad + w * 0.88), (pad + w * 0.80, pad + w * 0.20)], fill=vein, width=max(1, int(big * 0.045)))
    draw.line([(pad - w * 0.02, pad + w * 1.02), (pad + w * 0.14, pad + w * 0.86)], fill=colour, width=max(1, int(big * 0.07)))
    return image.resize((size, size), Image.LANCZOS)

os.makedirs(OUT, exist_ok=True)
for name, colour in COLOURS.items():
    leaf(44, colour).save(os.path.join(OUT, f'tray-{name}.png'))   # 22 points on Retina screens
leaf(1024, (255, 255, 255), background=(52, 168, 83)).save(os.path.join(OUT, 'app-icon.png'))
print('icons written to', os.path.normpath(OUT))
