#!/usr/bin/env python3
import os
import shutil
import subprocess
import sys

from PIL import Image, ImageChops, ImageDraw

HERE = os.path.dirname(os.path.abspath(__file__))

# The icon's gradient, as in Android/app/src/main/res/drawable/ic_launcher_background.xml.
TOP = (0x63, 0xBC, 0xFF)
BOTTOM = (0x4D, 0xA3, 0xEB)
WHITE = (255, 255, 255)
SS = 4  # supersampling for the vector artwork


def gradient(w, h, top=TOP, bottom=BOTTOM):
    col = Image.new("RGB", (1, h))
    for y in range(h):
        t = y / max(1, h - 1)
        col.putpixel((0, y), tuple(round(a + (b - a) * t) for a, b in zip(top, bottom)))
    return col.resize((w, h))


def vgradient_mask(w, h, y0, y1, a0, a1):
    """Alpha ramp from a0 at y0 to a1 at y1 (0..1), clamped outside."""
    col = Image.new("L", (1, h))
    for y in range(h):
        t = min(1, max(0, (y - y0) / max(1, y1 - y0)))
        col.putpixel((0, y), round(255 * (a0 + (a1 - a0) * t)))
    return col.resize((w, h))


def glyph(size):
    """The file-in-folder glyph from Apple/Wooosh/AppIcon.icon on a 1024 canvas,
    drawn flat the way the Android launcher icon is. Returns an RGBA white layer."""
    n = size * SS
    k = n / 1024

    def s(*v):
        return [round(x * k) for x in v]

    def rr(box, r):
        m = Image.new("L", (n, n))
        ImageDraw.Draw(m).rounded_rectangle(s(*box), radius=round(r * k), fill=255)
        return m

    back = ImageChops.lighter(rr((252, 348, 772, 756), 48), rr((252, 300, 472, 420), 36))
    # The file's top right corner is a straight 45 degree cut, not rounded.
    corner = Image.new("L", (n, n))
    ImageDraw.Draw(corner).polygon(s(552, 200, 720, 200, 720, 368), fill=255)
    file_ = ImageChops.subtract(rr((368, 220, 656, 520), 36), corner)
    front = rr((252, 428, 772, 756), 48)

    # Launchers have no glass, so the file stops at the front panel's top edge and a
    # fading glow stands in for the part the panel would frost.
    edge = round(428 * k)
    above = ImageChops.multiply(file_, vgradient_mask(n, n, edge - 1, edge, 1, 0))
    glow = ImageChops.multiply(file_, vgradient_mask(n, n, edge, round(520 * k), 0.4, 0.0))
    glow = ImageChops.multiply(glow, vgradient_mask(n, n, edge - 1, edge, 0, 1))

    out = Image.new("RGBA", (n, n), WHITE + (0,))

    def over(mask):
        layer = Image.new("RGBA", (n, n), WHITE + (0,))
        layer.putalpha(mask)
        out.alpha_composite(layer)

    over(back.point(lambda v: round(v * 0.25)))
    over(ImageChops.lighter(above, glow))
    over(ImageChops.multiply(front, vgradient_mask(n, n, round(428 * k), round(756 * k), 0.42, 0.22)))
    return out.resize((size, size), Image.LANCZOS)


def icon():
    im = gradient(512, 512).convert("RGBA")
    im.alpha_composite(glyph(512))
    # Play applies its own mask and shadow: full-bleed square, no alpha.
    im.convert("RGB").save(os.path.join(HERE, "Icon-512.png"))


def feature_graphic():
    w, h = 1024, 500
    im = gradient(w, h).convert("RGBA")
    # The glyph's 1024 canvas already carries the icon's padding and its
    # deliberate lift, so centring the canvas centres the artwork as the icon does.
    size = h
    im.alpha_composite(glyph(size), ((w - size) // 2, 0))
    im.convert("RGB").save(os.path.join(HERE, "Feature-Graphic-1024x500.png"))


def main():
    cache = os.environ.get("ANDROID_DERIVED_DATA", "/tmp/SendAndroidScreenshots")
    if len(sys.argv) == 2:
        os.makedirs(cache, exist_ok=True)
        target = os.path.join(cache, "RobotoFlex-Regular.ttf")
        if os.path.realpath(sys.argv[1]) != os.path.realpath(target):
            shutil.copyfile(sys.argv[1], target)
    composer = os.path.join(HERE, "..", "App Store", "compose.swift")
    subprocess.run([composer, "Android"], check=True)
    icon()
    feature_graphic()


if __name__ == "__main__":
    main()
