//! Chooses the fallback fonts of long words before they are shaped.
//!
//! cosmic-text 0.19 shapes a word in the font of its attributes, and then replaces the missing
//! glyphs one by one, which takes quadratic time. Thai, Khmer and Burmese have no spaces between
//! words, so a whole paragraph can be one word here.

use std::{ops::Range, sync::Arc};

use super::{CosmicTextSystemState, char_script, charmap_covers};
use cosmic_text::{Attrs, AttrsList, Family, Font, FontSystem, Weight, fallback::FontFallbackIter};
use gpui::FontRun;
use gpui_util::collections::FxHashMap;
use itertools::Itertools as _;
use smallvec::SmallVec;
use swash::{Charmap, text::LineBreak};
use unicode_script::Script;
use unicode_segmentation::UnicodeSegmentation as _;

/// Parts of a word of at least this many bytes get their fallback font before they are shaped.
/// Shorter ones gain nothing from it.
pub(super) const LONG_PART: usize = 64;

impl CosmicTextSystemState {
    /// Gives the letters of long words that the font of the text lacks the font that cosmic-text
    /// would replace them with.
    pub(super) fn choose_fallback_fonts(
        &mut self,
        text: &str,
        font_runs: &[FontRun],
        attrs_list: &mut AttrsList,
    ) {
        if text.is_ascii() || !has_long_part(text) {
            return;
        }
        // Looking for the font of a letter also loads it.
        let mut start = 0;
        for run in font_runs {
            let run_text = text.get(start..start + run.len).unwrap_or_default();
            start += run.len;
            let mut scripts = SmallVec::<[Script; 2]>::new();
            for word in run_text.split(ends_word).filter(|word| has_long_part(word)) {
                let missing = word.chars().find(|&ch| {
                    is_letter(ch) && !charmap_covers(&self.loaded_fonts, run.font_id, ch)
                });
                if let Some(letter) = missing {
                    let s = char_script(letter);
                    if !scripts.contains(&s) {
                        scripts.push(s);
                        self.fallback_font(run.font_id, letter, &[]);
                    }
                }
            }
        }
        add_fallback_spans(&mut self.font_system, text, attrs_list);
    }
}

fn add_fallback_spans(font_system: &mut FontSystem, text: &str, attrs_list: &mut AttrsList) {
    let mut chosen = Vec::new();
    let spans = attrs_list.spans_iter().collect::<Vec<_>>();
    // cosmic-text shapes letters together across spans that select the same font.
    for spans in spans.chunk_by(|(a, a_attrs), (b, b_attrs)| {
        a.end == b.start && a_attrs.as_attrs().compatible(&b_attrs.as_attrs())
    }) {
        let ((first, attrs), (last, _)) = (spans[0], spans[spans.len() - 1]);
        let run_text = text.get(first.start..last.end).unwrap_or_default();
        let mut start = first.start;
        for piece in run_text.split_inclusive(ends_word) {
            let word = piece.trim_end_matches(ends_word);
            if has_long_part(word)
                && let Some(fallback) = fallback_for_word(font_system, word, &attrs.as_attrs())
            {
                for part in fallback.parts {
                    let part = start + part.start..start + part.end;
                    let first_span = spans.partition_point(|(span, _)| span.end <= part.start);
                    let covered = spans[first_span..]
                        .iter()
                        .take_while(|(span, _)| span.start < part.end);
                    chosen.extend(covered.map(|&(span, attrs)| {
                        let range = part.start.max(span.start)..part.end.min(span.end);
                        (
                            range,
                            attrs.clone(),
                            fallback.family.clone(),
                            fallback.weight,
                        )
                    }));
                }
            }
            start += piece.len();
        }
    }
    for (range, attrs, family, weight) in chosen {
        let attrs = attrs
            .as_attrs()
            .family(Family::Name(&family))
            .weight(weight);
        attrs_list.add_span(range, &attrs);
    }
}

/// The font for letters of a word that its own font lacks.
struct WordFallback {
    parts: Vec<Range<usize>>,
    family: Arc<str>,
    weight: Weight,
}

/// Returns `None` if a word has no such part, or if its letters are of several scripts or need
/// several fonts, since the shape of a letter can depend on its neighbors.
fn fallback_for_word(
    font_system: &mut FontSystem,
    word: &str,
    attrs: &Attrs<'_>,
) -> Option<WordFallback> {
    let script = letter_scripts(word).find(|&script| script != Script::Latin)?;
    let matches = font_system.get_font_matches(attrs);
    let families = [&attrs.family];
    let scripts = [script];
    let mut fonts = FontFallbackIter::new(
        font_system,
        &matches,
        &families,
        &scripts,
        word,
        attrs.weight,
    );
    let own_font = fonts.next()?;
    let own_charmap = own_font.as_swash().charmap();
    let mut letters = Vec::new();
    let mut symbols = Vec::new();
    // Memoize single-codepoint graphemes so long single-script words (e.g. 1,000 Hebrew/Thai
    // letters built from ~30 distinct codepoints) avoid redundant charmap and script lookups.
    let mut single_char_cache: FxHashMap<char, (Option<Script>, bool)> = FxHashMap::default();
    let mut distinct_single: SmallVec<[char; 32]> = SmallVec::new();
    let mut distinct_multi: Vec<&str> = Vec::new();

    if word.chars().all(is_single_char_grapheme) {
        for (start, ch) in word.char_indices() {
            let (ch_script, is_drawn) = *single_char_cache.entry(ch).or_insert_with(|| {
                let s = char_script(ch);
                let letter_script =
                    (!matches!(s, Script::Common | Script::Inherited | Script::Unknown))
                        .then_some(s);
                let drawn = is_invisible(ch) || own_charmap.map(ch) != 0;
                if let Some(letter) = letter_script
                    && letter == script
                    && !drawn
                {
                    distinct_single.push(ch);
                }
                (letter_script, drawn)
            });
            let grapheme = &word[start..start + ch.len_utf8()];
            match ch_script {
                Some(letter) if (letter == script) == is_drawn => return None,
                Some(_) if !is_drawn => letters.push((start, grapheme)),
                None if !is_drawn => symbols.push(grapheme),
                _ => {}
            }
        }
    } else {
        for (start, grapheme) in word.grapheme_indices(true) {
            let mut chars = grapheme.chars();
            let first = chars.next();
            let is_single = first.is_some() && chars.next().is_none();
            if let Some(ch) = first
                && is_single
            {
                let (ch_script, is_drawn) = *single_char_cache.entry(ch).or_insert_with(|| {
                    let s = char_script(ch);
                    let letter_script =
                        (!matches!(s, Script::Common | Script::Inherited | Script::Unknown))
                            .then_some(s);
                    let drawn = is_invisible(ch) || own_charmap.map(ch) != 0;
                    if let Some(letter) = letter_script
                        && letter == script
                        && !drawn
                    {
                        distinct_single.push(ch);
                    }
                    (letter_script, drawn)
                });
                match ch_script {
                    Some(letter) if (letter == script) == is_drawn => return None,
                    Some(_) if !is_drawn => letters.push((start, grapheme)),
                    None if !is_drawn => symbols.push(grapheme),
                    _ => {}
                }
            } else {
                let is_drawn = draws(&own_charmap, grapheme);
                match letter_scripts(grapheme).next() {
                    Some(letter) if (letter == script) == is_drawn => return None,
                    Some(_) if !is_drawn => {
                        letters.push((start, grapheme));
                        distinct_multi.push(grapheme);
                    }
                    None if !is_drawn => symbols.push(grapheme),
                    _ => {}
                }
            }
        }
    }

    let distinct_multi: Vec<&str> = if distinct_multi.len() > 1 {
        distinct_multi.into_iter().unique().collect()
    } else {
        distinct_multi
    };
    let font = fonts.find(|font| {
        let charmap = font.as_swash().charmap();
        distinct_single
            .iter()
            .any(|&ch| is_invisible(ch) || charmap.map(ch) != 0)
            || distinct_multi.iter().any(|letter| draws(&charmap, letter))
    })?;
    let charmap = font.as_swash().charmap();
    // Apart from the letters, a symbol that this font has could get another one.
    if !distinct_single
        .iter()
        .all(|&ch| is_invisible(ch) || charmap.map(ch) != 0)
        || !distinct_multi.iter().all(|letter| draws(&charmap, letter))
        || (!symbols.is_empty()
            && symbols
                .iter()
                .flat_map(|s| s.chars())
                .any(|ch| charmap.map(ch) != 0))
    {
        return None;
    }

    let mut parts = Vec::<Range<usize>>::new();
    for (start, letter) in letters {
        // Letters also join across characters that aren't drawn.
        let end = start + letter.len();
        let start = word[..start].trim_end_matches(is_invisible).len();
        match parts.last_mut() {
            Some(last) if last.end >= start => last.end = end,
            _ => parts.push(start..end),
        }
    }
    // cosmic-text goes through all spans for each word and each change of direction. That takes
    // longer than replacing the few glyphs of a short part.
    parts.retain(|part| part.len() >= LONG_PART);
    if parts.is_empty() {
        return None;
    }

    let face = font_system.db().face(font.id())?;
    let family = Arc::<str>::from(face.families.first()?.0.as_str());
    let face_weight = face.weight;
    let mut attrs = attrs.clone().family(Family::Name(&family));
    let matched = if first_font(font_system, &attrs) == Some(font.id()) {
        true
    } else if font.as_swash().variations().next().is_some() {
        false
    } else {
        // A font is only found by its name in a weight that it has.
        attrs = attrs.weight(face_weight);
        first_font(font_system, &attrs) == Some(font.id())
    };
    let weight = attrs.weight;
    matched.then_some(WordFallback {
        parts,
        family,
        weight,
    })
}

/// The font in which cosmic-text shapes text with these attributes first.
fn first_font(font_system: &mut FontSystem, attrs: &Attrs<'_>) -> Option<cosmic_text::fontdb::ID> {
    let matches = font_system.get_font_matches(attrs);
    FontFallbackIter::new(
        font_system,
        &matches,
        &[&attrs.family],
        &[],
        "",
        attrs.weight,
    )
    .next()
    .map(|font: Arc<Font>| font.id())
}

/// Whether `text` has a part of at least `LONG_PART` bytes without an ASCII character.
pub(super) fn has_long_part(text: &str) -> bool {
    let mut len = 0;
    text.len() >= LONG_PART
        && text.bytes().any(|byte| {
            len = if byte.is_ascii() { 0 } else { len + 1 };
            len == LONG_PART
        })
}

/// Whether `offset` is within a word that [`CosmicTextSystemState::choose_fallback_fonts`] chooses a
/// font for, so that the parts around it can't be shaped apart.
pub(super) fn is_in_long_word(text: &str, offset: usize) -> bool {
    let (before, after) = text.split_at(offset);
    if after.is_empty() || before.ends_with(ends_word) || after.starts_with(ends_word) {
        return false;
    }
    let start = before.rfind(ends_word).map_or(0, |start| {
        start + before[start..].chars().next().map_or(0, char::len_utf8)
    });
    let end = after.find(ends_word).map_or(text.len(), |end| offset + end);
    has_long_part(&text[start..end])
}

/// Whether a word ends at `ch`, since a line can break there.
fn ends_word(ch: char) -> bool {
    match swash::text::Codepoint::line_break(ch) {
        LineBreak::CJ | LineBreak::H2 | LineBreak::H3 | LineBreak::ID => true,
        // No-break spaces.
        LineBreak::GL => false,
        _ => ch.is_whitespace(),
    }
}

/// Characters that never join into multi-codepoint grapheme clusters with each other
/// (printable ASCII, Cyrillic letters, Hebrew base letters, Arabic base letters).
#[inline]
fn is_single_char_grapheme(ch: char) -> bool {
    matches!(
        ch,
        ' '..='~'
            | '\u{0401}'
            | '\u{0410}'..='\u{044f}'
            | '\u{0451}'
            | '\u{05d0}'..='\u{05ea}'
            | '\u{0621}'..='\u{063a}'
            | '\u{0641}'..='\u{064a}'
    )
}

/// Whether `ch` has a script of its own. Digits, punctuation and marks take those of their
/// neighbors.
#[inline]
fn is_letter(ch: char) -> bool {
    !matches!(
        char_script(ch),
        Script::Common | Script::Inherited | Script::Unknown
    )
}

fn letter_scripts(text: &str) -> impl Iterator<Item = Script> {
    text.chars()
        .map(char_script)
        .filter(|script| !matches!(script, Script::Common | Script::Inherited | Script::Unknown))
}

/// Whether a font draws all of `grapheme`. Shaping composes a letter with its marks where it can,
/// so a font with an "é" needs no combining accent for it.
fn draws(charmap: &Charmap<'_>, grapheme: &str) -> bool {
    let has = |ch| is_invisible(ch) || charmap.map(ch) != 0;
    let mut chars = grapheme.chars();
    let Some(mut letter) = chars.next() else {
        return true;
    };
    has(letter)
        && chars.all(|mark| {
            let composed = <char as swash::text::Codepoint>::compose(letter, mark);
            let composed = composed.filter(|&ch| charmap.map(ch) != 0);
            letter = composed.unwrap_or(letter);
            composed.is_some() || has(mark)
        })
}

/// Whether `ch` is never drawn, so that no font has to have it.
fn is_invisible(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{e0100}'..='\u{e01ef}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CosmicTextSystem;
    use cosmic_text::{ShapeLine, Shaping, Style, fontdb::Database};
    use gpui::{PlatformTextSystem as _, px};

    const PLEX: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
    const PLEX_SEMIBOLD_ITALIC: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBoldItalic.ttf");
    const ARABIC: &[u8] =
        include_bytes!("../../../gpui_visual_tests/fonts/noto/NotoSansArabic-Regular.ttf");
    const DEVANAGARI: &[u8] =
        include_bytes!("../../../gpui_visual_tests/fonts/noto/NotoSansDevanagari-Regular.ttf");
    const HEBREW: &[u8] =
        include_bytes!("../../../gpui_visual_tests/fonts/noto/NotoSansHebrew-Regular.ttf");
    /// Has a glyph for every character.
    const TOFU: &[u8] = include_bytes!("../../../gpui_visual_tests/fonts/GpuiVisualTofu.ttf");

    fn font_system(fonts: &[&[u8]]) -> FontSystem {
        let mut db = Database::new();
        for font in fonts {
            db.load_font_data(font.to_vec());
        }
        FontSystem::new_with_locale_and_db("en-US".to_string(), db)
    }

    fn plex(text: &str) -> AttrsList {
        let mut attrs_list = AttrsList::new(&Attrs::new());
        let attrs = Attrs::new().family(Family::Name("IBM Plex Sans"));
        attrs_list.add_span(0..text.len(), &attrs);
        attrs_list
    }

    /// The parts of `text` that get another font than IBM Plex Sans.
    fn fallbacks<'a>(font_system: &mut FontSystem, text: &'a str) -> Vec<(&'a str, String)> {
        let mut attrs_list = plex(text);
        add_fallback_spans(font_system, text, &mut attrs_list);
        let parts = attrs_list.spans_iter().filter_map(|(range, attrs)| {
            let attrs = attrs.as_attrs();
            let Family::Name(family) = attrs.family else {
                return None;
            };
            (family != "IBM Plex Sans").then(|| (&text[range.clone()], family.to_string()))
        });
        parts.collect()
    }

    #[test]
    fn long_words_start_with_their_fallback_font() {
        let in_hebrew = |parts: &[&str]| {
            let parts = parts.iter().map(|part| part.to_string());
            parts
                .map(|part| (part, "Noto Sans Hebrew".to_string()))
                .collect::<Vec<_>>()
        };
        let check = |font_system: &mut FontSystem, text: &str, parts: &[&str]| {
            let found = fallbacks(font_system, text);
            let found = found
                .into_iter()
                .map(|(part, name)| (part.to_string(), name));
            assert_eq!(found.collect::<Vec<_>>(), in_hebrew(parts), "{text:?}");
        };

        let mut fonts = font_system(&[PLEX, DEVANAGARI, ARABIC, HEBREW]);
        let word = "\u{5e9}\u{5dc}\u{5d5}\u{5dd}".repeat(LONG_PART / 8);
        // The font has the first three itself, and lines can break around the last two.
        for between in ["(12)", "PDF", " ", "\u{4e2d}", "\u{ac00}"] {
            let text = format!("{between}{word}{between}{word}{between}");
            check(&mut fonts, &text, &[&word, &word]);
        }
        // No font has U+2500, and letters join across invisible characters.
        check(
            &mut fonts,
            &format!("{word}\u{2500}{word}"),
            &[&word, &word],
        );
        for invisible in ["\u{200d}", "\u{200f}", "\u{2060}"] {
            let text = format!("{invisible}{word}{invisible}{word}");
            check(&mut fonts, &text, &[&text]);
        }

        // No font has U+0E01.
        let short = &word[..LONG_PART - 4];
        let text = format!("{short}PDF{word}.{short} {word}\u{e01}");
        check(&mut fonts, &text, &[&word]);
        let arabic = "\u{643}\u{62a}\u{628}".repeat(20);
        for text in [
            format!("{short} {short}\u{3000}{short}\u{4e2d}{short}\u{ac00}{short}"),
            format!("{short}PDF{short}.{short}"),
            // The font of the letters has U+25CC too, but no font has U+1EE00.
            format!("{word}\u{25cc}{word}"),
            format!("{word}\u{a0}\u{25cc}"),
            format!("{arabic}\u{1ee00}"),
        ] {
            check(&mut fonts, &text, &[]);
        }

        // The second font has every letter, but the last one is made for Hebrew.
        let mut fonts = font_system(&[PLEX, TOFU, HEBREW]);
        check(&mut fonts, &word, &[&word]);
        for text in [
            // The own font has U+0431, but not U+0460.
            "\u{431}".to_owned() + &"\u{460}".repeat(LONG_PART),
            "\u{460}".repeat(LONG_PART) + "\u{431}",
            // Letters of two scripts.
            "\u{460}".repeat(LONG_PART) + "\u{e01}",
        ] {
            check(&mut fonts, &text, &[]);
        }
    }

    #[test]
    fn long_words_look_as_cosmic_text_shapes_them() {
        let visible_glyphs = |fonts: &mut FontSystem, text: &str, attrs_list: &AttrsList| {
            let line = ShapeLine::new(fonts, text, attrs_list, Shaping::Advanced, 4);
            let words = line.spans.iter().flat_map(|span| &span.words);
            let glyphs = words.flat_map(|word| &word.glyphs);
            let mut glyphs = glyphs
                .filter(|glyph| !text[glyph.start..].starts_with(is_invisible))
                .map(|glyph| {
                    let placement = [glyph.x_advance, glyph.x_offset, glyph.y_offset];
                    let font = (glyph.metadata, glyph.font_id, glyph.glyph_id);
                    (glyph.start, font, placement)
                })
                .collect::<Vec<_>>();
            glyphs.sort_by_key(|glyph| glyph.0);
            glyphs
        };
        let plain = Attrs::new().family(Family::Name("IBM Plex Sans"));
        let slanted = plain.clone().weight(Weight::SEMIBOLD).style(Style::Italic);
        for attrs in [plain, slanted] {
            // The fonts of the last two have a symbol for any script too.
            for (word, symbol) in [
                ("\u{5e9}\u{5c1}\u{5b8}\u{5dc}\u{5d5}\u{5b9}\u{5dd}", ""),
                (
                    "\u{645}\u{64e}\u{631}\u{62d}\u{628}\u{627}\u{647}",
                    "\u{640}",
                ),
                ("\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}", "\u{964}"),
            ] {
                // A cache of shaped words may not tell directions apart by itself.
                let mut fonts =
                    font_system(&[PLEX, PLEX_SEMIBOLD_ITALIC, ARABIC, DEVANAGARI, HEBREW]);
                let word = word.repeat(5);
                for between in [
                    "", " ", "12", "/", "(", "a", "\u{200d}", "\u{2060}", "\u{2500}", "\u{e01}",
                    "\u{640}", "\u{964}",
                ] {
                    let text = format!("a {word}{between}{word}{between}{word}");
                    let mut own_attrs = AttrsList::new(&Attrs::new());
                    own_attrs.add_span(0..text.len(), &attrs);
                    let last_run = text.ceil_char_boundary(text.len() - LONG_PART / 2);
                    own_attrs.add_span(last_run..text.len(), &attrs.clone().metadata(1));
                    let mut attrs_list = own_attrs.clone();
                    add_fallback_spans(&mut fonts, &text, &mut attrs_list);
                    let is_mixed = between == "\u{e01}" || !between.is_empty() && between == symbol;
                    assert_eq!(attrs_list == own_attrs, is_mixed, "{text:?}");
                    assert_eq!(
                        visible_glyphs(&mut fonts, &text, &attrs_list),
                        visible_glyphs(&mut fonts, &text, &own_attrs),
                        "{text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn lines_choose_fallback_fonts_before_shaping() {
        let system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
        system.add_fonts(vec![PLEX.into(), HEBREW.into()]).unwrap();
        let font_id = system.font_id(&gpui::font("IBM Plex Sans")).unwrap();
        // The own font has the invisible character too, and would be used for it alone.
        let word = "\u{5d0}".repeat(LONG_PART);
        let text = format!("{word}\u{2060}{word}");
        let len = text.len();
        let layout = system.layout_line(&text, px(14.), &[FontRun { len, font_id }]);
        assert_eq!(layout.runs.len(), 1);
    }
}
