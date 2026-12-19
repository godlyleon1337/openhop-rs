# -*- coding: utf-8 -*-
"""Make openhop-rs assets (neutral ring + infinity emblem, hi-res toggles) and raw BGRA dumps.

Renders the SVGs with headless Chrome/Edge, then emits the raw RGBA/BGRA files embedded
into the Rust binary (include_bytes!) plus PNG/ICO copies for packaging.
Requires: Pillow, Chrome or Edge. Run from the repo root: python build_assets.py
"""
import os, subprocess, sys
from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
TOOLS = os.path.join(HERE, "tools")
ASSETS = os.path.join(HERE, "assets")
os.makedirs(ASSETS, exist_ok=True)

sys.path.insert(0, TOOLS)
import emblem_data as mc  # noqa: E402  (gives INF, DEFS)

CHROME = os.environ.get("CHROME") or next(
    (
        p
        for p in (
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        )
        if os.path.exists(p)
    ),
    "chrome",
)
PROFILE = os.path.join(os.environ.get("TEMP", "."), "chrome-icon-profile")


def chrome_png(svg_path, png_path, size, height=None):
    width, tall = size, (height if height is not None else size)
    subprocess.run(
        [CHROME, "--headless=new", "--disable-gpu", "--hide-scrollbars",
         "--force-device-scale-factor=1", f"--window-size={width},{tall}",
         "--default-background-color=00000000", f"--user-data-dir={PROFILE}",
         f"--screenshot={png_path}", "file:///" + svg_path.replace("\\", "/")],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

# --------------------------------------------------------------------------- mark (transparent ring + infinity)
MARK_SVG = f'''<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="844" height="844" viewBox="90 90 844 844">
{mc.DEFS}
  <circle cx="512" cy="512" r="398" fill="none" stroke="url(#gold)" stroke-width="16"/>
  <circle cx="512" cy="512" r="364" fill="none" stroke="#e8b662" stroke-opacity="0.26" stroke-width="4"/>
  <g transform="translate(512 514) scale(0.76) translate(-512 -512)">
    <path d="{mc.INF}" fill="none" stroke="url(#gold)" stroke-width="96" stroke-linecap="round" stroke-linejoin="round"/>
  </g>
</svg>
'''

# --------------------------------------------------------------------------- glyph (solid ink infinity)
GLYPH_SVG = f'''<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="700" height="700" viewBox="0 0 700 700">
  <g transform="translate(350 350) scale(0.66) translate(-512 -512)">
    <path d="{mc.INF}" fill="none" stroke="#1a140a" stroke-width="104" stroke-linecap="round" stroke-linejoin="round"/>
  </g>
</svg>
'''


def write(path, text):
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


mark_svg = os.path.join(ASSETS, "mark.svg")
glyph_svg = os.path.join(ASSETS, "glyph.svg")
write(mark_svg, MARK_SVG)
write(glyph_svg, GLYPH_SVG)

mark_big = os.path.join(ASSETS, "_mark-512.png")
glyph_big = os.path.join(ASSETS, "_glyph-512.png")
chrome_png(mark_svg, mark_big, 844)
chrome_png(glyph_svg, glyph_big, 700)

mark = Image.open(mark_big).convert("RGBA")
glyph = Image.open(glyph_big).convert("RGBA")
badge = Image.open(os.path.join(ASSETS, "badge-source.png")).convert("RGBA")


def straight_bgra(img):
    """Straight-alpha BGRA bytes."""
    r, g, b, a = img.split()
    return Image.merge("RGBA", (b, g, r, a)).tobytes()


def premul_bgra(img):
    """Premultiplied BGRA bytes for ICONINFO."""
    px = img.load()
    w, h = img.size
    out = bytearray(w * h * 4)
    i = 0
    for y in range(h):
        for x in range(w):
            r, g, b, a = px[x, y]
            out[i] = (b * a + 127) // 255
            out[i + 1] = (g * a + 127) // 255
            out[i + 2] = (r * a + 127) // 255
            out[i + 3] = a
            i += 4
    return bytes(out)


# Header mark: 128x128 straight BGRA.
mark128 = mark.resize((128, 128), Image.LANCZOS)
open(os.path.join(ASSETS, "mark-128.bgra"), "wb").write(straight_bgra(mark128))
mark128.save(os.path.join(ASSETS, "mark-128.png"))

# Button glyph: 96x96 straight BGRA.
glyph96 = glyph.resize((96, 96), Image.LANCZOS)
open(os.path.join(ASSETS, "glyph-96.bgra"), "wb").write(straight_bgra(glyph96))
glyph96.save(os.path.join(ASSETS, "glyph-96.png"))

# App icon for window class / Alt-Tab: 64x64 premultiplied BGRA.
app64 = badge.resize((64, 64), Image.LANCZOS)
open(os.path.join(ASSETS, "appicon-64.bgra"), "wb").write(premul_bgra(app64))
app64.save(os.path.join(ASSETS, "appicon-64.png"))

# Tray icons: badge 48x48 with a status dot bottom-right, premultiplied BGRA.
def tray_icon(dot_rgb, name):
    size = 48
    base = badge.resize((size, size), Image.LANCZOS)
    overlay = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    from PIL import ImageDraw
    d = ImageDraw.Draw(overlay)
    cx, cy, r = size - 12, size - 12, 9
    d.ellipse([cx - r - 2, cy - r - 2, cx + r + 2, cy + r + 2], fill=(12, 18, 30, 255))
    d.ellipse([cx - r, cy - r, cx + r, cy + r], fill=tuple(dot_rgb) + (255,))
    out = Image.alpha_composite(base, overlay)
    out.save(os.path.join(ASSETS, f"tray-{name}-48.png"))
    raw = premul_bgra(out)
    open(os.path.join(ASSETS, f"tray-{name}-48.bgra"), "wb").write(raw)

tray_icon((62, 214, 160), "green")
tray_icon((242, 178, 78), "amber")

# Big PNG / ICO for packaging and the exe icon.
badge.resize((256, 256), Image.LANCZOS).save(os.path.join(ASSETS, "icon-256.png"))
badge.save(os.path.join(ASSETS, "icon.ico"), sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])

# Preview: mark on header-like gradient at a few sizes.
preview = Image.new("RGBA", (360, 96), (12, 17, 29, 255))
x = 14
for s in (30, 34, 40):
    m = mark.resize((s, s), Image.LANCZOS)
    preview.alpha_composite(m, (x, (96 - s) // 2))
    x += s + 16
# glyph on gold button swatch
from PIL import ImageDraw
d = ImageDraw.Draw(preview)
d.rounded_rectangle([170, 26, 338, 72], radius=12, fill=(240, 196, 118, 255))
g = glyph.resize((26, 26), Image.LANCZOS)
preview.alpha_composite(g, (236, 36))
preview.save(os.path.join(ASSETS, "_preview.png"))

# --------------------------------------------------------------------------- toggles (2x sprites: 46x28 logical canvas, 3px shadow padding)
TOGGLE_W, TOGGLE_H = 138, 84  # 3x render size
TOGGLE_OUT = (92, 56)         # embedded 2x size


def toggle_svg(on, hover):
    if on:
        t_top, t_bot, t_edge = (
            ("#ffe4b4", "#edb96a", "#fff0d4") if hover else ("#f9d491", "#dfa44f", "#ffe7ba")
        )
        k_top, k_bot = ("#372c18", "#181209")
        k_cx = 95.94
        sheen = '<ellipse cx="%.2f" cy="34" rx="13" ry="5.5" fill="#ffe7ba" opacity="0.16"/>' % k_cx
        inner = '<rect x="9" y="9" width="120" height="66" rx="33" fill="none" stroke="#7a4f16" stroke-opacity="0.45" stroke-width="1.6"/>'
        tint = ""
    else:
        t_top, t_bot, t_edge = (
            ("#3d4c69", "#2b3853", "#54678a") if hover else ("#313f5a", "#232f46", "#3d4d6c")
        )
        k_top, k_bot = ("#bfcbdd" if hover else "#aebbd0", "#8d9bb3")
        k_cx = 42.06
        sheen = '<ellipse cx="%.2f" cy="34" rx="13" ry="5.5" fill="#ffffff" opacity="0.22"/>' % k_cx
        inner = '<rect x="9" y="9" width="120" height="66" rx="33" fill="none" stroke="#0b111c" stroke-opacity="0.55" stroke-width="3"/>'
        tint = ""
    return f'''<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="{TOGGLE_W}" height="{TOGGLE_H}" viewBox="0 0 {TOGGLE_W} {TOGGLE_H}">
  <defs>
    <linearGradient id="trk" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="{t_top}"/>
      <stop offset="1" stop-color="{t_bot}"/>
    </linearGradient>
    <linearGradient id="knb" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="{k_top}"/>
      <stop offset="1" stop-color="{k_bot}"/>
    </linearGradient>
    <filter id="sh" x="-25%" y="-30%" width="150%" height="175%">
      <feDropShadow dx="0" dy="2.6" stdDeviation="2.4" flood-color="#000000" flood-opacity="0.40"/>
    </filter>
    <filter id="ks" x="-45%" y="-45%" width="190%" height="200%">
      <feDropShadow dx="0" dy="1.8" stdDeviation="1.7" flood-color="#000000" flood-opacity="0.48"/>
    </filter>
  </defs>
  <g filter="url(#sh)">
    <rect x="9" y="9" width="120" height="66" rx="33" fill="url(#trk)"/>
  </g>
  {inner}
  <rect x="10.2" y="10.2" width="117.6" height="63.6" rx="31.8" fill="none" stroke="{t_edge}" stroke-opacity="0.55" stroke-width="1.4"/>
  <g filter="url(#ks)">
    <circle cx="{k_cx}" cy="42" r="22.5" fill="url(#knb)"/>
  </g>
  {sheen.replace('cx="42.06"', 'cx="%.2f"' % k_cx).replace('cx="95.94"', 'cx="%.2f"' % k_cx)}
  <circle cx="{k_cx}" cy="42" r="22.5" fill="none" stroke="#ffffff" stroke-opacity="0.10" stroke-width="1.2"/>
  {tint}
</svg>
'''


for on in (True, False):
    for hover in (False, True):
        name = f"toggle_{'on' if on else 'off'}{'_hover' if hover else ''}"
        svg_path = os.path.join(ASSETS, f"_{name}.svg")
        big_png = os.path.join(ASSETS, f"_{name}-3x.png")
        write(svg_path, toggle_svg(on, hover))
        chrome_png(svg_path, big_png, TOGGLE_W, TOGGLE_H)
        im = Image.open(big_png).convert("RGBA")
        assert im.size == (TOGGLE_W, TOGGLE_H), im.size
        im = im.resize(TOGGLE_OUT, Image.LANCZOS)
        im.save(os.path.join(ASSETS, f"{name}.png"))
        open(os.path.join(ASSETS, f"{name}.bgra"), "wb").write(straight_bgra(im))
        os.remove(big_png)
        os.remove(svg_path)

# Toggle preview strip on panel colours.
strip = Image.new("RGBA", (360, 120), (19, 27, 43, 255))
for i, name in enumerate(["toggle_off", "toggle_off_hover", "toggle_on", "toggle_on_hover"]):
    tim = Image.open(os.path.join(ASSETS, name + ".png")).convert("RGBA")
    strip.alpha_composite(tim, (14 + i * 86, 14))
row2 = Image.new("RGBA", (192, 56), (29, 40, 62, 255))
for i, name in enumerate(["toggle_off_hover", "toggle_on_hover"]):
    row2.alpha_composite(Image.open(os.path.join(ASSETS, name + ".png")).convert("RGBA"), (6 + i * 90, 0))
strip.alpha_composite(row2, (14, 74 - 14 + 34))
strip.save(os.path.join(ASSETS, "_toggle-preview.png"))

print("assets written to", ASSETS)
for f in sorted(os.listdir(ASSETS)):
    if f.endswith((".bgra", ".png", ".ico")):
        print(f"  {f}: {os.path.getsize(os.path.join(ASSETS, f))} bytes")
