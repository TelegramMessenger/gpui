use gpui::{
    FallbackFontClass, FontFallbacks, FontRun, MissingGlyph, MissingGlyphSink, RenderGlyphParams,
    font, px,
};
use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
};
use wasm_bindgen::prelude::*;

fn main() {}

#[derive(Default)]
struct Reports(Mutex<Vec<MissingGlyph>>);

impl MissingGlyphSink for Reports {
    fn report(&self, missing: Vec<MissingGlyph>) {
        self.0.lock().expect("report lock").extend(missing);
    }
}

#[wasm_bindgen]
pub fn test_missing_glyph_notifications() -> Result<(), JsValue> {
    let platform = gpui_platform::current_platform(false);
    let text_system = platform.text_system();
    text_system
        .add_fonts(vec![Cow::Borrowed(include_bytes!(
            "../../../../assets/fonts/lilex/Lilex-Regular.ttf"
        ))])
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    let font_id = text_system
        .font_id(&font("Lilex"))
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    let reports = Arc::new(Reports::default());
    text_system.set_missing_glyph_sink(Some(reports.clone()));
    let text = "A界😀👨‍👩‍👧‍👦か\u{3099}";
    let runs = [FontRun {
        len: text.len(),
        font_id,
    }];
    let layout = text_system.layout_line(text, px(24.), &runs);
    let (fallback, emoji) = layout
        .runs
        .iter()
        .find_map(|run| {
            run.glyphs
                .iter()
                .find(|glyph| glyph.is_emoji)
                .map(|glyph| (run.font_id, glyph.id))
        })
        .expect("missing Canvas emoji");
    let ink = text_system
        .typographic_bounds(fallback, emoji)
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    let raster = text_system
        .glyph_raster_bounds(&RenderGlyphParams {
            font_id: fallback,
            glyph_id: emoji,
            font_size: px(text_system.font_metrics(fallback).units_per_em as f32),
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        })
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    assert_eq!(raster.bottom().0, (-ink.origin.y).ceil() as i32 + 1);
    assert_eq!(
        raster.top().0,
        (-ink.origin.y - ink.size.height).floor() as i32 - 1
    );
    let missing = reports.0.lock().expect("report lock").clone();
    assert_eq!(
        missing
            .iter()
            .map(|report| report.grapheme())
            .collect::<Vec<_>>(),
        ["界", "か\u{3099}"],
    );
    assert!(
        missing
            .iter()
            .all(|report| report.font_class() == FallbackFontClass::Monospace)
    );

    for graphemes in [
        vec!["🕸", "🕸", "🕸"],
        vec!["🕸", "🕸\u{fe0f}", "🕸\u{fe0e}", "🕸"],
    ] {
        reports.0.lock().expect("report lock").clear();
        let text = graphemes.concat();
        let layout = text_system.layout_line(
            &text,
            px(24.),
            &[FontRun {
                len: text.len(),
                font_id,
            }],
        );
        let glyphs = layout
            .runs
            .iter()
            .flat_map(|run| run.glyphs.iter().map(move |glyph| (run.font_id, glyph)))
            .collect::<Vec<_>>();
        assert_eq!(glyphs.len(), graphemes.len());
        let mut source_index = 0;
        for ((resolved_font, glyph), grapheme) in glyphs.iter().zip(&graphemes) {
            assert_ne!(
                *resolved_font, font_id,
                "Missing Lilex glyph must fall back"
            );
            assert_eq!(glyph.index, source_index, "Preserve each source grapheme");
            assert_eq!(glyph.is_emoji, grapheme.ends_with('\u{fe0f}'));
            source_index += grapheme.len();
        }
        assert_eq!(source_index, text.len());
        assert!(
            reports.0.lock().expect("report lock").is_empty(),
            "Every spider-web glyph must resolve, not just the first cached raster"
        );
    }

    reports.0.lock().expect("report lock").clear();
    let bundled = "Hello ©";
    let layout = text_system.layout_line(
        bundled,
        px(24.),
        &[FontRun {
            len: bundled.len(),
            font_id,
        }],
    );
    for run in &layout.runs {
        assert_eq!(run.font_id, font_id, "Retain existing bundled text glyphs");
        assert!(run.glyphs.iter().all(|glyph| !glyph.is_emoji));
    }
    assert!(reports.0.lock().expect("report lock").is_empty());

    reports.0.lock().expect("report lock").clear();
    text_system.set_missing_glyph_sink(None);
    text_system.layout_line(text, px(24.), &runs);
    assert!(reports.0.lock().expect("report lock").is_empty());
    Ok(())
}

#[wasm_bindgen]
pub fn test_emoji_fallback_presentation() -> Result<(), JsValue> {
    let platform = gpui_platform::current_platform(false);
    let text_system = platform.text_system();
    text_system
        .add_fonts(vec![Cow::Borrowed(include_bytes!(
            "../../../../assets/fonts/lilex/Lilex-Regular.ttf"
        ))])
        .map_err(|error| JsValue::from_str(&error.to_string()))?;

    let default_font = font("Lilex");
    let mut custom_font = default_font.clone();
    custom_font.fallbacks = Some(FontFallbacks::from_fonts(vec!["DejaVu Sans".into()]));
    let font_size = px(64.);
    let render = |font, text: &str, is_emoji| -> Result<_, JsValue> {
        let font_id = text_system
            .font_id(font)
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        let layout = text_system.layout_line(
            text,
            font_size,
            &[FontRun {
                len: text.len(),
                font_id,
            }],
        );
        let [run] = layout.runs.as_slice() else {
            panic!("Expected one emoji run");
        };
        assert_ne!(run.font_id, font_id);
        let glyph = &run.glyphs[0];
        assert_eq!(glyph.is_emoji, is_emoji, "Presentation for {text:?}");
        let params = RenderGlyphParams {
            font_id: run.font_id,
            glyph_id: glyph.id,
            font_size,
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji,
            subpixel_rendering: false,
            dilation: 0,
        };
        let bounds = text_system
            .glyph_raster_bounds(&params)
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        let raster = text_system
            .rasterize_glyph(&params, bounds)
            .map_err(|error| JsValue::from_str(&error.to_string()))?;
        Ok((layout.width, raster))
    };

    for text in ["😀", "🕸\u{fe0f}"] {
        let (default_width, default_raster) = render(&default_font, text, true)?;
        let (custom_width, custom_raster) = render(&custom_font, text, true)?;
        assert_eq!(
            custom_width, default_width,
            "Measure the browser emoji face for {text:?}"
        );
        assert!(
            custom_raster == default_raster,
            "Draw the browser emoji face for {text:?}"
        );
    }
    for text in ["🕸", "🕸\u{fe0e}"] {
        let (_, (_, alpha)) = render(&custom_font, text, false)?;
        assert!(alpha.iter().any(|&value| value > 0), "Draw {text:?}");
    }
    Ok(())
}
