#!/usr/bin/env python3
"""Writes assets/tray/tray-new.ico from assets/tray/tray.ico: the same icon at every size
with a red dot in its lower right corner, which Windows' notification area shows while
something new came with the window hidden (lib/src/window.dart, markTray). Linux draws the
same dot on its icon's pixels itself, and macOS shows a count beside its menu bar icon.

Usage: tool/tray_new_icon.py   (from app/)

Each entry of tray.ico is a 32-bit BMP: its header, its pixels in BGRA from the bottom row
up, then a 1-bit mask (rows padded to 32 bits) where 0 is drawn.
"""

import struct
from pathlib import Path

# The dot: the theme's solid red (redSolid in lib/src/theme.dart), and how much of the
# icon's side it spans, from its lower right corner.
RED = (0xDA, 0x2F, 0x35)
SHARE = 0.46


def dotted(entry: bytes) -> bytes:
    size, width, height2, _planes, bpp = struct.unpack_from("<IiiHH", entry)
    height = height2 // 2
    assert bpp == 32, "a 32-bit entry"
    pixels = bytearray(entry[size : size + width * height * 4])
    mask_stride = ((width + 31) // 32) * 4
    mask = bytearray(entry[size + width * height * 4 :])
    diameter = width * SHARE
    radius = diameter / 2
    cx, cy = width - radius, height - radius  # from the top left
    edge = max(1.0, width / 32)  # a ring of the icon's background, to set it apart
    for y in range(height):
        for x in range(width):
            d = ((x + 0.5 - cx) ** 2 + (y + 0.5 - cy) ** 2) ** 0.5
            if d > radius + edge:
                continue
            row = height - 1 - y  # stored from the bottom
            at = (row * width + x) * 4
            if d <= radius:
                pixels[at : at + 4] = bytes((RED[2], RED[1], RED[0], 255))
                mask[row * mask_stride + x // 8] &= ~(0x80 >> (x % 8)) & 0xFF
            else:
                pixels[at : at + 4] = bytes(4)
                mask[row * mask_stride + x // 8] |= 0x80 >> (x % 8)
    return entry[:size] + bytes(pixels) + bytes(mask)


def main() -> None:
    source = Path("assets/tray/tray.ico").read_bytes()
    _reserved, kind, count = struct.unpack_from("<HHH", source)
    assert kind == 1, "an icon"
    entries = []
    for i in range(count):
        w, h, colors, res, planes, bpp, size, offset = struct.unpack_from(
            "<BBBBHHII", source, 6 + 16 * i
        )
        entries.append(((w, h, colors, res, planes, bpp), dotted(source[offset : offset + size])))
    out = bytearray(struct.pack("<HHH", 0, 1, count))
    offset = 6 + 16 * count
    for (w, h, colors, res, planes, bpp), data in entries:
        out += struct.pack("<BBBBHHII", w, h, colors, res, planes, bpp, len(data), offset)
        offset += len(data)
    for _, data in entries:
        out += data
    Path("assets/tray/tray-new.ico").write_bytes(bytes(out))


if __name__ == "__main__":
    main()
