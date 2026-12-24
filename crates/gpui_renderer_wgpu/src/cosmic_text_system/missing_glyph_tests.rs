use super::*;
use gpui::{font, px};

const PLEX: &[u8] =
    include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
const LILEX: &[u8] = include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf");

/// The place of the record of `table` in the table directory.
fn record_of(data: &[u8], table: &[u8; 4]) -> usize {
    let mut tags = data.windows(4);
    tags.position(|tag| tag == table).expect("no such table")
}

/// `data` with the field at `offset` of `table` set to `value`.
fn with_field(data: &[u8], table: &[u8; 4], offset: usize, value: u16) -> Vec<u8> {
    let record = record_of(data, table);
    let start = data[record + 8..record + 12].try_into().unwrap();
    let field = u32::from_be_bytes(start) as usize + offset;
    let mut data = data.to_vec();
    data[field..field + 2].copy_from_slice(&value.to_be_bytes());
    data
}

#[test]
fn generic_monospace_skips_fonts_without_letters() -> Result<()> {
    // Noto Color Emoji is monospaced, and has no letters either.
    let symbols = include_bytes!("../../../gpui/test_fonts/GpuiTestWithoutM.ttf");
    let is_fixed_pitch = 14;
    let symbols = with_field(symbols, b"post", is_fixed_pitch, 1);
    let text_system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
    text_system.add_fonts(vec![Cow::Owned(symbols)])?;
    let monospace = || text_system.generic_font_family(GenericFontFamily::Monospace);
    assert_eq!(monospace(), None);
    text_system.add_fonts(vec![Cow::Borrowed(LILEX)])?;
    assert_eq!(monospace(), Some("Lilex".into()));
    Ok(())
}

#[test]
fn vertical_tabs_and_form_feeds_draw_nothing() -> Result<()> {
    let text_system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
    text_system.add_fonts(vec![Cow::Borrowed(PLEX)])?;
    let font_id = text_system.font_id(&font("IBM Plex Sans"))?;
    let layout = |text: &str| {
        let len = text.len();
        text_system.layout_line(text, px(14.), &[FontRun { len, font_id }])
    };
    for (words, visual_order) in [
        (["ab", "c", "d"], [0, 1, 3, 5]),
        // A right-to-left line starts with its first word on the right.
        (["אב", "ג", "ד"], [8, 5, 2, 0]),
    ] {
        let widths = words.iter().map(|word| f32::from(layout(word).width));
        let width = widths.sum::<f32>();
        for separator in ["\u{b}", "\u{c}"] {
            let text = words.join(separator);
            let line = layout(&text);
            let glyphs = line.runs.iter().flat_map(|run| run.glyphs.iter());
            let (indices, x): (Vec<_>, Vec<_>) = glyphs
                .map(|glyph| (glyph.index, f32::from(glyph.position.x)))
                .unzip();
            assert_eq!(indices, visual_order, "{text:?}");
            assert!((f32::from(line.width) - width).abs() < 0.01, "{text:?}");
            assert!(
                x[0].abs() < 0.01 && x.is_sorted() && x[3] < width,
                "{text:?}: {x:?}"
            );
            assert_eq!(layout(separator).width, px(0.), "{separator:?}");
        }
    }
    Ok(())
}
