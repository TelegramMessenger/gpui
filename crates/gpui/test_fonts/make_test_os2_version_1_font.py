#!/usr/bin/env python3
"""Generate GpuiTestOS2Version1.ttf: a font whose OS/2 table is version 1.

OS/2 tables older than version 2 have no sCapHeight or sxHeight. Tests use this
font to verify that text systems still report the cap height and x-height. Its
"H" and "O" are 700 units tall and its "x" and "o" 500, at 1000 units per em, so
text systems that measure flat or round letters agree.

Run from this directory: `python3 make_test_os2_version_1_font.py`. Needs fontTools.
"""

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen

UPEM = 1000
FAMILY = "GpuiTestOS2Version1"
ADVANCE = 600


def box(height):
    pen = TTGlyphPen(None)
    pen.moveTo((100, 0))
    pen.lineTo((100, height))
    pen.lineTo((500, height))
    pen.lineTo((500, 0))
    pen.closePath()
    return pen.glyph()


def main():
    glyph_order = [".notdef", "space", "H", "O", "m", "o", "x"]
    builder = FontBuilder(UPEM, isTTF=True)
    builder.setupGlyphOrder(glyph_order)
    builder.setupCharacterMap(
        {ord(" "): "space", **{ord(letter): letter for letter in "HOmox"}}
    )
    builder.setupGlyf(
        {
            ".notdef": TTGlyphPen(None).glyph(),
            "space": TTGlyphPen(None).glyph(),
            "H": box(700),
            "O": box(700),
            "m": box(500),
            "o": box(500),
            "x": box(500),
        }
    )
    builder.setupHorizontalMetrics({name: (ADVANCE, 0) for name in glyph_order})
    builder.setupHorizontalHeader(ascent=800, descent=-200)
    builder.setupNameTable(
        {
            "familyName": FAMILY,
            "styleName": "Regular",
            "uniqueFontIdentifier": f"{FAMILY}-Regular",
            "fullName": f"{FAMILY} Regular",
            "psName": f"{FAMILY}-Regular",
            "version": "Version 1.0",
        }
    )
    builder.setupOS2(
        version=1,
        sTypoAscender=800,
        sTypoDescender=-200,
        usWinAscent=800,
        usWinDescent=200,
    )
    builder.setupPost()
    builder.save(f"{FAMILY}.ttf")


if __name__ == "__main__":
    main()
