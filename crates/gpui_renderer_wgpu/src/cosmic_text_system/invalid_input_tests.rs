use super::*;
use gpui::{font, px};

const PLEX: &[u8] =
    include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
const LILEX: &[u8] = include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf");

fn system() -> Result<(CosmicTextSystem, FontId)> {
    let text_system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
    text_system.add_fonts(vec![Cow::Borrowed(PLEX), Cow::Borrowed(LILEX)])?;
    let font_id = text_system.font_id(&font("IBM Plex Sans"))?;
    Ok((text_system, font_id))
}

fn params(font_id: FontId, glyph_id: GlyphId, font_size: f32) -> RenderGlyphParams {
    RenderGlyphParams {
        font_id,
        glyph_id,
        font_size: px(font_size),
        subpixel_variant: point(0, 0),
        scale_factor: 1.,
        is_emoji: false,
        subpixel_rendering: false,
        dilation: 0,
    }
}

fn assert_no_glyphs(layout: LineLayout, len: usize) {
    assert_eq!(layout.len, len);
    assert_eq!(layout.width, px(0.));
    assert_eq!((layout.ascent, layout.descent), (px(0.), px(0.)));
    assert!(layout.runs.is_empty());
}

#[test]
fn unknown_font_ids_measure_and_lay_out_nothing() -> Result<()> {
    let (text_system, font_id) = system()?;
    let unknown = FontId(99);
    let metrics = text_system.font_metrics(unknown);
    assert_eq!((metrics.ascent, metrics.descent), (0., 0.));
    assert!(text_system.advance(unknown, GlyphId(1)).is_err());
    assert_eq!(text_system.glyph_for_char(unknown, 'a'), None);
    for text in ["ab", "a\nb", "אב", ""] {
        let run = |len, font_id| FontRun { len, font_id };
        let layout = text_system.layout_line(text, px(14.), &[run(text.len(), unknown)]);
        assert_no_glyphs(layout, text.len());
        let runs = [run(0, font_id), run(text.len(), unknown)];
        assert_no_glyphs(text_system.layout_line(text, px(14.), &runs), text.len());
    }
    let runs = [FontRun {
        len: 1,
        font_id: unknown,
    }];
    assert_eq!(text_system.missing_glyphs("a", &runs, [0]).len(), 1);
    Ok(())
}

#[test]
fn glyph_numbers_above_u16_are_not_cut() -> Result<()> {
    let (text_system, font_id) = system()?;
    let glyph = text_system.glyph_for_char(font_id, 'A').context("no A")?;
    assert!(text_system.advance(font_id, glyph).is_ok());
    for number in [glyph.0 + 0x1_0000, u32::MAX] {
        assert!(text_system.advance(font_id, GlyphId(number)).is_err());
    }
    Ok(())
}

#[test]
fn unusable_font_sizes_lay_out_nothing() -> Result<()> {
    let (text_system, font_id) = system()?;
    for size in [
        -14.,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MAX,
        1e30,
    ] {
        for text in ["abc def", "a\nb", ""] {
            let runs = [FontRun {
                len: text.len(),
                font_id,
            }];
            assert_no_glyphs(text_system.layout_line(text, px(size), &runs), text.len());
        }
    }
    let runs = [FontRun { len: 3, font_id }];
    assert_eq!(text_system.layout_line("abc", px(0.), &runs).width, px(0.));
    Ok(())
}

#[test]
fn runs_that_do_not_fit_the_text_are_cut_to_it() -> Result<()> {
    let (text_system, _) = system()?;
    let mut with_fallback = font("IBM Plex Sans");
    with_fallback.fallbacks = Some(FontFallbacks::from_fonts(vec!["Lilex".into()]));
    let font_id = text_system.font_id(&with_fallback)?;
    let layout = |text: &str, lens: &[usize]| {
        let runs: Vec<_> = lens.iter().map(|&len| FontRun { len, font_id }).collect();
        let layout = text_system.layout_line(text, px(14.), &runs);
        let glyphs = layout.runs.iter().flat_map(|run| run.glyphs.iter());
        let glyphs: Vec<_> = glyphs
            .map(|glyph| (glyph.id, glyph.index, glyph.position))
            .collect();
        (layout.width, glyphs)
    };
    for (text, lens, cut) in [
        ("abc def", &[30][..], &[7][..]),
        ("abc def", &[3, usize::MAX][..], &[3, 4][..]),
        ("abc def", &[usize::MAX, usize::MAX][..], &[7, 0][..]),
        ("éé", &[1, 3][..], &[0, 4][..]),
        ("éé", &[3][..], &[2][..]),
        ("אבגד", &[3, 5][..], &[2, 6][..]),
        ("a 😀", &[3, 3][..], &[2, 4][..]),
    ] {
        assert_eq!(layout(text, lens), layout(text, cut), "{text:?} {lens:?}");
    }
    Ok(())
}

#[test]
fn glyphs_too_large_to_draw_are_refused() -> Result<()> {
    let (text_system, font_id) = system()?;
    let glyph = text_system.glyph_for_char(font_id, 'A').context("no A")?;
    for size in [1e4, 1e5, 1e30] {
        let mut params = params(font_id, glyph, size);
        assert!(text_system.glyph_raster_bounds(&params).is_err(), "{size}");
        params.is_emoji = true;
        assert!(text_system.glyph_raster_bounds(&params).is_err(), "{size}");
    }
    let large = text_system.glyph_raster_bounds(&params(font_id, glyph, 5000.))?;
    assert!(large.size.height.0 > 3000);
    Ok(())
}

#[test]
fn bounds_that_cannot_be_drawn_are_refused() -> Result<()> {
    let (text_system, font_id) = system()?;
    let glyph = text_system.glyph_for_char(font_id, 'A').context("no A")?;
    for subpixel_rendering in [false, true] {
        let mut params = params(font_id, glyph, 14.);
        params.subpixel_rendering = subpixel_rendering;
        for (x, y, width, height) in [
            (0, 0, -1, 10),
            (0, 0, 10, -1),
            (0, 0, -4, -4),
            (i32::MAX, 0, 10, 10),
            (0, i32::MAX, 10, 10),
            (0, 0, 100_000, 100_000),
            (0, 0, i32::MAX, i32::MAX),
            (0, 0, 1_000_000, 1),
        ] {
            let bounds = Bounds {
                origin: point(DevicePixels(x), DevicePixels(y)),
                size: size(DevicePixels(width), DevicePixels(height)),
            };
            let drawn = text_system.rasterize_glyph(&params, bounds);
            assert!(drawn.is_err(), "{bounds:?}");
        }
        let bounds = Bounds {
            origin: point(DevicePixels(i32::MIN), DevicePixels(0)),
            size: size(DevicePixels(10), DevicePixels(10)),
        };
        assert!(text_system.rasterize_glyph(&params, bounds).is_ok());
    }
    Ok(())
}

#[test]
fn a_font_without_units_per_em_lays_out_nothing() -> Result<()> {
    let head = PLEX.windows(4).position(|tag| tag == b"head");
    let record = head.context("no head table")?;
    let start = u32::from_be_bytes(PLEX[record + 8..record + 12].try_into()?) as usize;
    let units_per_em = start + 18;
    let mut broken = PLEX.to_vec();
    broken[units_per_em..units_per_em + 2].copy_from_slice(&[0, 0]);
    let text_system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
    text_system.add_fonts(vec![Cow::Owned(broken)])?;
    let font_id = text_system.font_id(&font("IBM Plex Sans"))?;
    for text in ["abc def", "a\nb"] {
        let runs = [FontRun {
            len: text.len(),
            font_id,
        }];
        assert_no_glyphs(text_system.layout_line(text, px(14.), &runs), text.len());
    }
    Ok(())
}
