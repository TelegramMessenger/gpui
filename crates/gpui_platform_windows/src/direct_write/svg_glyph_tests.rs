use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use gpui::{
    DevicePixels, Font, FontRun, GlyphId, PlatformTextSystem as _, RenderGlyphParams, point, px,
};
use windows::Win32::Graphics::{
    Direct2D::Common::D2D_RECT_F,
    DirectWrite::{
        DWRITE_GLYPH_IMAGE_FORMATS_SVG, DWRITE_MEASURING_MODE_NATURAL, IDWriteFactory4,
        IDWriteFontFace4,
    },
};
use windows_numerics::Vector2;

use super::{
    DirectWriteTextSystem, GlyphAnalysis, GlyphImageData, MAX_BITMAP_GLYPH_DIM,
    d2d_color_glyph::pixel_bounds_from_rect, svg_glyph,
};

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

fn distinct_rgba_count(bgra: &[u8]) -> usize {
    let (pixels, _) = bgra.as_chunks::<4>();
    pixels
        .iter()
        .filter(|pixel| pixel[3] > 0)
        .copied()
        .collect::<BTreeSet<_>>()
        .len()
}

/// Wraps `data` in a minimal valid gzip stream using an uncompressed DEFLATE stored block so tests
/// can exercise OpenType `SVGZ` without any extra crate dependencies.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    assert!(data.len() <= u16::MAX as usize);
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc = !crc;

    let mut out = Vec::with_capacity(18 + data.len());
    // gzip header: magic, method=deflate, flags=0, mtime=0, xfl=0, os=255
    out.extend_from_slice(&[0x1F, 0x8B, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xFF]);
    // DEFLATE stored block (BFINAL=1, BTYPE=00)
    let len = data.len() as u16;
    let nlen = !len;
    out.push(0x01);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&nlen.to_le_bytes());
    out.extend_from_slice(data);
    // gzip trailer: CRC32 + ISIZE
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// Builds a minimal valid TrueType font with blank `glyf` outlines and an OpenType `SVG ` table.
///
/// `chars` maps each ASCII character to a glyph ID (starting at 1), and `svg_records` defines
/// `(start_glyph_id, end_glyph_id, document_bytes)`.
pub(super) fn build_svg_test_font(
    family: &str,
    chars: &[char],
    svg_records: &[(u16, u16, &[u8])],
) -> Vec<u8> {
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

    let num_glyphs = (1 + chars.len()) as u16;
    let mut tables: BTreeMap<[u8; 4], Vec<u8>> = BTreeMap::new();

    // head (54 bytes)
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
    head[36..38].copy_from_slice(&0i16.to_be_bytes()); // xMin
    head[38..40].copy_from_slice(&(-200i16).to_be_bytes()); // yMin
    head[40..42].copy_from_slice(&1000i16.to_be_bytes()); // xMax
    head[42..44].copy_from_slice(&800i16.to_be_bytes()); // yMax
    head[50..52].copy_from_slice(&0i16.to_be_bytes()); // indexToLocFormat (short)
    tables.insert(*b"head", head);

    // hhea (36 bytes)
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascent
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descent
    hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());
    tables.insert(*b"hhea", hhea);

    // maxp (version 1.0, 32 bytes)
    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
    tables.insert(*b"maxp", maxp);

    // hmtx: advance 1000 for all glyphs
    let mut hmtx = Vec::new();
    for _ in 0..num_glyphs {
        hmtx.extend_from_slice(&1000u16.to_be_bytes());
        hmtx.extend_from_slice(&0i16.to_be_bytes());
    }
    tables.insert(*b"hmtx", hmtx);

    // loca + glyf: intentionally BLANK placeholder outlines for every glyph
    tables.insert(*b"loca", vec![0u8; (num_glyphs as usize + 1) * 2]);
    tables.insert(*b"glyf", Vec::new());

    let mut sorted_chars: Vec<(u16, u16)> = chars
        .iter()
        .enumerate()
        .map(|(i, &ch)| (ch as u16, (i + 1) as u16))
        .collect();
    sorted_chars.sort_by_key(|&(cp, _)| cp);
    let first_char = sorted_chars.first().map_or(0, |&(cp, _)| cp);
    let last_char = sorted_chars.last().map_or(0, |&(cp, _)| cp);

    // OS/2 (version 3, 96 bytes)
    let mut os2 = vec![0u8; 96];
    os2[0..2].copy_from_slice(&3u16.to_be_bytes());
    os2[4..6].copy_from_slice(&400u16.to_be_bytes());
    os2[6..8].copy_from_slice(&5u16.to_be_bytes());
    os2[62..64].copy_from_slice(&0x0040u16.to_be_bytes()); // REGULAR
    os2[64..66].copy_from_slice(&first_char.to_be_bytes());
    os2[66..68].copy_from_slice(&last_char.to_be_bytes());
    os2[68..70].copy_from_slice(&800i16.to_be_bytes());
    os2[70..72].copy_from_slice(&(-200i16).to_be_bytes());
    os2[74..76].copy_from_slice(&800u16.to_be_bytes());
    os2[76..78].copy_from_slice(&200u16.to_be_bytes());
    tables.insert(*b"OS/2", os2);

    // post (format 3.0, 32 bytes)
    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
    tables.insert(*b"post", post);

    // cmap format 4
    let seg_count = sorted_chars.len() + 1;
    let seg_count_x2 = (seg_count * 2) as u16;
    let max_pow2 = seg_count.next_power_of_two() / 2;
    let entry_selector = (max_pow2.max(1)).trailing_zeros() as u16;
    let search_range = (max_pow2.max(1) * 2) as u16;
    let range_shift = seg_count_x2.saturating_sub(search_range);
    let mut cmap4 = Vec::new();
    cmap4.extend_from_slice(&4u16.to_be_bytes());
    cmap4.extend_from_slice(&(16u16 + seg_count_x2 * 4).to_be_bytes());
    cmap4.extend_from_slice(&0u16.to_be_bytes());
    cmap4.extend_from_slice(&seg_count_x2.to_be_bytes());
    cmap4.extend_from_slice(&search_range.to_be_bytes());
    cmap4.extend_from_slice(&entry_selector.to_be_bytes());
    cmap4.extend_from_slice(&range_shift.to_be_bytes());
    for &(cp, _) in &sorted_chars {
        cmap4.extend_from_slice(&cp.to_be_bytes());
    }
    cmap4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    cmap4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    for &(cp, _) in &sorted_chars {
        cmap4.extend_from_slice(&cp.to_be_bytes());
    }
    cmap4.extend_from_slice(&0xFFFFu16.to_be_bytes());
    for &(cp, gid) in &sorted_chars {
        let delta = gid.wrapping_sub(cp) as i16;
        cmap4.extend_from_slice(&delta.to_be_bytes());
    }
    cmap4.extend_from_slice(&1i16.to_be_bytes());
    for _ in 0..seg_count {
        cmap4.extend_from_slice(&0u16.to_be_bytes());
    }
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&cmap4);
    tables.insert(*b"cmap", cmap);

    // name table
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
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&(records.len() as u16).to_be_bytes());
    name.extend_from_slice(&(6u16 + (records.len() * 12) as u16).to_be_bytes());
    for (name_id, text) in &records {
        let encoded: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        name.extend_from_slice(&3u16.to_be_bytes());
        name.extend_from_slice(&1u16.to_be_bytes());
        name.extend_from_slice(&0x0409u16.to_be_bytes());
        name.extend_from_slice(&name_id.to_be_bytes());
        name.extend_from_slice(&(encoded.len() as u16).to_be_bytes());
        name.extend_from_slice(&(strings.len() as u16).to_be_bytes());
        strings.extend_from_slice(&encoded);
    }
    name.extend_from_slice(&strings);
    tables.insert(*b"name", name);

    // OpenType SVG table
    let mut svg = Vec::new();
    svg.extend_from_slice(&0u16.to_be_bytes()); // version
    svg.extend_from_slice(&10u32.to_be_bytes()); // svgDocumentListOffset
    svg.extend_from_slice(&0u32.to_be_bytes()); // reserved (uint32 per OpenType SVG spec)
    svg.extend_from_slice(&(svg_records.len() as u16).to_be_bytes());
    let mut doc_bytes = Vec::new();
    let docs_start = 2u32 + 12u32 * svg_records.len() as u32;
    for &(start, end, doc) in svg_records {
        let offset = docs_start + doc_bytes.len() as u32;
        svg.extend_from_slice(&start.to_be_bytes());
        svg.extend_from_slice(&end.to_be_bytes());
        svg.extend_from_slice(&offset.to_be_bytes());
        svg.extend_from_slice(&(doc.len() as u32).to_be_bytes());
        doc_bytes.extend_from_slice(doc);
    }
    svg.extend_from_slice(&doc_bytes);
    tables.insert(*b"SVG ", svg);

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

const SOLID_RED_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg"><rect id="glyph1" x="100" y="-700" width="800" height="600" fill="#ff0000"/></svg>"##;

pub(super) const GRADIENT_TRANSFORM_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg">
  <defs>
    <linearGradient id="grad" x1="0" y1="0" x2="1" y2="0">
      <stop offset="0%" stop-color="#ff0000"/>
      <stop offset="100%" stop-color="#0000ff"/>
    </linearGradient>
  </defs>
  <g id="glyph1" transform="translate(50, -700)">
    <rect x="0" y="0" width="900" height="600" fill="url(#grad)"/>
  </g>
</svg>"##;

const CURRENT_COLOR_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg"><rect id="glyph1" x="100" y="-600" width="600" height="500" fill="currentColor" fill-opacity="0.5"/></svg>"##;

const OVERHANG_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg"><rect id="glyph1" x="-250" y="-950" width="1600" height="1200" fill="#00ff00"/></svg>"##;

const SHARED_MULTI_GLYPH_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg">
  <g id="glyph1"><rect x="100" y="-600" width="600" height="500" fill="#ff0000"/></g>
  <g id="glyph2"><rect x="100" y="-600" width="600" height="500" fill="#0000ff"/></g>
</svg>"##;

const MALFORMED_SVG: &[u8] = b"<svg xmlns='http://www.w3.org/2000/svg'><rect unclosed";

#[test]
fn svg_solid_red_glyph_renders_across_scales_with_handoff_and_parity() -> Result<()> {
    let font_data = build_svg_test_font("GpuiTestSvgSolid", &['A'], &[(1, 1, SOLID_RED_SVG)]);
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Owned(font_data)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestSvgSolid".into(),
        ..Default::default()
    })?;
    let a_id = fonts
        .glyph_for_char(font_id, 'A')
        .context("missing 'A' in GpuiTestSvgSolid")?;

    let has_svg = svg_glyph::renderer().is_some();
    assert_eq!(
        fonts.state.read().fonts[font_id.0]
            .face_info
            .is_color_glyph(a_id),
        has_svg,
        "SVG glyph classification must match runtime ID2D1DeviceContext4 support"
    );
    if !has_svg {
        return Ok(());
    }

    // Verify DirectWrite's TranslateColorGlyphRun emits DWRITE_GLYPH_IMAGE_FORMATS_SVG.
    {
        let state = fonts.state.read();
        let params = render_params(font_id, a_id, 24.0, 1.0);
        let glyph_ids = [a_id.0 as u16];
        let factory4: IDWriteFactory4 = windows::core::Interface::cast(&fonts.components.factory)?;
        let emitted_svg: Result<bool> =
            state.with_glyph_run(&params, &glyph_ids, |glyph_run, origin| {
                let runs = unsafe {
                    factory4.TranslateColorGlyphRun(
                        origin,
                        glyph_run,
                        None,
                        super::COLOR_GLYPH_FORMATS,
                        DWRITE_MEASURING_MODE_NATURAL,
                        None,
                        0,
                    )?
                };
                while unsafe { runs.MoveNext() }?.as_bool() {
                    let run = unsafe { &*runs.GetCurrentRun()? };
                    if super::strip_outline_formats(run.glyphImageFormat)
                        == DWRITE_GLYPH_IMAGE_FORMATS_SVG
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            });
        let emitted_svg = emitted_svg?;
        assert!(
            emitted_svg,
            "expected DirectWrite TranslateColorGlyphRun to emit DWRITE_GLYPH_IMAGE_FORMATS_SVG"
        );
        // Verify GetGlyphImageData returns raw SVG bytes for inspection.
        let font_face4: IDWriteFontFace4 =
            windows::core::Interface::cast(&state.fonts[font_id.0].font_face)?;
        let raw = GlyphImageData::get(
            &font_face4,
            a_id.0 as u16,
            24,
            DWRITE_GLYPH_IMAGE_FORMATS_SVG,
        )?;
        assert_eq!(raw.bytes(), Some(SOLID_RED_SVG));
    }

    // Shaping marks 'A' as emoji.
    let layout = fonts.layout_line(
        "A",
        px(24.0),
        &[FontRun {
            font_id,
            len: "A".len(),
        }],
    );
    let shaped: Vec<_> = layout.runs.iter().flat_map(|r| &r.glyphs).collect();
    assert_eq!(shaped.len(), 1);
    assert!(shaped[0].is_emoji);

    for (font_size, scale_factor) in [(16.0, 1.0), (32.0, 1.0), (24.0, 2.0)] {
        let params = render_params(font_id, a_id, font_size, scale_factor);
        let bounds = fonts.glyph_raster_bounds(&params)?;
        assert!(
            !bounds.is_empty(),
            "empty bounds for SVG 'A' at {font_size}@{scale_factor}"
        );
        let em_size = font_size * scale_factor;
        let expected_w = (0.8 * em_size).round() as i32;
        let expected_h = (0.6 * em_size).round() as i32;
        assert!(
            (bounds.size.width.0 - expected_w).abs() <= 2
                && (bounds.size.height.0 - expected_h).abs() <= 2,
            "unexpected bounds {bounds:?} at em={em_size} (expected ~{expected_w}x{expected_h})"
        );
        assert!(
            bounds.origin.y.0 < 0,
            "SVG 'A' should sit above baseline: {bounds:?}"
        );
        {
            let state = fonts.state.read();
            let measured = state.measured.lock();
            assert!(
                matches!(
                    measured.as_ref().map(|entry| &entry.analysis),
                    Some(GlyphAnalysis::ColorBitmap(_))
                ),
                "expected cached ColorBitmap handoff for SVG 'A' at {font_size}@{scale_factor}"
            );
        }
        let (raster_size, pixels) = fonts.rasterize_glyph(&params, bounds)?;
        assert_eq!(raster_size, bounds.size);
        let (bgra, _) = pixels.as_chunks::<4>();
        let opaque: Vec<_> = bgra.iter().filter(|p| p[3] > 200).collect();
        assert!(!opaque.is_empty());
        for pixel in opaque {
            let [b, g, r, _a] = *pixel;
            assert!(
                b <= 2 && g <= 2 && r >= 250,
                "expected straight red BGRA for SVG 'A', got {pixel:?}"
            );
        }
        // Uncached path must match cached path byte-for-byte.
        let uncached = fonts.rasterize_glyph(&params, bounds)?;
        assert_eq!((raster_size, pixels), uncached);
    }
    Ok(())
}

#[test]
fn svg_gradient_transform_current_color_and_overhang_render_accurately() -> Result<()> {
    if svg_glyph::renderer().is_none() {
        return Ok(());
    }
    // Linear gradient + transform
    {
        let font_data = build_svg_test_font(
            "GpuiTestSvgGradient",
            &['A'],
            &[(1, 1, GRADIENT_TRANSFORM_SVG)],
        );
        let fonts = DirectWriteTextSystem::new()?;
        fonts.add_fonts(vec![Cow::Owned(font_data)])?;
        let font_id = fonts.font_id(&Font {
            family: "GpuiTestSvgGradient".into(),
            ..Default::default()
        })?;
        let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
        let params = render_params(font_id, a_id, 32.0, 1.0);
        let bounds = fonts.glyph_raster_bounds(&params)?;
        assert!(!bounds.is_empty());
        let (_, pixels) = fonts.rasterize_glyph(&params, bounds)?;
        let (bgra, _) = pixels.as_chunks::<4>();
        let has_red = bgra
            .iter()
            .any(|&[b, _g, r, a]| a > 200 && r > 180 && b < 80);
        let has_blue = bgra
            .iter()
            .any(|&[b, _g, r, a]| a > 200 && b > 180 && r < 80);
        assert!(
            has_red && has_blue && distinct_rgba_count(&pixels) > 8,
            "gradient SVG should render red-to-blue ramp (distinct={})",
            distinct_rgba_count(&pixels)
        );
    }

    // currentColor foreground brush (opaque black default, 0.5 fill-opacity -> straight black @ ~128 alpha)
    {
        let font_data = build_svg_test_font(
            "GpuiTestSvgCurrentColor",
            &['A'],
            &[(1, 1, CURRENT_COLOR_SVG)],
        );
        let fonts = DirectWriteTextSystem::new()?;
        fonts.add_fonts(vec![Cow::Owned(font_data)])?;
        let font_id = fonts.font_id(&Font {
            family: "GpuiTestSvgCurrentColor".into(),
            ..Default::default()
        })?;
        let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
        let params = render_params(font_id, a_id, 24.0, 1.0);
        let bounds = fonts.glyph_raster_bounds(&params)?;
        assert!(!bounds.is_empty());
        let (_, pixels) = fonts.rasterize_glyph(&params, bounds)?;
        let (bgra, _) = pixels.as_chunks::<4>();
        assert!(
            bgra.iter()
                .any(|&[b, g, r, a]| b <= 4 && g <= 4 && r <= 4 && (100..=155).contains(&a)),
            "expected semi-transparent black for currentColor SVG"
        );
    }

    // Blank glyf outline overhanging outside [0..advance, -ascent..descent]
    {
        let font_data = build_svg_test_font("GpuiTestSvgOverhang", &['A'], &[(1, 1, OVERHANG_SVG)]);
        let fonts = DirectWriteTextSystem::new()?;
        fonts.add_fonts(vec![Cow::Owned(font_data)])?;
        let font_id = fonts.font_id(&Font {
            family: "GpuiTestSvgOverhang".into(),
            ..Default::default()
        })?;
        let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
        let params = render_params(font_id, a_id, 20.0, 1.0);
        let bounds = fonts.glyph_raster_bounds(&params)?;
        // (-250, -950) width 1600, height 1200 at 20px => origin (-5, -19), size 32x24
        assert!(
            (bounds.origin.x.0 - (-5)).abs() <= 1
                && (bounds.origin.y.0 - (-19)).abs() <= 1
                && (bounds.size.width.0 - 32).abs() <= 2
                && (bounds.size.height.0 - 24).abs() <= 2,
            "overhanging SVG glyph clipped or misplaced: {bounds:?}"
        );
        let (_, pixels) = fonts.rasterize_glyph(&params, bounds)?;
        let (bgra, _) = pixels.as_chunks::<4>();
        assert!(
            bgra.iter()
                .any(|&[b, g, r, a]| a > 200 && g > 240 && r < 10 && b < 10)
        );
    }
    Ok(())
}

#[test]
fn svg_multi_glyph_shared_document_renders_distinct_colors() -> Result<()> {
    if svg_glyph::renderer().is_none() {
        return Ok(());
    }
    let font_data = build_svg_test_font(
        "GpuiTestSvgShared",
        &['A', 'B'],
        &[(1, 2, SHARED_MULTI_GLYPH_SVG)],
    );
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Owned(font_data)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestSvgShared".into(),
        ..Default::default()
    })?;
    let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
    let b_id = fonts.glyph_for_char(font_id, 'B').unwrap();
    assert!(
        fonts.state.read().fonts[font_id.0]
            .face_info
            .is_color_glyph(a_id)
    );
    assert!(
        fonts.state.read().fonts[font_id.0]
            .face_info
            .is_color_glyph(b_id)
    );

    let a_params = render_params(font_id, a_id, 24.0, 1.0);
    let a_bounds = fonts.glyph_raster_bounds(&a_params)?;
    let (_, a_pixels) = fonts.rasterize_glyph(&a_params, a_bounds)?;
    let (a_bgra, _) = a_pixels.as_chunks::<4>();
    assert!(
        a_bgra
            .iter()
            .any(|&[b, g, r, a]| a > 200 && r > 240 && g < 10 && b < 10),
        "glyph1 ('A') in shared SVG document should be red"
    );

    let b_params = render_params(font_id, b_id, 24.0, 1.0);
    let b_bounds = fonts.glyph_raster_bounds(&b_params)?;
    let (_, b_pixels) = fonts.rasterize_glyph(&b_params, b_bounds)?;
    let (b_bgra, _) = b_pixels.as_chunks::<4>();
    assert!(
        b_bgra
            .iter()
            .any(|&[b, g, r, a]| a > 200 && b > 240 && g < 10 && r < 10),
        "glyph2 ('B') in shared SVG document should be blue"
    );
    Ok(())
}

#[test]
fn svg_malformed_xml_fails_gracefully_without_panic() -> Result<()> {
    let font_data = build_svg_test_font("GpuiTestSvgMalformed", &['A'], &[(1, 1, MALFORMED_SVG)]);
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Owned(font_data)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestSvgMalformed".into(),
        ..Default::default()
    })?;
    let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
    let params = render_params(font_id, a_id, 24.0, 1.0);
    let bounds = fonts.glyph_raster_bounds(&params)?;
    assert!(
        bounds.is_empty(),
        "malformed SVG with blank outline should yield empty bounds, got {bounds:?}"
    );
    Ok(())
}

#[test]
fn svgz_gzip_compressed_glyph_behavior_is_safe() -> Result<()> {
    if svg_glyph::renderer().is_none() {
        return Ok(());
    }
    let svgz = gzip_stored(SOLID_RED_SVG);
    let font_data = build_svg_test_font("GpuiTestSvgz", &['A'], &[(1, 1, &svgz)]);
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Owned(font_data)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestSvgz".into(),
        ..Default::default()
    })?;
    let a_id = fonts.glyph_for_char(font_id, 'A').unwrap();
    let params = render_params(font_id, a_id, 24.0, 1.0);
    let bounds = fonts.glyph_raster_bounds(&params)?;
    // Direct2D on Windows 11 decompresses and renders SVGZ directly; guard cleanly if an older
    // Direct2D version declines the compressed stream.
    if !bounds.is_empty() {
        let (_, pixels) = fonts.rasterize_glyph(&params, bounds)?;
        let (bgra, _) = pixels.as_chunks::<4>();
        assert!(
            bgra.iter()
                .any(|&[b, g, r, a]| a > 200 && r > 240 && g < 10 && b < 10),
            "SVGZ rendered non-red pixels"
        );
    }
    Ok(())
}

#[test]
fn svg_has_color_glyph_matches_font_face_info() -> Result<()> {
    let font_data = build_svg_test_font("GpuiTestSvgParity", &['A', 'B'], &[(1, 1, SOLID_RED_SVG)]);
    let fonts = DirectWriteTextSystem::new()?;
    fonts.add_fonts(vec![Cow::Owned(font_data)])?;
    let font_id = fonts.font_id(&Font {
        family: "GpuiTestSvgParity".into(),
        ..Default::default()
    })?;
    let state = fonts.state.read();
    let font = &state.fonts[font_id.0];
    for gid in (0u32..3).map(GlyphId) {
        let params = render_params(font_id, gid, 16.0, 1.0);
        let drawn = state.has_color_glyph(&fonts.components, &params, None)?;
        let classified = font.face_info.is_color_glyph(gid);
        assert_eq!(drawn, classified, "mismatch for glyph {gid:?}");
    }
    Ok(())
}

#[test]
fn svg_bounds_guard_overflow_and_invalid_inputs() {
    let valid = D2D_RECT_F {
        left: 1.2,
        top: -15.4,
        right: 17.8,
        bottom: 2.1,
    };
    let bounds = pixel_bounds_from_rect(valid).unwrap();
    assert_eq!(bounds.origin, point(DevicePixels(0), DevicePixels(-17)));
    assert_eq!(bounds.size.width.0, 19);
    assert_eq!(bounds.size.height.0, 21);

    for rect in [
        D2D_RECT_F {
            left: 5.0,
            top: 0.0,
            right: 5.0,
            bottom: 10.0,
        },
        D2D_RECT_F {
            left: f32::NAN,
            top: 0.0,
            right: 10.0,
            bottom: 10.0,
        },
        D2D_RECT_F {
            left: 0.0,
            top: f32::NEG_INFINITY,
            right: 10.0,
            bottom: 10.0,
        },
        D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: (MAX_BITMAP_GLYPH_DIM as f32) + 1.0,
            bottom: 10.0,
        },
        D2D_RECT_F {
            left: i32::MAX as f32,
            top: 0.0,
            right: (i32::MAX as f32) + 5.0,
            bottom: 10.0,
        },
    ] {
        assert!(
            pixel_bounds_from_rect(rect).is_none(),
            "expected None for {rect:?}"
        );
    }
    assert!(
        super::d2d_color_glyph::paint_bounds_from_rect(valid, f32::NAN, Vector2::zero()).is_none()
    );
}
