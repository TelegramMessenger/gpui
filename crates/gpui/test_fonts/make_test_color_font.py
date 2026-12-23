#!/usr/bin/env python3
"""Generate the color test fonts.

GpuiTestColor.ttf has one COLRv0 color glyph ("A"). Tests use it to verify
that color-glyph capability is detected from font tables (COLR/CPAL), not
from a font's PostScript name.

GpuiTestColorV1.ttf has COLRv1 color glyphs. "A" also has a plain outline.
Tests use it for color glyphs that a rasterizer without COLRv1 support has to
draw from their outline. Each of the others needs another part of COLRv1 or
more work than a rasterizer should do.

Run from this directory: `python3 make_test_color_font.py`.
"""

from fontTools.colorLib.builder import buildCOLR, buildCPAL
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen

UPEM = 1000
SQUARE = [(200, 0), (800, 0), (800, 600), (200, 600)]
# Rasterizers move an outline to its side bearing, which is 0 here, but not the paints.
SQUARE_AT_SIDE_BEARING = [(0, 0), (600, 0), (600, 600), (0, 600)]
SQUARE_OF_170_SEGMENTS = [(3 * x, 0) for x in range(168)] + [(600, 600), (0, 600)]
RED = (1.0, 0.0, 0.0, 1.0)
BLUE = (0.0, 0.0, 1.0, 1.0)
DARK_RED = (0.5, 0.0, 0.0, 1.0)
TEXT_COLOR = 0xFFFF
# COLRv1 paint table formats.
PAINT_COLR_LAYERS = 1
PAINT_SOLID = 2
PAINT_LINEAR_GRADIENT = 4
PAINT_RADIAL_GRADIENT = 6
PAINT_SWEEP_GRADIENT = 8
PAINT_GLYPH = 10
PAINT_COLR_GLYPH = 11
PAINT_TRANSLATE = 14
PAINT_SCALE = 16
PAINT_COMPOSITE = 32


def glyph(contours=()):
    pen = TTGlyphPen(None)
    for contour in contours:
        pen.moveTo(contour[0])
        for point in contour[1:]:
            pen.lineTo(point)
        pen.closePath()
    return pen.glyph()


def solid(color, alpha=1.0):
    return {
        "Format": PAINT_SOLID,
        "PaletteIndex": color,
        "Alpha": alpha,
    }


def square(paint):
    return {
        "Format": PAINT_GLYPH,
        "Paint": paint,
        "Glyph": "layer0",
    }


def moved_square(paint):
    return {
        "Format": PAINT_TRANSLATE,
        "Paint": square(paint),
        "dx": 300,
        "dy": 300,
    }


def colr_glyph(name):
    return {
        "Format": PAINT_COLR_GLYPH,
        "Glyph": name,
    }


def repeated(paint):
    return {
        "Format": PAINT_COLR_LAYERS,
        "Layers": [paint] * 70,
    }


def color_line(*stops):
    return {
        "Extend": "pad",
        "ColorStop": [
            {"StopOffset": offset, "PaletteIndex": color, "Alpha": 1.0}
            for offset, color in stops
        ],
    }


def radial_gradient(*stops):
    return {
        "Format": PAINT_RADIAL_GRADIENT,
        "ColorLine": color_line(*stops),
        "x0": 300,
        "y0": 300,
        "r0": 0,
        "x1": 300,
        "y1": 300,
        "r1": 460,
    }


PAINTS = {
    "A": square(solid(2)),
    "L": square(
        {
            "Format": PAINT_LINEAR_GRADIENT,
            "ColorLine": color_line((0.0, 0), (1.0, 1)),
            "x0": 0,
            "y0": 0,
            "x1": 600,
            "y1": 0,
            "x2": 0,
            "y2": 600,
        }
    ),
    "R": square(radial_gradient((0.0, 0), (1.0, 1))),
    "S": square(
        {
            "Format": PAINT_SWEEP_GRADIENT,
            "ColorLine": color_line((0.0, 0), (0.5, 0), (0.5, 1), (1.0, 1)),
            "centerX": 300,
            "centerY": 300,
            "startAngle": 180,
            "endAngle": 360,
        }
    ),
    "C": {
        "Format": PAINT_COMPOSITE,
        "SourcePaint": moved_square(solid(1)),
        "CompositeMode": "src_atop",
        "BackdropPaint": square(solid(0)),
    },
    "N": square(moved_square(solid(1, 0.5))),
    "T": square(solid(TEXT_COLOR, 0.5)),
    "E": solid(0),
    "H": radial_gradient(*((stop / 47, stop % 2) for stop in range(48))),
    "O": repeated({"Format": PAINT_COLR_GLYPH, "Glyph": "P"}),
    "P": repeated({"Format": PAINT_GLYPH, "Paint": solid(0), "Glyph": "P"}),
    "clip_fill": solid(0),
    "G": {
        "Format": PAINT_TRANSLATE,
        "Paint": colr_glyph("clip_fill"),
        "dx": 100,
        "dy": 200,
    },
    "clip_bg": solid(0),
    "Y": {
        "Format": PAINT_COLR_LAYERS,
        "Layers": [
            colr_glyph("clip_bg"),
            {
                "Format": PAINT_SCALE,
                "Paint": square(solid(1)),
                "scaleX": 0.5,
                "scaleY": 0.5,
            },
        ],
    },
    "clip_huge": solid(0),
    "B": square(colr_glyph("clip_huge")),
    "clip_inner": solid(0),
    "clip_outer": colr_glyph("clip_inner"),
    "D": colr_glyph("clip_outer"),
    "clip_empty": {"Format": PAINT_COLR_LAYERS, "Layers": []},
    "Z": colr_glyph("clip_empty"),
}
CLIP_BOXES = {
    "L": (100, 0, 500, 300),
    "H": (-32768, -32768, 32767, 32767),
    "clip_fill": (0, 0, 400, 300),
    "clip_bg": (0, 0, 600, 600),
    "clip_huge": (-32768, -32768, 32767, 32767),
    "clip_inner": (400, 400, 600, 600),
    "clip_outer": (0, 0, 200, 200),
    "clip_empty": (0, 0, 400, 300),
}


def build(family, outlines, palette, colr, more_glyphs=()):
    names = [".notdef", "A", "layer0", "space", *more_glyphs]
    builder = FontBuilder(UPEM, isTTF=True)
    builder.setupGlyphOrder(names)
    builder.setupCharacterMap(
        {
            0x41: "A",
            0x6D: "space",
            **{ord(name): name for name in more_glyphs if len(name) == 1},
        }
    )
    builder.setupGlyf({name: glyph(outlines.get(name, ())) for name in names})
    builder.setupHorizontalMetrics(
        {name: (500 if name == ".notdef" else 600, 0) for name in names}
    )
    builder.setupHorizontalHeader(ascent=800, descent=-200)
    builder.setupNameTable(
        {
            "familyName": family,
            "styleName": "Regular",
            "uniqueFontIdentifier": f"{family}-Regular",
            "fullName": family,
            "psName": f"{family}-Regular",
            "version": "Version 1.0",
        }
    )
    builder.setupOS2(
        sTypoAscender=800,
        sTypoDescender=-200,
        usWinAscent=800,
        usWinDescent=200,
    )
    builder.setupPost()

    builder.font["CPAL"] = buildCPAL([palette])
    builder.font["COLR"] = colr
    builder.save(f"{family}.ttf")


def main():
    build(
        "GpuiTestColor",
        {"layer0": [SQUARE]},
        [RED],
        buildCOLR({"A": [("layer0", 0)]}, version=0),
    )
    build(
        "GpuiTestColorV1",
        {
            "A": [SQUARE_AT_SIDE_BEARING],
            "layer0": [SQUARE_AT_SIDE_BEARING],
            "P": [SQUARE_OF_170_SEGMENTS],
        },
        [RED, BLUE, DARK_RED],
        buildCOLR(PAINTS, version=1, clipBoxes=CLIP_BOXES),
        [name for name in PAINTS if name != "A"],
    )


if __name__ == "__main__":
    main()
