#!/usr/bin/env python3
"""Draw the nvrlink icon from one geometry, at every size the apps and packages use.

A blue rounded square holding a camera lens: a white ring, a dark body, a black
pupil, and a red recording light sitting on the ring. Drawn with the distance to
those shapes, so the 16px image is the same mark as the 1024px one, not a blur of
it. Fine detail (the glint, the iris line) is left out where it would only be
noise. No third-party modules.
"""

import math
import struct
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ICON = ROOT / "assets" / "icon"

TILE = (40, 120, 230, 255)  # the app's accent (64, 156, 255), deepened for a fill
RING = (245, 248, 252, 255)
BODY = (30, 34, 44, 255)
PUPIL = (8, 10, 14, 255)
IRIS = (40, 70, 110, 230)
GLINT = (255, 255, 255, 230)
DOT = (226, 56, 48, 255)

# Geometry in a 32-unit square, scaled to each size.
MARGIN, TILE_R = 1.5, 7.0
CX, CY, LENS_R = 16.0, 16.5, 10.5
BODY_R, PUPIL_R = LENS_R * 0.78, LENS_R * 0.55
IRIS_R, IRIS_W = LENS_R * 0.42, LENS_R * 0.03
GLINT_X, GLINT_Y, GLINT_R = CX - LENS_R * 0.22, CY - LENS_R * 0.24, LENS_R * 0.15
# The recording light sits on the ring at the top right, with a gap in the tile colour.
DOT_X = CX + LENS_R * math.cos(math.radians(45))
DOT_Y = CY - LENS_R * math.sin(math.radians(45))
DOT_R, DOT_GAP = 2.4, 1.0
GLINT_MIN, IRIS_MIN = 40, 64  # smallest sizes, in pixels, that draw these


def sd_round(px, py, x0, y0, x1, y1, r):
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
    hw, hh = (x1 - x0) / 2, (y1 - y0) / 2
    dx = abs(px - cx) - hw + r
    dy = abs(py - cy) - hh + r
    ax, ay = max(dx, 0.0), max(dy, 0.0)
    return (ax * ax + ay * ay) ** 0.5 + min(max(dx, dy), 0.0) - r


def sd_circle(px, py, cx, cy, r):
    return math.hypot(px - cx, py - cy) - r


def cover(sd):
    return max(0.0, min(1.0, 0.5 - sd))


def over(dst, src, a):
    if a <= 0:
        return dst
    sa = src[3] / 255.0 * a
    da = dst[3] / 255.0
    out_a = sa + da * (1 - sa)
    if out_a <= 0:
        return (0, 0, 0, 0)
    rgb = []
    for i in range(3):
        rgb.append(int((src[i] * sa + dst[i] * da * (1 - sa)) / out_a + 0.5))
    return (rgb[0], rgb[1], rgb[2], int(out_a * 255 + 0.5))


def draw(n):
    s = n / 32.0
    layers = [
        (lambda x, y: sd_round(x, y, MARGIN, MARGIN, 32 - MARGIN, 32 - MARGIN, TILE_R), TILE),
        (lambda x, y: sd_circle(x, y, CX, CY, LENS_R), RING),
        (lambda x, y: sd_circle(x, y, CX, CY, BODY_R), BODY),
        (lambda x, y: sd_circle(x, y, CX, CY, PUPIL_R), PUPIL),
    ]
    if n >= IRIS_MIN:
        layers.append((lambda x, y: abs(sd_circle(x, y, CX, CY, IRIS_R)) - IRIS_W, IRIS))
    if n >= GLINT_MIN:
        layers.append((lambda x, y: sd_circle(x, y, GLINT_X, GLINT_Y, GLINT_R), GLINT))
    layers.append((lambda x, y: sd_circle(x, y, DOT_X, DOT_Y, DOT_R + DOT_GAP), TILE))
    layers.append((lambda x, y: sd_circle(x, y, DOT_X, DOT_Y, DOT_R), DOT))

    px = bytearray(n * n * 4)
    for y in range(n):
        for x in range(n):
            # Pixel centre, in the 32-unit design space; distances scale back to pixels.
            fx, fy = (x + 0.5) / s, (y + 0.5) / s
            c = (0, 0, 0, 0)
            for sd, col in layers:
                c = over(c, col, cover(sd(fx, fy) * s))
            i = (y * n + x) * 4
            px[i : i + 4] = bytes(c)
    return px


def write_png(path, n, rgba):
    def chunk(tag, data):
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    raw = b"".join(b"\x00" + rgba[y * n * 4 : (y + 1) * n * 4] for y in range(n))
    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 9))
    png += chunk(b"IEND", b"")
    path.write_bytes(png)


def write_ico(path, sizes):
    """Classic 32-bit ICO (BMP), which the Windows resource compiler accepts."""
    images = []
    for n in sizes:
        rgba = draw(n)
        xor = bytearray()
        for y in range(n - 1, -1, -1):
            row = rgba[y * n * 4 : (y + 1) * n * 4]
            for x in range(n):
                r, g, b, a = row[x * 4 : x * 4 + 4]
                xor += bytes((b, g, r, a))
        mask_row = ((n + 31) // 32) * 4
        mask = bytes(mask_row * n)
        size = len(xor) + len(mask)
        header = struct.pack("<IiiHHIIiiII", 40, n, n * 2, 1, 32, 0, size, 0, 0, 0, 0)
        images.append((n, header + xor + mask))
    off = 6 + 16 * len(images)
    blob = struct.pack("<HHH", 0, 1, len(images))
    body = b""
    for n, data in images:
        b = 0 if n >= 256 else n
        blob += struct.pack("<BBBBHHII", b, b, 0, 0, 1, 32, len(data), off)
        body += data
        off += len(data)
    path.write_bytes(blob + body)


def main():
    ICON.mkdir(parents=True, exist_ok=True)
    master = draw(1024)
    write_png(ROOT / "assets" / "nvrlink.png", 1024, master)
    for n in (16, 32, 48, 64, 128, 256, 512, 1024):
        rgba = master if n == 1024 else draw(n)
        write_png(ICON / f"{n}.png", n, rgba)
    iconset = ICON / "nvrlink.iconset"
    iconset.mkdir(exist_ok=True)
    pairs = {
        "icon_16x16.png": 16,
        "icon_16x16@2x.png": 32,
        "icon_32x32.png": 32,
        "icon_32x32@2x.png": 64,
        "icon_128x128.png": 128,
        "icon_128x128@2x.png": 256,
        "icon_256x256.png": 256,
        "icon_256x256@2x.png": 512,
        "icon_512x512.png": 512,
        "icon_512x512@2x.png": 1024,
    }
    for name, n in pairs.items():
        src = ICON / f"{n}.png"
        (iconset / name).write_bytes(src.read_bytes())
    write_ico(ICON / "nvrlink.ico", (16, 32, 48, 256))
    print(f"wrote {ROOT / 'assets' / 'nvrlink.png'} and {ICON}")


if __name__ == "__main__":
    main()
