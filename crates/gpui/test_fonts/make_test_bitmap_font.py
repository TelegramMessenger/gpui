#!/usr/bin/env python3
"""Generate the test font with color bitmaps.

GpuiTestBitmap.ttf has `sbix` pictures for "A" and "B". The one of "A" is round
with soft edges and comes in two sizes, the one of "B" fades from side to side.
Tests use it to verify that color bitmaps are scaled like swash scales them,
and a benchmark uses it as an emoji font. The large pictures are as large as
those of Noto Color Emoji.

Run from this directory: `python3 make_test_bitmap_font.py`.
"""

import struct
import zlib

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.ttLib import newTable
from fontTools.ttLib.tables.sbixGlyph import Glyph
from fontTools.ttLib.tables.sbixStrike import Strike

UPEM = 1000
FAMILY = "GpuiTestBitmap"
GLYPHS = [".notdef", "A", "B", "space"]
ABOVE = 2


def chunk(name, data):
    checksum = zlib.crc32(name + data)
    return struct.pack(">I", len(data)) + name + data + struct.pack(">I", checksum)


def png(width, height, pixel):
    """Encodes an RGBA picture, with every row stored as its difference to the one above."""
    rows = bytearray()
    above = bytes(width * 4)
    for y in range(height):
        row = b"".join(bytes(pixel(x / (width - 1), y / (height - 1))) for x in range(width))
        rows.append(ABOVE)
        rows += bytes((a - b) & 255 for a, b in zip(row, above))
        above = row
    header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(rows), 9))
        + chunk(b"IEND", b"")
    )


def ball(x, y):
    distance = ((x - 0.5) ** 2 + (y - 0.5) ** 2) ** 0.5
    alpha = max(0, min(255, round((0.5 - distance) * 12 * 255)))
    return round(x * 255), round(y * 255), 200 if (x * 8 + y * 4) % 2 < 1 else 40, alpha


def fade(x, y):
    return 255, 128 if int(y * 6) % 2 else 0, round(y * 255), round(x * 255)


def strike(size, width, height, pictures):
    result = Strike(ppem=size, resolution=72)
    for name, pixel in pictures.items():
        result.glyphs[name] = Glyph(
            glyphName=name,
            graphicType="png ",
            originOffsetX=2,
            originOffsetY=-round(size / 5),
            imageData=png(width, height, pixel),
        )
    return result


def main():
    builder = FontBuilder(UPEM, isTTF=True)
    builder.setupGlyphOrder(GLYPHS)
    builder.setupCharacterMap({0x41: "A", 0x42: "B", 0x6D: "space", 0x20: "space"})
    builder.setupGlyf({name: TTGlyphPen(None).glyph() for name in GLYPHS})
    builder.setupHorizontalMetrics({name: (1200, 0) for name in GLYPHS})
    builder.setupHorizontalHeader(ascent=950, descent=-250)
    builder.setupNameTable(
        {
            "familyName": FAMILY,
            "styleName": "Regular",
            "uniqueFontIdentifier": f"{FAMILY}-Regular",
            "fullName": FAMILY,
            "psName": f"{FAMILY}-Regular",
            "version": "Version 1.0",
        }
    )
    builder.setupOS2(
        sTypoAscender=950, sTypoDescender=-250, usWinAscent=950, usWinDescent=250
    )
    builder.setupPost()

    table = newTable("sbix")
    table.version = 1
    table.flags = 1
    table.strikes = {
        32: strike(32, 40, 38, {"A": ball}),
        109: strike(109, 136, 128, {"A": ball, "B": fade}),
    }
    builder.font["sbix"] = table
    builder.font.recalcTimestamp = False
    builder.font["head"].created = builder.font["head"].modified = 0
    builder.save(f"{FAMILY}.ttf")


if __name__ == "__main__":
    main()
