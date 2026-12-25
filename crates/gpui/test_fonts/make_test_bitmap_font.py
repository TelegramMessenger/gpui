#!/usr/bin/env python3
"""Generate the test fonts with color bitmaps.

GpuiTestBitmap.ttf has `sbix` pictures for "A" to "H". The one of "A" is round
with soft edges and comes in two sizes, the one of "B" fades from side to side.
"C" is a ring in the format of Noto Color Emoji, with a palette. "D" has a
palette of 16 colors and an odd width, so half a byte is left in each row. "E"
is gray, and "F" also has a `COLR` layer. "G" has no alpha, and "H" is the same
picture with 16 bits for each channel.
Tests use it to verify that color bitmaps are scaled like swash scales them,
and a benchmark uses it as an emoji font. The large pictures are as large as
those of Noto Color Emoji.

GpuiTestAppleBitmap.ttf has a picture without an offset for "A" and the name of
a font that swash moves down in this case.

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
GLYPHS = [".notdef", "A", "B", "C", "D", "E", "F", "G", "H", "space"]
ABOVE = 2
RGB, PALETTE, GRAY, RGBA = 2, 3, 4, 6


def chunk(name, data):
    checksum = zlib.crc32(name + data)
    return struct.pack(">I", len(data)) + name + data + struct.pack(">I", checksum)


def png(width, height, pixel, kind=RGBA, bits=8):
    """Encodes a picture, with every row stored as its difference to the one above."""
    rows = [
        [pixel(x / (width - 1), y / (height - 1)) for x in range(width)] for y in range(height)
    ]
    palette = b""
    if kind == PALETTE:
        # The opaque colors come last, because the others need an alpha.
        colors = sorted(set(sum(rows, [])), key=lambda color: (color[3] == 255, color))
        rows = [[[colors.index(color)] for color in row] for row in rows]
        palette = chunk(b"PLTE", b"".join(bytes(color[:3]) for color in colors))
        palette += chunk(b"tRNS", bytes(color[3] for color in colors if color[3] < 255))
    elif kind == GRAY:
        rows = [[(color[0], color[3]) for color in row] for row in rows]
    elif kind == RGB:
        rows = [[color[:3] for color in row] for row in rows]
    rows = [bytes(sum(map(list, row), [])) for row in rows]
    if bits == 4:
        rows = [bytes(a << 4 | b for a, b in zip(row[::2], row[1::2] + b"\0")) for row in rows]
    elif bits == 16:
        rows = [bytes(byte for byte in row for _ in range(2)) for row in rows]
    data = b""
    above = bytes(len(rows[0]))
    for row in rows:
        data += bytes([ABOVE]) + bytes((a - b) & 255 for a, b in zip(row, above))
        above = row
    header = struct.pack(">IIBBBBB", width, height, bits, kind, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + palette
        + chunk(b"IDAT", zlib.compress(data, 9))
        + chunk(b"IEND", b"")
    )


def ball(x, y):
    distance = ((x - 0.5) ** 2 + (y - 0.5) ** 2) ** 0.5
    alpha = max(0, min(255, round((0.5 - distance) * 12 * 255)))
    return round(x * 255), round(y * 255), 200 if (x * 8 + y * 4) % 2 < 1 else 40, alpha


def fade(x, y):
    return 255, 128 if int(y * 6) % 2 else 0, round(y * 255), round(x * 255)


def ring(x, y):
    """Leaves rows and columns around it and a hole in the middle, which are transparent."""
    distance = ((x - 0.5) ** 2 + (y - 0.5) ** 2) ** 0.5
    alpha = max(0, min(5, round((0.12 - abs(distance - 0.28)) * 200)))
    return round(x * 4) * 60, 255 - round(y * 4) * 60, 90, alpha * 51


def stairs(x, y):
    return round(x * 2) * 120, round(y) * 240, 200, 255 if y > 0.3 and x < y else 0


def gray(x, y):
    return round(y * 255), 0, 0, round(x * 255)


def strike(size, offsets, pictures):
    result = Strike(ppem=size, resolution=72)
    for name, picture in pictures.items():
        result.glyphs[name] = Glyph(
            glyphName=name,
            graphicType="png ",
            originOffsetX=offsets[0],
            originOffsetY=offsets[1],
            imageData=picture,
        )
    return result


def square():
    pen = TTGlyphPen(None)
    pen.moveTo((100, 0))
    pen.lineTo((100, 700))
    pen.lineTo((800, 700))
    pen.lineTo((800, 0))
    pen.closePath()
    return pen.glyph()


def save(file, family, strikes, layers):
    builder = FontBuilder(UPEM, isTTF=True)
    builder.setupGlyphOrder(GLYPHS)
    builder.setupCharacterMap({ord(name): name for name in "ABCDEFGH"} | {0x6D: "space", 0x20: "space"})
    empty = TTGlyphPen(None).glyph()
    builder.setupGlyf({name: square() if name in layers else empty for name in GLYPHS})
    builder.setupHorizontalMetrics({name: (1200, 0) for name in GLYPHS})
    builder.setupHorizontalHeader(ascent=950, descent=-250)
    builder.setupNameTable(
        {
            "familyName": family,
            "styleName": "Regular",
            "uniqueFontIdentifier": f"{family}-Regular",
            "fullName": family,
            "psName": f"{file}-Regular",
            "version": "Version 1.0",
        }
    )
    builder.setupOS2(
        sTypoAscender=950, sTypoDescender=-250, usWinAscent=950, usWinDescent=250
    )
    builder.setupPost()
    if layers:
        builder.setupCPAL([[(1.0, 0.0, 0.0, 1.0)]])
        builder.setupCOLR({name: [(name, 0)] for name in layers}, version=0)

    table = newTable("sbix")
    table.version = 1
    table.flags = 1
    table.strikes = {strike.ppem: strike for strike in strikes}
    builder.font["sbix"] = table
    builder.font.recalcTimestamp = False
    builder.font["head"].created = builder.font["head"].modified = 0
    builder.save(f"{file}.ttf")


def main():
    small = {
        "A": png(40, 38, ball),
        "D": png(39, 38, stairs, PALETTE, 4),
        "E": png(40, 38, gray, GRAY),
        "F": png(40, 38, ball),
        "G": png(40, 38, stairs, RGB),
        "H": png(40, 38, stairs, RGB, 16),
    }
    large = {
        "A": png(136, 128, ball),
        "B": png(136, 128, fade),
        "C": png(136, 128, ring, PALETTE),
    }
    strikes = [strike(32, (2, -6), small), strike(109, (2, -22), large)]
    save("GpuiTestBitmap", "GpuiTestBitmap", strikes, layers=["F"])
    strikes = [strike(32, (0, 0), {"A": png(40, 38, ball)})]
    save("GpuiTestAppleBitmap", "Apple Color Emoji", strikes, layers=[])


if __name__ == "__main__":
    main()
