//! Lays out lines with marks, or with words that are read from right to left, from the cache of
//! shaped words that [`simple_line`](super::simple_line) has.
//!
//! These lines need the levels of the bidi algorithm, and their glyphs can only be placed once all
//! words are known. The rest is as in simple lines: words are shaped, broken and placed as
//! cosmic-text does it, so both paths lay out the same glyphs at the same positions.

use std::{cmp::Reverse, ops::Range, slice};

use super::{
    CosmicTextSystemState,
    choose_fallback::{has_long_part, is_in_long_word},
    has_several_scripts, shaped_levels,
    simple_line::{
        FontGlyphs, FontWords, FontsOfText, PreviousPart, SimpleWord, is_simple, punctuation_around,
    },
};
use cosmic_text::{AttrsList, ShapeSpan};
use gpui::{FontId, FontRun, LineLayout, Pixels, ShapedGlyph, ShapedGlyphs, ShapedRun};
use gpui_util::collections::FxHashMap;
use unicode_bidi::{BidiInfo, Level};
use unicode_linebreak::linebreaks;
use unicode_properties::UnicodeEmoji as _;
use unicode_segmentation::GraphemeCursor;

/// A glyph of a line, at first in its word and then in the line.
#[derive(Clone)]
struct PlacedGlyph {
    font_id: FontId,
    advance: f32,
    glyph: ShapedGlyph,
}

/// The glyphs of a word, or of a part of it in one font, from left to right.
struct WordPart<'a> {
    start: usize,
    glyphs: &'a FontGlyphs,
    ends_word: bool,
}

/// The fonts of a line, as far as its words were shaped.
struct TextFonts<'a> {
    of_words: FontsOfText<'a>,
    of_pairs: FontsOfText<'a>,
    next_runs: slice::Iter<'a, FontRun>,
    run_end: usize,
    previous: Option<PreviousPart>,
    /// Whether `choose_fallback_fonts` looks at words of the line.
    has_long_words: bool,
}

impl CosmicTextSystemState {
    /// Lays out a line in the steps of cosmic-text. Returns `None` if that isn't enough.
    pub(super) fn layout_complex_words(
        &mut self,
        text: &str,
        font_size: Pixels,
        font_runs: &[FontRun],
        fonts: &mut FxHashMap<FontId, FontWords>,
    ) -> Option<LineLayout> {
        let is_known = |ch| is_simple(ch) || is_complex(ch) || is_symbol(ch);
        if !text.chars().all(is_known) {
            return None;
        }
        let (ascent, descent) = self.ascent_and_descent(text, font_size, font_runs);
        let size = f32::from(font_size);
        let (levels, line_is_rtl) = if text.chars().any(is_right_to_left) {
            let bidi = BidiInfo::new(text, None);
            let paragraph = bidi.paragraphs.first()?;
            (shaped_levels(&bidi), paragraph.level.is_rtl())
        } else {
            (vec![Level::ltr(); text.len()], false)
        };
        // The fallback font of a long word is chosen for all of it, though a line can break within
        // it, its direction can change, and a no-break space at its end is shaped apart.
        let has_long_words = has_long_part(text);
        if has_long_words
            && (text.contains('\u{a0}') || levels.iter().any(|&level| level != levels[0]))
        {
            return None;
        }
        let of_words = FontsOfText::new(font_runs);
        let mut text_fonts = TextFonts {
            of_pairs: of_words.clone(),
            of_words,
            next_runs: font_runs.iter(),
            run_end: 0,
            previous: None,
            has_long_words,
        };
        // The glyphs of each word from left to right, and the words in reading order.
        let mut glyphs: Vec<PlacedGlyph> = Vec::with_capacity(text.len());
        let mut word_ends = vec![0];
        let mut span_levels = Vec::new();
        let mut span_ends = vec![0];
        let mut width = 0.0;
        let mut end = 0;
        for levels in levels.chunk_by(|a, b| a == b) {
            let level = levels[0];
            let span = end..end + levels.len();
            end = span.end;
            let mut span_width = 0.0;
            self.shape_words(text, span, level, fonts, &mut text_fonts, |part| {
                for (font_id, part_glyphs) in part.glyphs {
                    glyphs.extend(part_glyphs.iter().map(|glyph| PlacedGlyph {
                        font_id: *font_id,
                        advance: size * glyph.x_advance,
                        glyph: glyph.at(0.0, part.start, size),
                    }));
                }
                if part.ends_word {
                    // The order of an addition changes how it is rounded.
                    let advances = glyphs[word_ends[word_ends.len() - 1]..].iter();
                    let advances = advances.map(|glyph| glyph.advance);
                    span_width += if line_is_rtl {
                        advances.rev().sum::<f32>()
                    } else {
                        advances.sum()
                    };
                    word_ends.push(glyphs.len());
                }
            })?;
            width += span_width;
            span_levels.push(level);
            span_ends.push(word_ends.len() - 1);
        }

        let mut line = Vec::with_capacity(glyphs.len());
        for span in BidiInfo::reorder_visual(&span_levels) {
            let words = span_ends[span]..span_ends[span + 1];
            let mut place = |word: usize| {
                line.extend_from_slice(&glyphs[word_ends[word]..word_ends[word + 1]]);
            };
            if span_levels[span].is_rtl() {
                words.rev().for_each(place);
            } else {
                words.for_each(&mut place);
            }
        }
        // A line that is read from right to left is placed from its right edge.
        let mut x = if line_is_rtl { width } else { 0.0 };
        if line_is_rtl {
            for placed in line.iter_mut().rev() {
                x -= placed.advance;
                placed.glyph.position.x += Pixels::from(x);
            }
        } else {
            for placed in &mut line {
                placed.glyph.position.x += Pixels::from(x);
                x += placed.advance;
            }
        }
        // As `layout_line_no_separators` does, put the marks of a cluster behind its letter.
        for cluster in line.chunk_by_mut(|a, b| a.glyph.index == b.glyph.index) {
            cluster.sort_by_key(|placed| placed.advance == 0.0);
        }
        let runs = line.chunk_by(|a, b| a.font_id == b.font_id).map(|run| {
            // `from_vec` doesn't tell whether glyphs of a run in mixed order share a cluster.
            let mut glyphs = ShapedGlyphs::with_capacity(run.len());
            for placed in run {
                glyphs.push(placed.glyph.clone());
            }
            ShapedRun {
                font_id: run[0].font_id,
                glyphs,
            }
        });
        Some(LineLayout {
            font_size,
            width: width.into(),
            ascent: ascent.into(),
            descent: descent.into(),
            runs: runs.collect(),
            len: text.len(),
        })
    }

    /// Calls `place` with the glyphs of each word in a `span` of the text that has one level, in
    /// reading order.
    fn shape_words(
        &mut self,
        text: &str,
        span: Range<usize>,
        level: Level,
        fonts: &mut FxHashMap<FontId, FontWords>,
        text_fonts: &mut TextFonts,
        mut place: impl FnMut(WordPart),
    ) -> Option<()> {
        let mut start = span.start;
        for (end, _) in linebreaks(&text[span.clone()]) {
            let end = span.start + end;
            if text_fonts.has_long_words && is_in_long_word(text, end) {
                return None;
            }
            if end < span.end
                && let Some(pair) = punctuation_around(text, end)
            {
                if !is_cluster_boundary(text, end + 1) {
                    // cosmic-text looks for joined punctuation in the font of the emoji.
                    return None;
                }
                let (font_id, _) = text_fonts.of_pairs.font_at(end)?;
                let joined_pairs = &mut fonts.entry(font_id).or_default().joined_pairs;
                let is_joined = joined_pairs
                    .entry(pair)
                    .or_insert_with(|| self.joins_punctuation(pair, font_id));
                if (*is_joined)? {
                    continue;
                }
            } else if !is_cluster_boundary(text, end) {
                return None;
            }
            // Each space before a break is a word of its own.
            let spaces_start = start + text[start..end].trim_end().len();
            let word = (start < spaces_start).then_some(start..spaces_start);
            let spaces = text[spaces_start..end]
                .char_indices()
                .map(|(offset, space)| {
                    spaces_start + offset..spaces_start + offset + space.len_utf8()
                });
            for word in word.into_iter().chain(spaces) {
                self.shape_word(text, word, level, fonts, text_fonts, &mut place)?;
            }
            start = end;
        }
        Some(())
    }

    fn shape_word(
        &mut self,
        text: &str,
        word: Range<usize>,
        level: Level,
        fonts: &mut FxHashMap<FontId, FontWords>,
        text_fonts: &mut TextFonts,
        place: &mut impl FnMut(WordPart),
    ) -> Option<()> {
        while text_fonts.run_end <= word.start {
            text_fonts.run_end += text_fonts.next_runs.next()?.len;
        }
        // A fallback can draw text of two runs together.
        let is_in_one_run = word.end <= text_fonts.run_end;
        if !is_in_one_run && (level.is_rtl() || has_several_scripts(&text[word.clone()])) {
            return None;
        }
        let mut part_start = word.start;
        while part_start < word.end {
            let (font_id, font_end) = text_fonts.of_words.font_at(part_start)?;
            let part_end = font_end.min(word.end);
            let part = &text[part_start..part_end];
            if !is_in_one_run && !(part.chars().all(is_simple) && self.covers(part, font_id)) {
                return None;
            }
            let words = &mut fonts.entry(font_id).or_default().complex_words;
            let words = &mut words[usize::from(level.is_rtl())];
            let shaped = match words.get_mut(part) {
                Some(shaped) => shaped,
                None => words.entry(part.into()).or_insert(SimpleWord {
                    glyphs: self.shape_complex_word(part, font_id, level),
                    has_fallback: !self.covers(part, font_id),
                    is_used: true,
                }),
            };
            shaped.is_used = true;
            let has_fallback = shaped.has_fallback;
            let glyphs = shaped.glyphs.as_ref()?;
            let (mut first, mut last) = (glyphs.first()?.0, glyphs.last()?.0);
            if level.is_rtl() {
                (first, last) = (last, first);
            }
            if has_fallback
                && let Some(previous) = text_fonts.previous
                && self.stays_in_fallback(previous, part, first, font_id)
            {
                return None;
            }
            text_fonts.previous = Some(if part.chars().any(is_symbol) {
                PreviousPart::Emoji
            } else {
                PreviousPart::Text(last)
            });
            place(WordPart {
                start: part_start,
                glyphs,
                ends_word: part_end == word.end,
            });
            part_start = part_end;
        }
        Some(())
    }

    /// Shapes a word in the fonts that `layout_line_no_separators` chooses. Returns `None` if that
    /// depends on more than the word, or if the application has to load a font first.
    fn shape_complex_word(
        &mut self,
        word: &str,
        font_id: FontId,
        level: Level,
    ) -> Option<FontGlyphs> {
        let len = word.len();
        if has_several_scripts(word) {
            return None;
        }
        let shape = |state: &mut Self, attrs_list: &AttrsList| ShapeSpan {
            level,
            words: vec![state.shape_with_attributes(word, attrs_list, level)],
            decoration_spans: Vec::new(),
        };
        let font_runs = [FontRun { len, font_id }];
        let mut attrs_list = self.text_attributes(word, &font_runs);
        let promoted_faces = self.promoted_system_faces.len();
        self.choose_fallback_fonts(word, &font_runs, &mut attrs_list);
        if self.promoted_system_faces.len() != promoted_faces {
            return None;
        }
        let mut span = shape(self, &attrs_list);
        let spans = slice::from_ref(&span);
        if self.promote_missing_system_fallbacks(word, len, &attrs_list, spans) {
            return None;
        }
        let mut has_several_fonts = attrs_list.spans_iter().nth(1).is_some();
        if self.prefer_fallback_families(word, len, &mut attrs_list, spans) {
            span = shape(self, &attrs_list);
            has_several_fonts = true;
        }
        let glyphs = &mut span.words[0].glyphs;
        if level.is_rtl() {
            if has_several_fonts {
                // As `order_runs_in_rtl_words` does.
                glyphs.sort_by_key(|glyph| Reverse(glyph.start));
            } else if !glyphs.is_sorted_by_key(|glyph| Reverse(glyph.start)) {
                return None;
            }
        }
        self.glyphs_by_font(glyphs)
    }
}

/// Whether no cluster crosses `offset`, where a line can break.
fn is_cluster_boundary(text: &str, offset: usize) -> bool {
    text[offset..].chars().next().is_none_or(is_simple)
        || GraphemeCursor::new(offset, text.len(), true).is_boundary(text, 0) == Ok(true)
}

/// Whether a character that isn't simple is a symbol or part of an emoji, drawn from left to right.
fn is_symbol(ch: char) -> bool {
    !is_simple(ch)
        && (matches!(ch, '\u{2460}'..='\u{27bf}') || ch.is_emoji_char_or_emoji_component())
}

/// Whether a character is a mark, or belongs to a script whose letters take marks or change with
/// their neighbors. Characters that form a cluster with the next one are not among them.
fn is_complex(ch: char) -> bool {
    matches!(
        ch,
        '\u{300}'..='\u{36f}' // Combining marks
            | '\u{591}'..='\u{5f4}' // Hebrew
            | '\u{606}'..='\u{61b}' // Arabic
            | '\u{61d}'..='\u{6dc}'
            | '\u{6de}'..='\u{6ff}'
            | '\u{750}'..='\u{77f}'
            | '\u{900}'..='\u{d4d}' // Devanagari and the other scripts of India
            | '\u{d4f}'..='\u{dff}'
            | '\u{e00}'..='\u{eff}' // Thai and Lao
            | '\u{200c}' // The joiner of letters is part of emoji too
            | '\u{fb1d}'..='\u{fdff}' // Hebrew and Arabic letters with their marks
            | '\u{fe70}'..='\u{fefc}'
    )
}

/// Whether a character of [`is_complex`] is read from right to left.
fn is_right_to_left(ch: char) -> bool {
    matches!(ch, '\u{591}'..='\u{77f}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}')
}

#[cfg(test)]
mod tests {
    use super::super::simple_line::tests::{
        EMOJI, LILEX, PLEX, PLEX_SEMIBOLD, TOFU, check, text_system,
    };
    use super::super::tests::{rename_family, with_weight};
    use super::*;
    use crate::CosmicTextSystem;
    use gpui::{Font, FontFallbacks, FontWeight, PlatformTextSystem as _, font, px};
    use unicode_bidi::BidiClass::{AL, AN, BN, CS, EN, ES, ET, L, NSM, ON, R, WS};
    use unicode_segmentation::UnicodeSegmentation as _;

    /// Has only "m" and "y".
    const TEST_FALLBACK: &[u8] =
        include_bytes!("../../../gpui/test_fonts/GpuiTestFallback-Regular.ttf");
    const ARABIC: &[u8] =
        include_bytes!("../../../gpui_visual_tests/fonts/noto/NotoSansArabic-Regular.ttf");
    const HEBREW: &[u8] =
        include_bytes!("../../../gpui_visual_tests/fonts/noto/NotoSansHebrew-Regular.ttf");
    const DEVANAGARI: &[u8] =
        include_bytes!("../../../gpui_visual_tests/fonts/noto/NotoSansDevanagari-Regular.ttf");

    const COMPLEX_LINES: [&str; 24] = [
        "سلام",
        "سلام، امروز هوا خیلی خوب است!",
        "می\u{200c}خواهی (بعد از ظهر) به پارک برویم؟",
        "قال مُحَمَّدٌ: لا إله إلا الله",
        "السعر 25.50 $ أو ٣٤٫٥ فقط - Wi-Fi (free) متاح",
        "hello سلام world, and لا too",
        "שלום, היום מזג האוויר נעים מאוד",
        "בְּרֵאשִׁית בָּרָא אֱלֹהִים",
        "צה\"ל [2024] - ת\"א, 50% 😀",
        "abc שלום (def) עולם. 12:30",
        "שלום abc 12 def",
        "نص עברי text",
        "😀 שלום 👋🏽 سلام 漢字 ✓",
        "«שלום» - «سلام»",
        "नमस्ते, आज मौसम बहुत अच्छा है",
        "कि र्कि क्षत्रिय श्री कार्यालय।",
        "हिंदी and English, हाँ? 100%",
        "हिंदी 漢字 😀",
        "e\u{301}, замо\u{301}к a\u{300}\u{316}b",
        "Vie\u{323}\u{302}t x\u{36f} 漢 e\u{301}",
        "สวัสดี วันนี้ น้ำ 3.5",
        " שלום\u{a0} ",
        "אב ---- גד",
        "אב 1#( גד",
    ];

    /// Checks lines of two runs that end anywhere, such as within an emoji.
    fn check_two_runs(text_system: &CosmicTextSystem, text: &str, font: &Font, others: &[&Font]) {
        for (at, _) in text.char_indices() {
            for &other in others {
                let lens = [at, text.len() - at];
                check(
                    text_system,
                    text,
                    14.0,
                    &[(font, lens[0]), (other, lens[1])],
                );
                check(
                    text_system,
                    text,
                    14.0,
                    &[(other, lens[0]), (font, lens[1])],
                );
            }
        }
    }

    #[test]
    fn complex_lines_have_the_layout_of_cosmic_text() {
        let text_system = text_system(&[
            PLEX,
            PLEX_SEMIBOLD,
            LILEX,
            EMOJI,
            ARABIC,
            HEBREW,
            DEVANAGARI,
            TOFU,
        ]);
        let plex = font("IBM Plex Sans");
        let with_fallback = Font {
            fallbacks: Some(FontFallbacks::from_fonts(vec![
                "Noto Sans Hebrew".into(),
                "GpuiVisualTofu".into(),
            ])),
            ..plex.clone()
        };
        let tofu = font("GpuiVisualTofu");
        let others = [&plex.clone().bold(), &font("Lilex"), &with_fallback, &tofu];
        for text in COMPLEX_LINES {
            for font in [&plex].into_iter().chain(others) {
                for size in [0.3, 13.7, 14.0, 250.0] {
                    let is_simple = check(&text_system, text, size, &[(font, text.len())]);
                    assert!(is_simple, "{text:?} in {font:?}");
                }
            }
            check_two_runs(&text_system, text, &plex, &others);
        }
    }

    #[test]
    fn long_words_have_the_layout_of_cosmic_text() {
        let text_system = text_system(&[PLEX, PLEX_SEMIBOLD, HEBREW, TOFU]);
        let plex = font("IBM Plex Sans");
        for word in ["ש", "ก", "ภาษาไทย", "น้ำ"] {
            let word = word.repeat(40);
            for text in [&word, &format!("{word} {word}!")] {
                for font in [&plex, &plex.clone().bold()] {
                    let is_simple = check(&text_system, text, 14.0, &[(font, text.len())]);
                    assert!(is_simple, "{text:?}");
                }
            }
        }
    }

    #[test]
    fn words_that_are_read_from_right_to_left_are_placed_from_the_right() {
        let text_system = text_system(&[PLEX, HEBREW]);
        let plex = font("IBM Plex Sans");
        let order = |text: &str| {
            assert!(check(&text_system, text, 14.0, &[(&plex, text.len())]));
            let run = FontRun {
                font_id: text_system.font_id(&plex).unwrap(),
                len: text.len(),
            };
            let layout = text_system.layout_line(text, px(14.0), &[run]);
            let glyphs = layout.runs.iter().flat_map(|run| run.glyphs.iter());
            let glyphs: Vec<_> = glyphs.collect();
            assert!(glyphs.is_sorted_by_key(|glyph| glyph.position.x));
            assert!(glyphs[0].position.x.abs() < px(0.001));
            glyphs
                .iter()
                .map(|glyph| text[glyph.index..].chars().next().unwrap())
                .collect::<String>()
        };
        assert_eq!(order("אבג דה"), "הד גבא");
        assert_eq!(order("אב cd 12 (גד)"), ")דג( cd 12 בא");
        assert_eq!(order("ab אב גד cd"), "ab דג בא cd");
        assert_eq!(order("אב 12 cd"), "cd 12 בא");
        // The bracket has the glyph of the other one.
        let glyph = |text: &str, index: usize| {
            let run = FontRun {
                font_id: text_system.font_id(&plex).unwrap(),
                len: text.len(),
            };
            let layout = text_system.layout_line(text, px(14.0), &[run]);
            let mut glyphs = layout.runs.iter().flat_map(|run| run.glyphs.iter());
            glyphs.find(|glyph| glyph.index == index).unwrap().id
        };
        let [opening, closing] = [glyph("( )", 0), glyph("( )", 2)];
        assert_ne!(opening, closing);
        // It has its own glyph in a word that is read from left to right.
        let text = "e\u{301} (";
        assert!(check(&text_system, text, 14.0, &[(&plex, text.len())]));
        assert_eq!(glyph(text, 4), opening);
        assert_eq!(glyph("א (", 3), closing);
        assert_eq!(glyph("a (", 2), opening);
    }

    #[test]
    fn punctuation_is_joined_as_in_cosmic_text() {
        let text_system = text_system(&[LILEX, HEBREW]);
        let lilex = font("Lilex");
        let punctuation = || (' '..='~').filter(char::is_ascii_punctuation);
        for a in punctuation() {
            for b in punctuation() {
                let text = format!("x{a}{b}y {a}{b} {b}{a}{b}1 א{a}{b} {b}{a}ב");
                let is_simple = check(&text_system, &text, 14.0, &[(&lilex, text.len())]);
                assert!(is_simple, "{text}");
            }
        }
    }

    #[test]
    fn chosen_fallbacks_are_kept_as_in_cosmic_text() {
        let text_system = text_system(&[TEST_FALLBACK, PLEX, TOFU]);
        let font = Font {
            fallbacks: Some(FontFallbacks::from_fonts(vec![
                "IBM Plex Sans".into(),
                "GpuiVisualTofu".into(),
            ])),
            ..font("GpuiTestFallback")
        };
        for (text, expected) in [
            ("aא", true),
            ("אm", true),
            // The letter gets the font of the character before it, not the first that has it.
            ("אa", false),
            ("(אa", false),
        ] {
            let is_simple = check(&text_system, text, 14.0, &[(&font, text.len())]);
            assert_eq!(is_simple, expected, "{text:?}");
        }
    }

    #[test]
    fn preferred_fallback_families_are_used_as_in_cosmic_text() {
        let text_system = text_system(&[PLEX, PLEX_SEMIBOLD]);
        // For semibold text, cosmic-text finds the second font, but the first one is preferred.
        text_system
            .add_fonts(vec![
                rename_family(TOFU, "GpuiVisualTofu", "Noto Sans Mono").into(),
                with_weight(TOFU, 600).unwrap().into(),
            ])
            .unwrap();
        let semibold = Font {
            weight: FontWeight::SEMIBOLD,
            ..font("IBM Plex Sans")
        };
        for text in ["שלום עולם", "नमस्ते", "สวัสดี e\u{301}"] {
            let is_simple = check(&text_system, text, 14.0, &[(&semibold, text.len())]);
            assert!(is_simple, "{text:?}");
        }
    }

    #[test]
    fn words_leave_the_cache_when_unused_or_when_fonts_change() {
        let mut system_db = cosmic_text::fontdb::Database::new();
        system_db.load_font_data(HEBREW.to_vec());
        let text_system =
            CosmicTextSystem::from_locale_and_system_db("en-US".into(), system_db, "IBM Plex Sans");
        text_system.add_fonts(vec![PLEX.into()]).unwrap();
        let font_id = text_system.font_id(&font("IBM Plex Sans")).unwrap();
        let mut state = text_system.0.write();
        let is_simple = |state: &mut CosmicTextSystemState, text: &str| {
            let len = text.len();
            let layout = state.layout_simple_line(text, px(14.0), &[FontRun { len, font_id }]);
            layout.is_some()
        };
        assert!(is_simple(&mut state, "word"));
        // The first line with Hebrew letters loads their font.
        assert!(!is_simple(&mut state, "abc אבג"));
        assert!(state.simple_words.fonts.is_empty());
        assert!(is_simple(&mut state, "abc אבג"));
        state.simple_words.trim();
        assert!(is_simple(&mut state, "abc דה"));
        state.simple_words.trim();
        let [ltr, rtl] = &state.simple_words.fonts[&font_id].complex_words;
        assert!(ltr.contains_key("abc"));
        assert!(rtl.contains_key("דה"));
        assert!(!rtl.contains_key("אבג"));
    }

    #[test]
    fn some_complex_lines_are_left_to_cosmic_text() {
        let text_system = text_system(&[PLEX, ARABIC, HEBREW, DEVANAGARI, TOFU]);
        let plex = font("IBM Plex Sans");
        let semibold = plex.clone().bold();
        for text in [
            "\u{202e}abc\u{202c}",
            "\u{2067}abc\u{2069} שלום",
            "ܫܠܡܐ",
            "a \u{301}",
            "שלוםسلام",
            // The fallback font is chosen for both parts together.
            &format!("{0}?{0}", "ש".repeat(40)),
        ] {
            assert!(
                !check(&text_system, text, 14.0, &[(&plex, text.len())]),
                "{text:?}"
            );
        }
        // A run ends in a word of another font.
        for text in ["שלום", "سلام"] {
            let runs = [(&plex, 4), (&semibold, text.len() - 4)];
            assert!(!check(&text_system, text, 14.0, &runs), "{text:?}");
        }
        // The font has no glyph for the letter, and there is no fallback.
        let text_system = self::text_system(&[PLEX]);
        assert!(!check(&text_system, "a ש", 14.0, &[(&plex, "a ש".len())]));
    }

    #[test]
    fn complex_characters_are_drawn_as_expected() {
        for ch in ('\0'..=char::MAX).filter(|&ch| is_symbol(ch)) {
            let class = unicode_bidi::bidi_class(ch);
            assert!(
                matches!(class, BN | CS | EN | ES | ET | L | NSM | ON | WS),
                "{ch:?} {class:?}"
            );
            assert!(!super::super::has_complex_script(
                ch.encode_utf8(&mut [0; 4])
            ));
        }
        for ch in ('\0'..=char::MAX).filter(|&ch| is_complex(ch)) {
            let class = unicode_bidi::bidi_class(ch);
            assert!(
                matches!(class, AL | AN | BN | CS | EN | ES | ET | L | NSM | ON | R),
                "{ch:?} {class:?}"
            );
            assert!(
                !matches!(class, AL | AN | R) || is_right_to_left(ch),
                "{ch:?}"
            );
            assert_eq!(format!("{ch}a").graphemes(true).count(), 2, "{ch:?}");
        }
    }
}
