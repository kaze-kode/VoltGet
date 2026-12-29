# SPDX-License-Identifier: AGPL-3.0-only
"""Render the installer's wizard bitmaps from the approved brand pack.

    python scripts/render-installer-art.py          # write the two BMPs
    python scripts/render-installer-art.py --check  # verify, write nothing

NSIS (MUI2) takes 24-bit BMPs of fixed sizes: the Welcome/Finish sidebar
(164 x 314) and the page header (150 x 57). They are drawn from
assets/brand/icon-*.png (the app icon: Volt yellow on its graphite field),
graphite and off-white only, no gradients or effects, so the installer reads
as the same product as the app. Needs Pillow; the output is committed, so a
build does not.
"""
import io
import os
import sys

from PIL import Image, ImageDraw, ImageFont

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BRAND = os.path.join(ROOT, 'assets', 'brand')
OUT = os.path.join(ROOT, 'apps', 'desktop', 'src-tauri', 'installer')

GRAPHITE = (21, 23, 26)
OFF_WHITE = (247, 248, 250)
MUTED = (160, 166, 176)
VOLT = (255, 214, 10)


def font(size, bold=False):
    names = ['seguisb.ttf' if bold else 'segoeui.ttf', 'arialbd.ttf' if bold else 'arial.ttf']
    for n in names:
        try:
            return ImageFont.truetype(os.path.join(os.environ.get('WINDIR', r'C:\Windows'), 'Fonts', n), size)
        except OSError:
            continue
    return ImageFont.load_default()


def icon(px):
    return Image.open(os.path.join(BRAND, f'icon-{px}.png')).convert('RGBA')


def sidebar():
    img = Image.new('RGB', (164, 314), GRAPHITE)
    mark = icon(128).resize((96, 96), Image.LANCZOS)
    img.paste(mark, (34, 64), mark)
    d = ImageDraw.Draw(img)
    title = font(24, bold=True)
    w = d.textlength('VoltGet', font=title)
    d.text(((164 - w) / 2, 176), 'VoltGet', font=title, fill=OFF_WHITE)
    tag = font(11)
    for i, line in enumerate(['Full speed.', 'Zero friction.']):
        w = d.textlength(line, font=tag)
        d.text(((164 - w) / 2, 212 + i * 15), line, font=tag, fill=MUTED)
    # One quiet accent: the brand's yellow, as a short rule near the foot.
    d.rectangle((66, 290, 98, 292), fill=VOLT)
    return img


def header():
    # MUI draws the page title on the system window colour to the left;
    # the image sits at the right on the same colour.
    img = Image.new('RGB', (150, 57), (255, 255, 255))
    mark = icon(48).resize((40, 40), Image.LANCZOS)
    img.paste(mark, (150 - 40 - 12, 8), mark)
    return img


def encode(img):
    buf = io.BytesIO()
    img.save(buf, format='BMP')
    return buf.getvalue()


def main():
    check = '--check' in sys.argv
    stale = []
    for name, img in (('sidebar.bmp', sidebar()), ('header.bmp', header())):
        data = encode(img)
        path = os.path.join(OUT, name)
        current = open(path, 'rb').read() if os.path.exists(path) else b''
        if current != data:
            stale.append(name)
            if not check:
                open(path, 'wb').write(data)
    if check and stale:
        print('out of date:', ', '.join(stale))
        return 1
    print('ok' if not stale else 'wrote ' + ', '.join(stale))
    return 0


if __name__ == '__main__':
    sys.exit(main())
