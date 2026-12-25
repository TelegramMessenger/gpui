use std::borrow::Cow;

use anyhow::{Context as _, Result};
use gpui::{
    Bounds, DevicePixels, Font, FontRun, GlyphId, PlatformTextSystem as _, RenderGlyphParams,
    point, px,
};
use windows::Win32::{Foundation::POINT, Graphics::DirectWrite::*};
use windows_numerics::Vector2;

use super::{
    DirectWriteTextSystem, GlyphAnalysis, GlyphImageData, MAX_BITMAP_GLYPH_DIM,
    premultiplied_to_straight_bgra, scale_bitmap_bounds,
};

const BITMAP_FONT: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestBitmap.ttf");
const APPLE_BITMAP_FONT: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestAppleBitmap.ttf");
const COLOR_FONT: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestColor.ttf");
const COLOR_V1_FONT: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestColorV1.ttf");

fn render_params(
    font_id: gpui::FontId,
    glyph_id: GlyphId,
    font_size: f32,
    scale_factor: f32,
) -> RenderGlyphParams {
    RenderGlyphParams {
        font_id,
        glyph_id,
        font_size: px(font_size),
        subpixel_variant: point(0, 0),
        scale_factor,
        is_emoji: true,
        subpixel_rendering: false,
        dilation: 0,
    }
}

fn has_non_black_color_pixel(bgra: &[u8]) -> bool {
    let (pixels, _) = bgra.as_chunks::<4>();
    pixels
        .iter()
        .any(|&[b, g, r, a]| a > 0 && (r > 0 || g > 0 || b > 0))
}

fn has_distinct_colors(bgra: &[u8]) -> bool {
    let (pixels, _) = bgra.as_chunks::<4>();
    pixels
        .iter()
        .any(|&[b, g, r, a]| a > 0 && (r != g || g != b))
}

#[test]
fn sbix_bitmap_font_renders_colored_glyphs_across_scales() -> Result<()> {
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Borrowed(BITMAP_FONT)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestBitmap".into(),
        ..Default::default()
    })?;

    // `'A'` has strikes at 32 and 109 ppem; `'B'` only at 109; `'C'` palette PNG at 109;
    // `'D'` 4-bit palette at 32; `'E'` grayscale+alpha at 32; `'F'` has COLR v0 + sbix;
    // `'G'` RGB PNG at 32; `'H'` 16-bit RGB PNG at 32.
    for ch in ['A', 'B', 'C', 'D', 'E', 'F', 'G', 'H'] {
        let glyph_id = fonts
            .glyph_for_char(font_id, ch)
            .with_context(|| format!("missing glyph for {ch:?}"))?;
        // `FontFaceInfo` inspects the largest `sbix` strike (109 ppem, containing A/B/C) and `COLR`
        // (containing F); D/E/G/H exist only in the 32 ppem strike.
        let expect_color_glyph = matches!(ch, 'A' | 'B' | 'C' | 'F');
        assert_eq!(
            fonts.state.read().fonts[font_id.0]
                .face_info
                .is_color_glyph(glyph_id),
            expect_color_glyph,
            "unexpected is_color_glyph for {ch:?}"
        );
        for (font_size, scale_factor) in [(16.0, 1.0), (16.0, 1.5), (32.0, 1.0), (24.0, 2.0)] {
            let params = render_params(font_id, glyph_id, font_size, scale_factor);
            let bounds = fonts.glyph_raster_bounds(&params)?;
            assert!(
                !bounds.is_empty(),
                "empty bounds for {ch:?} at {font_size}@{scale_factor}"
            );
            let em_size = font_size * scale_factor;
            // Verify the raster bounds scale proportionally with `em_size` (within rounding).
            assert!(
                bounds.size.width.0 > 0 && bounds.size.height.0 > 0,
                "invalid size {:?} for {ch:?} at {em_size}",
                bounds.size
            );
            if ch == 'A' {
                // At 32 ppem, `'A'` is 40x38 with originOffsetX=2, originOffsetY=-6 (top at -32).
                let expected_w = (40.0 * em_size / 32.0).round() as i32;
                let expected_h = (38.0 * em_size / 32.0).round() as i32;
                assert!(
                    (bounds.size.width.0 - expected_w).abs() <= 2
                        && (bounds.size.height.0 - expected_h).abs() <= 2,
                    "'A' bounds {bounds:?} unexpected at em={em_size} (expected ~{expected_w}x{expected_h})"
                );
                assert!(
                    bounds.origin.y.0 < 0,
                    "'A' should sit mostly above baseline: {bounds:?} at em={em_size}"
                );
                if (em_size - 32.0).abs() < f32::EPSILON {
                    assert_eq!(bounds.origin, point(DevicePixels(2), DevicePixels(-32)));
                    assert_eq!(bounds.size.width.0, 40);
                    assert_eq!(bounds.size.height.0, 38);
                }
            }
            if ch != 'F' {
                let state = fonts.state.read();
                let measured = state.measured.lock();
                assert!(
                    matches!(
                        measured.as_ref().map(|entry| &entry.analysis),
                        Some(GlyphAnalysis::ColorBitmap(_))
                    ),
                    "expected cached ColorBitmap for {ch:?} at {em_size}"
                );
            }
            let (raster_size, pixels) = fonts.rasterize_glyph(&params, bounds)?;
            assert_eq!(raster_size, bounds.size);
            assert_eq!(
                pixels.len(),
                (raster_size.width.0 * raster_size.height.0 * 4) as usize
            );
            assert!(
                has_non_black_color_pixel(&pixels),
                "{ch:?} at {em_size} rendered only black/transparent pixels"
            );
            if ch != 'E' {
                assert!(
                    has_distinct_colors(&pixels),
                    "{ch:?} at {em_size} rendered monochrome pixels"
                );
            }
        }
    }

    // Space has no bitmap and no outline: raster bounds must be empty without error.
    let space_id = fonts
        .glyph_for_char(font_id, ' ')
        .context("missing space glyph")?;
    assert!(
        !fonts.state.read().fonts[font_id.0]
            .face_info
            .is_color_glyph(space_id)
    );
    let space_bounds = fonts.glyph_raster_bounds(&render_params(font_id, space_id, 16.0, 1.0))?;
    assert!(space_bounds.is_empty());

    // Exact match: `rasterize_glyph` also succeeds on cache miss (without prior `raster_bounds`).
    let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
    let params = render_params(font_id, a_id, 32.0, 1.0);
    let bounds = fonts.glyph_raster_bounds(&params)?;
    let cached = fonts.rasterize_glyph(&params, bounds)?;
    let uncached = fonts.rasterize_glyph(&params, bounds)?;
    assert_eq!(cached, uncached);

    // Shaping a line with `'A'` marks it as emoji.
    let layout = fonts.layout_line(
        "A ",
        px(16.0),
        &[FontRun {
            font_id,
            len: "A ".len(),
        }],
    );
    let shaped: Vec<_> = layout.runs.iter().flat_map(|r| &r.glyphs).collect();
    assert_eq!(shaped.len(), 2);
    assert!(shaped[0].is_emoji);
    assert!(!shaped[1].is_emoji);
    Ok(())
}

#[test]
fn sbix_apple_bitmap_font_renders_in_color() -> Result<()> {
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Borrowed(APPLE_BITMAP_FONT)])?;
    let font_id = fonts.font_id(&Font {
        family: "Apple Color Emoji".into(),
        ..Default::default()
    })?;
    let glyph_id = fonts
        .glyph_for_char(font_id, 'A')
        .context("missing 'A' in GpuiTestAppleBitmap")?;
    assert!(
        fonts.state.read().fonts[font_id.0]
            .face_info
            .is_color_glyph(glyph_id)
    );

    let params = render_params(font_id, glyph_id, 32.0, 1.0);
    let bounds = fonts.glyph_raster_bounds(&params)?;
    assert_eq!(bounds.size.width.0, 40);
    assert_eq!(bounds.size.height.0, 38);
    let (raster_size, pixels) = fonts.rasterize_glyph(&params, bounds)?;
    assert_eq!(raster_size, bounds.size);
    assert!(has_distinct_colors(&pixels));
    Ok(())
}

#[test]
fn colr_v0_font_still_renders_in_color() -> Result<()> {
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Borrowed(COLOR_FONT)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestColor".into(),
        ..Default::default()
    })?;
    let glyph_id = fonts
        .glyph_for_char(font_id, 'A')
        .context("missing 'A' in GpuiTestColor")?;
    assert!(
        fonts.state.read().fonts[font_id.0]
            .face_info
            .is_color_glyph(glyph_id)
    );
    let params = render_params(font_id, glyph_id, 24.0, 1.0);
    let bounds = fonts.glyph_raster_bounds(&params)?;
    assert!(!bounds.is_empty());
    let (_, pixels) = fonts.rasterize_glyph(&params, bounds)?;
    assert!(has_distinct_colors(&pixels));
    Ok(())
}

#[test]
fn colr_v1_only_glyphs_match_runtime_support() -> Result<()> {
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Borrowed(COLOR_V1_FONT)])?;
    let v1_id = fonts.font_id(&Font {
        family: "GpuiTestColorV1".into(),
        ..Default::default()
    })?;
    let a_id = fonts
        .glyph_for_char(v1_id, 'A')
        .context("missing 'A' in GpuiTestColorV1")?;
    let expected = super::colr_v1::renderer().is_some();
    assert_eq!(
        fonts.state.read().fonts[v1_id.0]
            .face_info
            .is_color_glyph(a_id),
        expected,
        "COLRv1-only glyph classification must match runtime Direct2D COLRv1 support"
    );
    Ok(())
}

#[test]
fn directwrite_glyph_image_data_release_and_origins() -> Result<()> {
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Borrowed(BITMAP_FONT)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestBitmap".into(),
        ..Default::default()
    })?;
    let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
    let state = fonts.state.read();
    let font_face4: IDWriteFontFace4 =
        windows::core::Interface::cast(&state.fonts[font_id.0].font_face)?;
    let data = GlyphImageData::get(
        &font_face4,
        a_id.0 as u16,
        32,
        DWRITE_GLYPH_IMAGE_FORMATS_PNG,
    )?;
    assert!(
        data.bytes()
            .is_some_and(|bytes| bytes.starts_with(b"\x89PNG"))
    );
    assert_eq!(data.data.pixelsPerEm, 32);
    assert_eq!(data.data.pixelSize.width, 40);
    assert_eq!(data.data.pixelSize.height, 38);
    assert_eq!(data.data.horizontalLeftOrigin, POINT { x: -2, y: 32 });
    drop(data);
    Ok(())
}

#[test]
fn premultiplied_to_straight_bgra_handles_edge_cases() {
    let mut pixels = [
        // Zero alpha clears stray RGB channels.
        12, 34, 56, 0, // Alpha 1 preserves max channel without overflow.
        1, 0, 1, 1, // Partial alpha rounds properly.
        100, 50, 0, 128, // Malformed premultiplied value > alpha is clamped to alpha.
        250, 128, 20, 100, // Full alpha is unchanged.
        17, 85, 221, 255,
    ];
    premultiplied_to_straight_bgra(&mut pixels);
    assert_eq!(
        pixels,
        [
            0, 0, 0, 0, //
            255, 0, 255, 1, //
            199, 100, 0, 128, //
            255, 255, 51, 100, //
            17, 85, 221, 255,
        ]
    );
}

#[test]
fn scale_bitmap_bounds_handles_scaling_and_invalid_inputs() {
    // Unscaled: strike ppem == em size.
    assert_eq!(
        scale_bitmap_bounds(
            40,
            38,
            POINT { x: -2, y: 32 },
            32,
            32.0,
            Vector2::new(0.0, 0.0)
        ),
        Some(Bounds::from_corners(
            point(DevicePixels(2), DevicePixels(-32)),
            point(DevicePixels(42), DevicePixels(6)),
        ))
    );
    // Half scale with baseline offset.
    assert_eq!(
        scale_bitmap_bounds(
            40,
            38,
            POINT { x: -2, y: 32 },
            32,
            16.0,
            Vector2::new(0.5, 0.0)
        ),
        Some(Bounds::from_corners(
            point(DevicePixels(2), DevicePixels(-16)),
            point(DevicePixels(22), DevicePixels(3)),
        ))
    );
    // Zero strike_ppem falls back to scale 1.0.
    assert_eq!(
        scale_bitmap_bounds(
            10,
            12,
            POINT { x: 0, y: 10 },
            0,
            24.0,
            Vector2::new(0.0, 0.0)
        ),
        Some(Bounds::from_corners(
            point(DevicePixels(0), DevicePixels(-10)),
            point(DevicePixels(10), DevicePixels(2)),
        ))
    );
    // Empty or invalid inputs return None.
    assert!(scale_bitmap_bounds(0, 10, POINT::default(), 32, 16.0, Vector2::zero()).is_none());
    assert!(scale_bitmap_bounds(10, 0, POINT::default(), 32, 16.0, Vector2::zero()).is_none());
    assert!(scale_bitmap_bounds(10, 10, POINT::default(), 32, 0.0, Vector2::zero()).is_none());
    assert!(scale_bitmap_bounds(10, 10, POINT::default(), 32, -8.0, Vector2::zero()).is_none());
    assert!(scale_bitmap_bounds(10, 10, POINT::default(), 32, f32::NAN, Vector2::zero()).is_none());
    assert!(
        scale_bitmap_bounds(
            MAX_BITMAP_GLYPH_DIM + 1,
            10,
            POINT::default(),
            32,
            32.0,
            Vector2::zero()
        )
        .is_none()
    );
    // So does an origin that no glyph has.
    for origin in [POINT { x: i32::MIN, y: 0 }, POINT { x: 0, y: i32::MAX }] {
        assert!(scale_bitmap_bounds(10, 10, origin, 32, 32.0, Vector2::zero()).is_none());
    }
    // Scales down to < 0.5px -> None.
    assert!(scale_bitmap_bounds(1, 1, POINT::default(), 100, 1.0, Vector2::zero()).is_none());
}

/// Builds a minimal valid TrueType font containing `CBLC` + `CBDT` with a single strike at 16 ppem.
/// When `raw_bgra` is false, glyph `'A'` uses format 17 (PNG); when true, format 1 (raw 32-bit
/// premultiplied BGRA). Glyph `' '` is mapped with no bitmap.
fn build_cbdt_test_font(family: &str, raw_bgra: bool) -> Vec<u8> {
    use std::collections::BTreeMap;

    fn pad4(bytes: &mut Vec<u8>) {
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
    }

    fn checksum(bytes: &[u8]) -> u32 {
        let mut sum = 0u32;
        for chunk in bytes.chunks(4) {
            let mut word = [0u8; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(word));
        }
        sum
    }

    let mut tables: BTreeMap<[u8; 4], Vec<u8>> = BTreeMap::new();

    // head (54 bytes)
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
    head[40..42].copy_from_slice(&1000u16.to_be_bytes()); // xMax
    head[42..44].copy_from_slice(&1000u16.to_be_bytes()); // yMax
    head[50..52].copy_from_slice(&0i16.to_be_bytes()); // indexToLocFormat (short)
    tables.insert(*b"head", head);

    // hhea (36 bytes)
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&900i16.to_be_bytes()); // ascent
    hhea[6..8].copy_from_slice(&(-100i16).to_be_bytes()); // descent
    hhea[34..36].copy_from_slice(&3u16.to_be_bytes()); // numberOfHMetrics
    tables.insert(*b"hhea", hhea);

    // maxp (version 1.0, 32 bytes)
    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&3u16.to_be_bytes()); // numGlyphs: .notdef, 'A', ' '
    tables.insert(*b"maxp", maxp);

    // hmtx: 3 glyphs, advance 1000
    let mut hmtx = Vec::new();
    for _ in 0..3 {
        hmtx.extend_from_slice(&1000u16.to_be_bytes());
        hmtx.extend_from_slice(&0i16.to_be_bytes());
    }
    tables.insert(*b"hmtx", hmtx);

    // loca + glyf: empty outlines for all 3 glyphs
    tables.insert(*b"loca", vec![0u8; 8]);
    tables.insert(*b"glyf", Vec::new());

    // OS/2 (version 3, 96 bytes)
    let mut os2 = vec![0u8; 96];
    os2[0..2].copy_from_slice(&3u16.to_be_bytes());
    os2[4..6].copy_from_slice(&400u16.to_be_bytes()); // usWeightClass
    os2[6..8].copy_from_slice(&5u16.to_be_bytes()); // usWidthClass
    os2[62..64].copy_from_slice(&0x0040u16.to_be_bytes()); // fsSelection = REGULAR
    os2[64..66].copy_from_slice(&0x0020u16.to_be_bytes()); // usFirstCharIndex
    os2[66..68].copy_from_slice(&0x0041u16.to_be_bytes()); // usLastCharIndex
    os2[68..70].copy_from_slice(&900i16.to_be_bytes()); // sTypoAscender
    os2[70..72].copy_from_slice(&(-100i16).to_be_bytes()); // sTypoDescender
    os2[74..76].copy_from_slice(&900u16.to_be_bytes()); // usWinAscent
    os2[76..78].copy_from_slice(&100u16.to_be_bytes()); // usWinDescent
    tables.insert(*b"OS/2", os2);

    // post (format 3.0, 32 bytes)
    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
    tables.insert(*b"post", post);

    // cmap format 4 mapping ' ' (0x20) -> 2, 'A' (0x41) -> 1
    let mut cmap4 = Vec::new();
    let end_codes = [0x0020u16, 0x0041, 0xFFFF];
    let start_codes = [0x0020u16, 0x0041, 0xFFFF];
    let id_deltas = [2i16 - 0x0020, 1i16 - 0x0041, 1i16];
    let id_range_offsets = [0u16, 0, 0];
    let seg_count_x2 = (end_codes.len() * 2) as u16;
    cmap4.extend_from_slice(&4u16.to_be_bytes()); // format
    cmap4.extend_from_slice(&(16u16 + seg_count_x2 * 4).to_be_bytes()); // length
    cmap4.extend_from_slice(&0u16.to_be_bytes()); // language
    cmap4.extend_from_slice(&seg_count_x2.to_be_bytes());
    cmap4.extend_from_slice(&4u16.to_be_bytes()); // searchRange
    cmap4.extend_from_slice(&1u16.to_be_bytes()); // entrySelector
    cmap4.extend_from_slice(&2u16.to_be_bytes()); // rangeShift
    for v in end_codes {
        cmap4.extend_from_slice(&v.to_be_bytes());
    }
    cmap4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    for v in start_codes {
        cmap4.extend_from_slice(&v.to_be_bytes());
    }
    for v in id_deltas {
        cmap4.extend_from_slice(&v.to_be_bytes());
    }
    for v in id_range_offsets {
        cmap4.extend_from_slice(&v.to_be_bytes());
    }
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
    cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID Windows
    cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID Unicode BMP
    cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
    cmap.extend_from_slice(&cmap4);
    tables.insert(*b"cmap", cmap);

    // name table (Windows Unicode BMP English)
    let records = [
        (1u16, family.to_string()),
        (2, "Regular".to_string()),
        (3, format!("{family}-Regular")),
        (4, family.to_string()),
        (5, "Version 1.0".to_string()),
        (6, family.replace(' ', "")),
    ];
    let mut strings = Vec::new();
    let mut name = Vec::new();
    name.extend_from_slice(&0u16.to_be_bytes()); // format
    name.extend_from_slice(&(records.len() as u16).to_be_bytes());
    name.extend_from_slice(&(6u16 + (records.len() * 12) as u16).to_be_bytes());
    for (name_id, text) in &records {
        let encoded: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        name.extend_from_slice(&3u16.to_be_bytes()); // Windows
        name.extend_from_slice(&1u16.to_be_bytes()); // Unicode BMP
        name.extend_from_slice(&0x0409u16.to_be_bytes()); // en-US
        name.extend_from_slice(&name_id.to_be_bytes());
        name.extend_from_slice(&(encoded.len() as u16).to_be_bytes());
        name.extend_from_slice(&(strings.len() as u16).to_be_bytes());
        strings.extend_from_slice(&encoded);
    }
    name.extend_from_slice(&strings);
    tables.insert(*b"name", name);

    // CBDT (version 3.0) with 4x4 colored image for glyph 1 ('A').
    let mut cbdt = Vec::new();
    cbdt.extend_from_slice(&0x0003_0000u32.to_be_bytes());
    let small_metrics = [4u8, 4u8, 1i8 as u8, 14i8 as u8, 16u8]; // height, width, bearingX, bearingY, advance
    let image_format = if raw_bgra {
        cbdt.extend_from_slice(&small_metrics);
        // 4x4 premultiplied BGRA: opaque red/green/blue/semi-transparent yellow quadrants
        for y in 0..4u8 {
            for x in 0..4u8 {
                let pixel = match (x < 2, y < 2) {
                    (true, true) => [0, 0, 255, 255],
                    (false, true) => [0, 255, 0, 255],
                    (true, false) => [255, 0, 0, 255],
                    (false, false) => [0, 128, 128, 128],
                };
                cbdt.extend_from_slice(&pixel);
            }
        }
        1u16
    } else {
        let mut rgba = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                let pixel = match (x < 2, y < 2) {
                    (true, true) => [255, 0, 0, 255],
                    (false, true) => [0, 255, 0, 255],
                    (true, false) => [0, 0, 255, 255],
                    (false, false) => [255, 255, 0, 128],
                };
                rgba.extend_from_slice(&pixel);
            }
        }
        let mut png_bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_raw(4, 4, rgba)
            .unwrap()
            .write_to(&mut png_bytes, image::ImageFormat::Png)
            .unwrap();
        let png_bytes = png_bytes.into_inner();
        cbdt.extend_from_slice(&small_metrics);
        cbdt.extend_from_slice(&(png_bytes.len() as u32).to_be_bytes());
        cbdt.extend_from_slice(&png_bytes);
        17u16
    };
    let glyph_data_len = (cbdt.len() - 4) as u32;
    tables.insert(*b"CBDT", cbdt);

    // CBLC (version 3.0) with 1 BitmapSize at 16 ppem covering glyph 1..=1 (index format 1).
    let mut cblc = Vec::new();
    cblc.extend_from_slice(&0x0003_0000u32.to_be_bytes());
    cblc.extend_from_slice(&1u32.to_be_bytes()); // numSizes
    // BitmapSize (48 bytes) starts at offset 8; IndexSubTableArray starts at 56.
    cblc.extend_from_slice(&56u32.to_be_bytes()); // indexSubTableArrayOffset
    cblc.extend_from_slice(&24u32.to_be_bytes()); // indexTablesSize (8 array + 16 subtable)
    cblc.extend_from_slice(&1u32.to_be_bytes()); // numberOfIndexSubTables
    cblc.extend_from_slice(&0u32.to_be_bytes()); // colorRef
    cblc.extend_from_slice(&[14i8 as u8, (-2i8) as u8, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0]); // hori
    cblc.extend_from_slice(&[14i8 as u8, (-2i8) as u8, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0]); // vert
    cblc.extend_from_slice(&1u16.to_be_bytes()); // startGlyphIndex
    cblc.extend_from_slice(&1u16.to_be_bytes()); // endGlyphIndex
    cblc.push(16); // ppemX
    cblc.push(16); // ppemY
    cblc.push(32); // bitDepth
    cblc.push(1); // flags: horizontal
    // IndexSubTableArray entry (8 bytes)
    cblc.extend_from_slice(&1u16.to_be_bytes()); // firstGlyphIndex
    cblc.extend_from_slice(&1u16.to_be_bytes()); // lastGlyphIndex
    cblc.extend_from_slice(&8u32.to_be_bytes()); // additionalOffsetToIndexSubtable
    // IndexSubTable1 (8 header + 2 * 4 offsets = 16 bytes)
    cblc.extend_from_slice(&1u16.to_be_bytes()); // indexFormat = 1
    cblc.extend_from_slice(&image_format.to_be_bytes());
    cblc.extend_from_slice(&4u32.to_be_bytes()); // imageDataOffset
    cblc.extend_from_slice(&0u32.to_be_bytes()); // offset[0]
    cblc.extend_from_slice(&glyph_data_len.to_be_bytes()); // offset[1]
    tables.insert(*b"CBLC", cblc);

    // Assemble SFNT
    let num_tables = tables.len() as u16;
    let max_pow2 = num_tables.next_power_of_two() / 2;
    let entry_selector = max_pow2.trailing_zeros() as u16;
    let search_range = max_pow2 * 16;
    let range_shift = num_tables * 16 - search_range;

    let mut font = Vec::new();
    font.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    font.extend_from_slice(&num_tables.to_be_bytes());
    font.extend_from_slice(&search_range.to_be_bytes());
    font.extend_from_slice(&entry_selector.to_be_bytes());
    font.extend_from_slice(&range_shift.to_be_bytes());

    let dir_end = 12 + tables.len() * 16;
    let mut body = Vec::new();
    let mut head_offset = 0usize;
    for (tag, data) in &tables {
        let offset = dir_end + body.len();
        if tag == b"head" {
            head_offset = offset;
        }
        font.extend_from_slice(tag);
        font.extend_from_slice(&checksum(data).to_be_bytes());
        font.extend_from_slice(&(offset as u32).to_be_bytes());
        font.extend_from_slice(&(data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
        pad4(&mut body);
    }
    font.extend_from_slice(&body);
    let adjust = 0xB1B0_AFBAu32.wrapping_sub(checksum(&font));
    font[head_offset + 8..head_offset + 12].copy_from_slice(&adjust.to_be_bytes());
    font
}

#[test]
fn cbdt_png_and_raw_bgra_fonts_render_in_color() -> Result<()> {
    for (family, raw_bgra) in [("GpuiTestCbdtPng", false), ("GpuiTestCbdtRawBgra", true)] {
        let font_data = build_cbdt_test_font(family, raw_bgra);
        let fonts = DirectWriteTextSystem::new()?;
        fonts.add_fonts(vec![Cow::Owned(font_data)])?;
        let font_id = fonts.font_id(&Font {
            family: family.into(),
            ..Default::default()
        })?;
        let a_id = fonts
            .glyph_for_char(font_id, 'A')
            .with_context(|| format!("missing 'A' in {family}"))?;
        assert!(
            fonts.state.read().fonts[font_id.0]
                .face_info
                .is_color_glyph(a_id),
            "{family} 'A' should be marked as a color glyph"
        );

        let params = render_params(font_id, a_id, 16.0, 1.0);
        let bounds = fonts.glyph_raster_bounds(&params)?;
        assert_eq!(bounds.size.width.0, 4, "{family} width");
        assert_eq!(bounds.size.height.0, 4, "{family} height");
        assert_eq!(bounds.origin.x.0, 1, "{family} origin.x");
        assert_eq!(bounds.origin.y.0, -14, "{family} origin.y");

        let (raster_size, pixels) = fonts.rasterize_glyph(&params, bounds)?;
        assert_eq!(raster_size, bounds.size);
        let (bgra, _) = pixels.as_chunks::<4>();
        // Top-left red, top-right green, bottom-left blue, bottom-right straight yellow at 50% alpha.
        assert_eq!(bgra[0], [0, 0, 255, 255], "{family} top-left");
        assert_eq!(bgra[3], [0, 255, 0, 255], "{family} top-right");
        assert_eq!(bgra[12], [255, 0, 0, 255], "{family} bottom-left");
        let [b, g, r, a] = bgra[15];
        assert!(
            b <= 2 && g >= 250 && r >= 250 && (126..=130).contains(&a),
            "{family} bottom-right should be straight yellow @ ~128 alpha, got {:?}",
            bgra[15]
        );

        // Space glyph has no bitmap -> empty bounds.
        let space_id = fonts.glyph_for_char(font_id, ' ').unwrap();
        assert!(
            fonts
                .glyph_raster_bounds(&render_params(font_id, space_id, 16.0, 1.0))?
                .is_empty()
        );
    }
    Ok(())
}
