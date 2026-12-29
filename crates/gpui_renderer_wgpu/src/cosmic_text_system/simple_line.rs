//! Lays out lines of simple text from a cache of their shaped words.
//!
//! cosmic-text 0.19 also caches shaped words, but looks each one up by its text and all attributes
//! of its font. Before that, it resolves the direction of every character, and it shapes each pair
//! of punctuation where a line can break to see whether the font joins the two. Simple text needs
//! none of it, and neither do emoji, apart from a font of their own. Chinese, Japanese and Korean
//! are mostly drawn in fallback fonts, which are chosen for one word at a time. Words are still
//! shaped and broken as cosmic-text does it, so both paths lay out the same glyphs at the same
//! positions.

use std::{
    iter::{self, Peekable},
    mem,
    ops::Range,
    slice,
    sync::atomic::Ordering::Relaxed,
};

use super::{
    CosmicTextSystemState, LoadedFont, UserFallbackCandidate, charmap_covers,
    has_emoji_presentation,
};
use cosmic_text::{Attrs, AttrsList, ShapeGlyph, ShapeLine, ShapeWord, Shaping};
use gpui::{
    FontFaceInfo, FontId, FontRun, GlyphId, LineLayout, Pixels, ShapedGlyph, ShapedGlyphs,
    ShapedRun, point,
};
use gpui_util::collections::FxHashMap;
use unicode_bidi::Level;
use unicode_linebreak::linebreaks;
use unicode_properties::UnicodeEmoji as _;
use unicode_segmentation::UnicodeSegmentation as _;

/// The words of simple lines that were shaped so far.
#[derive(Default)]
pub(super) struct SimpleWords {
    pub(super) fonts: FxHashMap<FontId, FontWords>,
    /// Glyphs of the current run. Kept to reuse the allocation.
    glyphs: Vec<ShapedGlyph>,
    /// Emoji of the current line. Kept to reuse the allocation.
    emoji: Vec<Emoji>,
}

/// An emoji in a line.
struct Emoji {
    range: Range<usize>,
    /// Whether its font run starts with it.
    starts_run: bool,
    /// Whether its font run ends with it.
    ends_run: bool,
}

/// The words and emoji of text in a font.
#[derive(Default)]
pub(super) struct FontWords {
    pub(super) words: FxHashMap<Box<str>, SimpleWord>,
    /// The words of [`complex_line`](super::complex_line) that are read from left to right, and
    /// from right to left. Brackets have other glyphs in each.
    pub(super) complex_words: [FxHashMap<Box<str>, SimpleWord>; 2],
    /// Whether the font joins two punctuation characters. `None` if it can't draw them by itself.
    pub(super) joined_pairs: FxHashMap<[char; 2], Option<bool>>,
}

impl FontWords {
    fn is_empty(&self) -> bool {
        let Self {
            words,
            complex_words,
            joined_pairs,
        } = self;
        words.is_empty() && complex_words.iter().all(FxHashMap::is_empty) && joined_pairs.is_empty()
    }
}

pub(super) struct SimpleWord {
    /// The glyphs by their fonts. `None` if some have no font, or need cosmic-text to place them.
    pub(super) glyphs: Option<FontGlyphs>,
    /// Whether the font of the text lacks a character. Its fallback can depend on the whole word.
    pub(super) has_fallback: bool,
    /// Whether a line had this word since the last [`SimpleWords::trim`].
    pub(super) is_used: bool,
}

/// What comes before a word in its line.
#[derive(Clone, Copy)]
pub(super) enum PreviousPart {
    /// Text that ends in this font.
    Text(FontId),
    Emoji,
}

/// Glyphs of a word next to each other in the same font.
pub(super) type FontGlyphs = Box<[(FontId, Box<[SimpleGlyph]>)]>;

/// A glyph of a shaped word, with lengths in ems.
pub(super) struct SimpleGlyph {
    id: GlyphId,
    is_emoji: bool,
    /// The byte offset in the word.
    start: usize,
    pub(super) x_advance: f32,
    x_offset: f32,
    y_offset: f32,
}

impl SimpleGlyph {
    fn new(glyph: &ShapeGlyph, face_info: &FontFaceInfo) -> Self {
        let id = GlyphId(glyph.glyph_id.into());
        Self {
            id,
            is_emoji: face_info.is_color_glyph(id),
            start: glyph.start,
            x_advance: glyph.x_advance,
            x_offset: glyph.x_offset,
            y_offset: glyph.y_offset,
        }
    }

    /// The glyph in a line, `x` pixels from its left edge, in a word that starts at `word_start`.
    pub(super) fn at(&self, x: f32, word_start: usize, size: f32) -> ShapedGlyph {
        ShapedGlyph {
            id: self.id,
            position: point(
                (x + size * self.x_offset).into(),
                (0.0 - size * self.y_offset).into(),
            ),
            index: word_start + self.start,
            is_emoji: self.is_emoji,
        }
    }
}

impl SimpleWords {
    /// Removes words that no line had since the last call, drops fonts that became empty,
    /// and shrinks excess table and scratch capacities.
    pub(super) fn trim(&mut self) {
        self.fonts.retain(|_, font| {
            for words in iter::once(&mut font.words).chain(&mut font.complex_words) {
                words.retain(|_, word| mem::take(&mut word.is_used));
                if words.is_empty() {
                    *words = FxHashMap::default();
                } else {
                    words.shrink_to_fit();
                }
            }
            if font.joined_pairs.is_empty() {
                font.joined_pairs = FxHashMap::default();
            } else {
                font.joined_pairs.shrink_to_fit();
            }
            !font.is_empty()
        });
        if self.fonts.is_empty() {
            self.fonts = FxHashMap::default();
        } else {
            self.fonts.shrink_to_fit();
        }
        self.glyphs = Vec::new();
        self.emoji = Vec::new();
    }

    #[cfg(test)]
    pub(super) fn scratch_capacities(&self) -> (usize, usize) {
        (self.glyphs.capacity(), self.emoji.capacity())
    }
}

impl CosmicTextSystemState {
    /// Lays out a line of simple text and emoji, or one that `layout_complex_words` can take, with
    /// the same result as `layout_line_no_separators`. Returns `None` for other lines.
    pub(super) fn layout_simple_line(
        &mut self,
        text: &str,
        font_size: Pixels,
        font_runs: &[FontRun],
    ) -> Option<LineLayout> {
        if text.is_empty() || !self.runs_are_shaped_apart(text, font_runs) {
            return None;
        }
        let mut words = mem::take(&mut self.simple_words);
        let promoted_faces = self.promoted_system_faces.len();
        let layout = if find_emoji(text, font_runs, &mut words.emoji) {
            self.layout_simple_words(text, font_size, font_runs, &mut words)
        } else {
            self.layout_complex_words(text, font_size, font_runs, &mut words.fonts)
        };
        if self.promoted_system_faces.len() != promoted_faces {
            // A word needed a new font, in which cosmic-text could draw the other words too.
            return None;
        }
        words.glyphs.clear();
        words.emoji.clear();
        self.simple_words = words;
        if layout.is_some() {
            self.trim_shaped_words(text.len());
        }
        layout
    }

    /// Whether the runs cover the text, and cosmic-text shapes no letters of two runs together, as
    /// it does if their fonts differ only in features or fallbacks.
    fn runs_are_shaped_apart(&self, text: &str, font_runs: &[FontRun]) -> bool {
        let mut end = 0;
        let mut previous = None;
        for run in font_runs.iter().filter(|run| run.len > 0) {
            end += run.len;
            if !text.is_char_boundary(end) {
                return false;
            }
            if let Some(previous) = previous.replace(run.font_id)
                && previous != run.font_id
                && !self.fonts_are_shaped_apart(previous, run.font_id)
            {
                return false;
            }
        }
        end == text.len()
    }

    fn fonts_are_shaped_apart(&self, a: FontId, b: FontId) -> bool {
        let (a, b) = (self.loaded_font(a), self.loaded_font(b));
        let face = |font: &LoadedFont| self.font_system.db().face(font.font.id());
        let (Some(a_face), Some(b_face)) = (face(a), face(b)) else {
            return false;
        };
        let differs = a.weight != b.weight
            || a_face.style != b_face.style
            || a_face.stretch != b_face.stretch
            || a_face.families.first() != b_face.families.first();
        // cosmic-text looks for joined punctuation with the features of the first run.
        differs && a.features == b.features
    }

    fn layout_simple_words(
        &mut self,
        text: &str,
        font_size: Pixels,
        font_runs: &[FontRun],
        words: &mut SimpleWords,
    ) -> Option<LineLayout> {
        let SimpleWords {
            fonts,
            glyphs,
            emoji,
        } = words;
        let (ascent, descent) = self.ascent_and_descent(text, font_size, font_runs);
        let size = f32::from(font_size);
        let mut runs = Vec::with_capacity(1);
        let mut line_width = 0.0;
        let mut x = 0.0;
        let mut font_of_run = None;
        let mut previous = None;
        let mut fonts_of_words = FontsOfText::new(font_runs);
        let mut fonts_of_pairs = fonts_of_words.clone();
        let mut next_emoji = emoji.iter().peekable();
        let mut start = 0;
        for (end, _) in linebreaks(text) {
            if let Some(pair) = punctuation_around(text, end) {
                if emoji
                    .binary_search_by_key(&end, |emoji| emoji.range.start)
                    .is_ok()
                {
                    return None;
                }
                let (font_id, _) = fonts_of_pairs.font_at(end)?;
                let joined_pairs = &mut fonts.entry(font_id).or_default().joined_pairs;
                let is_joined = joined_pairs
                    .entry(pair)
                    .or_insert_with(|| self.joins_punctuation(pair, font_id));
                if (*is_joined)? {
                    continue;
                }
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
                let mut word_width = 0.0;
                let mut part_start = word.start;
                while part_start < word.end {
                    let (font_id, font_end) = fonts_of_words.font_at(part_start)?;
                    let emoji_end = emoji_end(&mut next_emoji, part_start, &word)?;
                    let part_end = emoji_end.unwrap_or_else(|| {
                        let next = next_emoji.peek().map_or(word.end, |next| next.range.start);
                        font_end.min(word.end).min(next)
                    });
                    let part = &text[part_start..part_end];
                    let words = &mut fonts.entry(font_id).or_default().words;
                    let shaped = match words.get_mut(part) {
                        Some(shaped) => shaped,
                        None => {
                            let has_fallback = emoji_end.is_none() && !self.covers(part, font_id);
                            if has_fallback && part.len() < word.len() {
                                return None;
                            }
                            let glyphs = if emoji_end.is_some() {
                                self.shape_emoji(part, font_id)
                            } else if has_fallback {
                                self.shape_with_fallback(part, font_id)
                            } else {
                                self.shape_simple_word(part, font_id)
                            };
                            words.entry(part.into()).or_insert(SimpleWord {
                                glyphs,
                                has_fallback,
                                is_used: true,
                            })
                        }
                    };
                    shaped.is_used = true;
                    let has_fallback = shaped.has_fallback;
                    if has_fallback && part.len() < word.len() {
                        return None;
                    }
                    let shaped = shaped.glyphs.as_ref()?;
                    if has_fallback
                        && let Some(previous) = previous
                        && self.stays_in_fallback(previous, part, shaped[0].0, font_id)
                    {
                        return None;
                    }
                    previous = match emoji_end {
                        Some(_) => Some(PreviousPart::Emoji),
                        None => shaped
                            .last()
                            .map(|(font_id, _)| PreviousPart::Text(*font_id)),
                    };
                    for (font_id, shaped) in shaped {
                        if let Some(previous) = font_of_run.replace(*font_id)
                            && previous != *font_id
                        {
                            runs.push(shaped_run(previous, glyphs));
                        }
                        glyphs.extend(shaped.iter().map(|glyph| {
                            let shaped = glyph.at(x, part_start, size);
                            let advance = size * glyph.x_advance;
                            x += advance;
                            word_width += advance;
                            shaped
                        }));
                    }
                    part_start += part.len();
                }
                // cosmic-text adds up the widths of words, which rounds differently from `x`.
                line_width += word_width;
            }
            start = end;
        }
        runs.push(shaped_run(font_of_run?, glyphs));
        Some(LineLayout {
            font_size,
            width: line_width.into(),
            ascent: ascent.into(),
            descent: descent.into(),
            runs,
            len: text.len(),
        })
    }

    /// Whether a word of text in `font_id` is drawn in another font than `fallback` after
    /// `previous`: a character that several fallback fonts of the text have stays in the font of
    /// the one before it.
    pub(super) fn stays_in_fallback(
        &self,
        previous: PreviousPart,
        word: &str,
        fallback: FontId,
        font_id: FontId,
    ) -> bool {
        let fallbacks = &self.loaded_font(font_id).user_fallback_chain;
        if fallbacks.len() < 2 {
            return false;
        }
        match previous {
            PreviousPart::Emoji => true,
            PreviousPart::Text(previous) => {
                let is_previous =
                    |font: &UserFallbackCandidate| font.loaded_font_id.load(Relaxed) == previous.0;
                let covers = |ch| charmap_covers(&self.loaded_fonts, previous, ch);
                previous != fallback
                    && fallbacks.iter().any(is_previous)
                    && word.chars().next().is_some_and(covers)
            }
        }
    }

    /// Whether a font draws two punctuation characters differently next to each other. cosmic-text
    /// keeps them in one word then.
    pub(super) fn joins_punctuation(&mut self, pair: [char; 2], font_id: FontId) -> Option<bool> {
        let shaped = self.shape_simple_word(&String::from_iter(pair), font_id)?;
        let (_, glyphs) = shaped.first()?;
        let charmap = self.loaded_font(font_id).font.as_swash().charmap();
        let has_own_glyphs = || {
            let own = pair.map(|ch| GlyphId(charmap.map(ch).into()));
            glyphs.iter().map(|glyph| glyph.id).eq(own)
        };
        Some(glyphs.len() < pair.len() || (glyphs.len() == pair.len() && !has_own_glyphs()))
    }

    /// Shapes a word or a part of it in its own font.
    fn shape_simple_word(&mut self, word: &str, font_id: FontId) -> Option<FontGlyphs> {
        let properties = self.font_match_properties(font_id)?;
        let attrs = properties.attributes(font_id, &properties.primary_family_name);
        self.shape_in_font(word, font_id, &attrs)
    }

    /// Shapes emoji of text in `font_id`, in the font that draws them in color.
    fn shape_emoji(&mut self, emoji: &str, font_id: FontId) -> Option<FontGlyphs> {
        let properties = self.font_match_properties(font_id)?;
        let mut emoji_font = None;
        for grapheme in emoji.graphemes(true) {
            let font = self.emoji_fallback(font_id, &properties, grapheme.chars().next()?)?;
            if *emoji_font.get_or_insert_with(|| font.clone()) != font {
                return None;
            }
        }
        let (emoji_font_id, family) = emoji_font?;
        if family == properties.primary_family_name {
            // cosmic-text could shape the emoji together with the text around them.
            return None;
        }
        let attrs = self.fallback_attributes(&properties, emoji_font_id, &family);
        self.shape_in_font(emoji, emoji_font_id, &attrs)
    }

    /// Shapes a word that `attrs` select a font for. Returns `None` if that needs more than this
    /// font, or if `layout_line_no_separators` changes the order or the height of the glyphs.
    fn shape_in_font(
        &mut self,
        word: &str,
        font_id: FontId,
        attrs: &Attrs<'_>,
    ) -> Option<FontGlyphs> {
        if !self.covers(word, font_id) {
            return None;
        }
        let shaped = self.shape_with_attributes(word, &AttrsList::new(attrs), Level::ltr());
        let LoadedFont {
            font,
            face_info,
            weight,
            weight_axis,
            ..
        } = self.loaded_font(font_id);
        let is_simple = !shaped.glyphs.is_empty()
            && shaped.glyphs.iter().all(|glyph| {
                glyph.glyph_id != 0
                    && glyph.font_id == font.id()
                    && (weight_axis.is_none() || glyph.font_weight == *weight)
                    && glyph.y_advance == 0.0
            })
            && has_marks_after_letters(&shaped.glyphs);
        is_simple.then(|| {
            let glyphs = shaped.glyphs.iter();
            let glyphs = glyphs.map(|glyph| SimpleGlyph::new(glyph, face_info));
            [(font_id, glyphs.collect())].into()
        })
    }

    /// Shapes a word without looking for fallbacks other than those of cosmic-text.
    pub(super) fn shape_with_attributes(
        &mut self,
        word: &str,
        attrs_list: &AttrsList,
        level: Level,
    ) -> ShapeWord {
        // Keep the word out of the cache of cosmic-text, since it gets cached here.
        let shared_words = mem::take(&mut self.font_system.shape_run_cache);
        let shaped = ShapeWord::new(
            &mut self.font_system,
            word,
            attrs_list,
            0..word.len(),
            level,
            false,
            Shaping::Advanced,
        );
        self.font_system.shape_run_cache = shared_words;
        shaped
    }

    pub(super) fn covers(&self, word: &str, font_id: FontId) -> bool {
        // U+FE0F only asks for an emoji, so a font can lack it.
        word.chars()
            .all(|ch| ch == '\u{fe0f}' || charmap_covers(&self.loaded_fonts, font_id, ch))
    }

    /// Shapes a word that the font of its text can't draw, as `layout_line_no_separators` does.
    fn shape_with_fallback(&mut self, word: &str, font_id: FontId) -> Option<FontGlyphs> {
        let promoted_faces = self.promoted_system_faces.len();
        // Keep the word out of the cache of cosmic-text, since it gets cached here.
        let shared_words = mem::take(&mut self.font_system.shape_run_cache);
        let shaped_text_len = self.shaped_text_len;
        let len = word.len();
        let line = self.shape_line(word, &[FontRun { len, font_id }], true);
        if self.promoted_system_faces.len() == promoted_faces {
            self.font_system.shape_run_cache = shared_words;
        }
        self.shaped_text_len = shaped_text_len;
        let glyphs = only_word(&line)
            .filter(|word| has_marks_after_letters(&word.glyphs))
            .and_then(|word| self.glyphs_by_font(&word.glyphs));
        self.scratch_line = Some(line);
        glyphs
    }

    /// Returns `None` if a character of the word has no glyph.
    pub(super) fn glyphs_by_font(&mut self, glyphs: &[ShapeGlyph]) -> Option<FontGlyphs> {
        let is_simple = |glyph: &ShapeGlyph| glyph.glyph_id != 0 && glyph.y_advance == 0.0;
        if glyphs.is_empty() || !glyphs.iter().all(is_simple) {
            return None;
        }
        let mut fonts = Vec::new();
        let same_font = |a: &ShapeGlyph, b: &ShapeGlyph| {
            (a.metadata, a.font_id, a.font_weight) == (b.metadata, b.font_id, b.font_weight)
        };
        for glyphs in glyphs.chunk_by(same_font) {
            let font_id =
                self.font_of_glyph(glyphs[0].metadata, glyphs[0].font_id, glyphs[0].font_weight)?;
            let face_info = &self.loaded_font(font_id).face_info;
            let glyphs = glyphs
                .iter()
                .map(|glyph| SimpleGlyph::new(glyph, face_info));
            fonts.push((font_id, glyphs.collect()));
        }
        Some(fonts.into())
    }
}

fn only_word(line: &ShapeLine) -> Option<&ShapeWord> {
    let [span] = &*line.spans else { return None };
    let [word] = &*span.words else { return None };
    Some(word)
}

/// Whether the glyphs of each cluster that take up space come first.
/// `layout_line_no_separators` changes the order of others.
fn has_marks_after_letters(glyphs: &[ShapeGlyph]) -> bool {
    glyphs.is_sorted_by(|a, b| a.start != b.start || a.x_advance != 0.0 || b.x_advance == 0.0)
}

/// Finds the fonts of text at increasing offsets.
#[derive(Clone)]
pub(super) struct FontsOfText<'a> {
    next_runs: Peekable<slice::Iter<'a, FontRun>>,
    font_id: Option<FontId>,
    end: usize,
}

impl<'a> FontsOfText<'a> {
    pub(super) fn new(font_runs: &'a [FontRun]) -> Self {
        Self {
            next_runs: font_runs.iter().peekable(),
            font_id: None,
            end: 0,
        }
    }

    /// The font at `offset`, and the end of the text around it in the same font.
    pub(super) fn font_at(&mut self, offset: usize) -> Option<(FontId, usize)> {
        while let Some(run) = self
            .next_runs
            .next_if(|run| self.end <= offset || run.len == 0 || self.font_id == Some(run.font_id))
        {
            if run.len > 0 {
                self.font_id = Some(run.font_id);
                self.end += run.len;
            }
        }
        self.font_id.map(|font_id| (font_id, self.end))
    }
}

/// Finds the emoji of a line. Returns whether the rest of it is simple text.
fn find_emoji(text: &str, font_runs: &[FontRun], emoji: &mut Vec<Emoji>) -> bool {
    if text.bytes().all(|byte| matches!(byte, b' '..=b'~')) || text.chars().all(is_simple) {
        return true;
    }
    let mut run_start = 0;
    for run in font_runs {
        let run_end = run_start + run.len;
        let mut start = run_start;
        while let Some(offset) = text[start..run_end].find(|ch| !is_simple(ch)) {
            // The character before can belong to an emoji, as the digit of "1\u{fe0f}\u{20e3}" does.
            let first = start + offset;
            let before = text[start..first].chars().next_back();
            start = first - before.map_or(0, char::len_utf8);
            for grapheme in text[start..run_end].graphemes(true) {
                let end = start + grapheme.len();
                if has_emoji_presentation(grapheme) && grapheme.chars().all(can_be_in_emoji) {
                    emoji.push(Emoji {
                        range: start..end,
                        starts_run: start == run_start,
                        ends_run: end == run_end,
                    });
                } else if !grapheme.chars().all(is_simple) {
                    return false;
                } else if start > first {
                    break;
                }
                start = end;
            }
        }
        run_start = run_end;
    }
    true
}

/// The end of the emoji at `start` that cosmic-text shapes together, if there is one at `start`.
/// Returns `None` if it doesn't shape them apart from the rest of the word.
fn emoji_end(
    next_emoji: &mut Peekable<slice::Iter<'_, Emoji>>,
    start: usize,
    word: &Range<usize>,
) -> Option<Option<usize>> {
    let mut end = start;
    while let Some(emoji) = next_emoji.next_if(|emoji| emoji.range.start == end && end < word.end) {
        // The text in the next font can be drawn in the font of the emoji too.
        if emoji.range.end > word.end
            || (emoji.starts_run && end > word.start)
            || (emoji.ends_run && emoji.range.end < word.end)
        {
            return None;
        }
        end = emoji.range.end;
    }
    Some((end > start).then_some(end))
}

/// Moves the glyphs into a run without spare capacity, since layouts stay in caches.
fn shaped_run(font_id: FontId, glyphs: &mut Vec<ShapedGlyph>) -> ShapedRun {
    let run = ShapedRun {
        font_id,
        glyphs: ShapedGlyphs::from_vec(glyphs.as_slice().to_vec()),
    };
    glyphs.clear();
    run
}

/// The ASCII punctuation before and after `offset`, if there is some on both sides.
pub(super) fn punctuation_around(text: &str, offset: usize) -> Option<[char; 2]> {
    let around = text.as_bytes().get(offset.checked_sub(1)?..=offset)?;
    around
        .iter()
        .all(u8::is_ascii_punctuation)
        .then(|| [around[0].into(), around[1].into()])
}

/// Whether an emoji with this character is drawn from left to right.
fn can_be_in_emoji(ch: char) -> bool {
    is_simple(ch) || ch.is_emoji_char_or_emoji_component()
}

/// Whether a character is drawn from left to right, is neither an emoji nor part of a cluster,
/// and takes no space other than that of its glyph.
#[inline]
pub(super) fn is_simple(ch: char) -> bool {
    matches!(
        ch,
        ' '..='~'
            | '\u{a0}'..='\u{ac}' // Latin, up to the soft hyphen
            | '\u{ae}'..='\u{2ff}'
            | '\u{370}'..='\u{482}' // Greek and Cyrillic, up to its combining marks
            | '\u{48a}'..='\u{58f}' // Cyrillic and Armenian
            | '\u{1e00}'..='\u{1fff}' // Additional Latin and Greek
            | '\u{2010}'..='\u{2027}' // Punctuation
            | '\u{2030}'..='\u{205e}'
            | '\u{2070}'..='\u{20cf}' // Superscripts, subscripts and currencies
            | '\u{2100}'..='\u{2319}' // Letterlike symbols, arrows and operators
    ) || (ch >= '\u{3000}' && is_simple_east_asian(ch))
}

fn is_simple_east_asian(ch: char) -> bool {
    matches!(
        ch,
        '\u{3000}'..='\u{3029}' // Punctuation, up to its tone marks
            | '\u{3041}'..='\u{3096}' // Hiragana, up to its combining marks
            | '\u{309b}'..='\u{30ff}' // Katakana
            | '\u{3105}'..='\u{312f}' // Bopomofo
            | '\u{3400}'..='\u{4dbf}' // Chinese characters
            | '\u{4e00}'..='\u{9fff}'
            | '\u{ac00}'..='\u{d7a3}' // Korean syllables
            | '\u{f900}'..='\u{faff}' // Compatibility characters
            | '\u{ff01}'..='\u{ff9d}' // Full and half width forms
            | '\u{20000}'..='\u{323af}' // Rare Chinese characters
    )
}

#[cfg(test)]
pub(super) mod tests {
    use std::borrow::Cow;

    use super::*;
    use crate::CosmicTextSystem;
    use gpui::{Font, FontFallbacks, FontFeatures, FontWeight, PlatformTextSystem as _, font, px};
    use unicode_bidi::BidiClass::{BN, CS, EN, ES, ET, L, NSM, ON, WS};

    pub(crate) const PLEX: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
    pub(crate) const PLEX_SEMIBOLD: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf");
    const PLEX_ITALIC: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Italic.ttf");
    /// Joins punctuation, such as `->`.
    pub(crate) const LILEX: &[u8] =
        include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf");
    const FEATURES: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestFeatures.ttf");
    const VARIABLE: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestVariable.ttf");
    const COLOR: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestColor.ttf");
    pub(crate) const EMOJI: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestEmoji.ttf");
    /// Has a glyph for every character.
    pub(crate) const TOFU: &[u8] =
        include_bytes!("../../../gpui_visual_tests/fonts/GpuiVisualTofu.ttf");

    const LINES: [&str; 14] = [
        "a",
        " ",
        "    let layout = system.layout_line(text, px(16.), &[FontRun { font_id, len }]);  ",
        "if (a != b && c->d >= 0 || !e) { return x[1]?.y::<T>(|z| z /= 2); } // => ok <!-- -->",
        "The quick brown fox jumps over the lazy dog - AV To Wa, office affluent fjord.",
        "Съешь ещё этих мягких французских булок, да выпей же чаю: «ёлки-палки» № 5",
        "Ґанок і їжак, Ђорђе, ўсё",
        "naïve café Ångström Łódź ½ × ± 20 °C © ® §",
        "10\u{a0}000 ₽ - 5 % = 9\u{a0}500 €, “quoted” ‘words’… \u{2014} end",
        "wrap-at-hyphens and/or/slashes https://example.com/a?b=c&d=e#f",
        "( spaced ) [ brackets ] \" quotes \" ' apostrophes '",
        "1 → 2 ≠ 3 ≤ ∞ ™",
        "x²+y³=z⁴ H₂O",
        "\u{a0}\u{a0}a \u{a0} b\u{a0}",
    ];

    const EMOJI_LINES: [&str; 13] = [
        "😀",
        "See you at seven, don't be late! 😀",
        "Привет 👋🏽 как дела?😀😀 Уже еду",
        "(😀), 😀! 👩\u{200d}💻: ok",
        "a👋b 😀\u{a0}😀 - 😀",
        "I ❤\u{fe0f} it",
        "🇯🇵🇯🇵 🇯 🇵🇯",
        "1\u{fe0f}\u{20e3}2",
        "21\u{fe0f}\u{20e3}",
        "1\u{fe0f}\u{20e3}2\u{fe0f}1\u{fe0f}\u{20e3}",
        "🏴\u{e0061}\u{e007f}🏴 x🏴\u{e0061}\u{e007f}.",
        "👋 👩💻\u{a0}👋🏽👋",
        "…😀… 5😀5 №😀",
    ];

    pub(crate) fn text_system(fonts: &[&'static [u8]]) -> CosmicTextSystem {
        let text_system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
        let fonts = fonts.iter().map(|font| Cow::Borrowed(*font)).collect();
        text_system.add_fonts(fonts).unwrap();
        text_system
    }

    /// Lays out a line in both ways. Returns whether it is a simple one.
    #[track_caller]
    pub(crate) fn check(
        text_system: &CosmicTextSystem,
        text: &str,
        size: f32,
        runs: &[(&Font, usize)],
    ) -> bool {
        let runs = runs.iter().map(|&(font, len)| FontRun {
            font_id: text_system.font_id(font).unwrap(),
            len,
        });
        let runs = runs.collect::<Vec<_>>();
        let mut state = text_system.0.write();
        let expected = state.layout_line_no_separators(text, px(size), &runs, true);
        // The second time, the words come from the cache.
        let simple = [(); 2].map(|_| state.layout_simple_line(text, px(size), &runs));
        for simple in simple.iter().flatten() {
            assert_eq!(format!("{simple:?}"), format!("{expected:?}"), "{text:?}");
        }
        assert_eq!(simple[0].is_some(), simple[1].is_some(), "{text:?}");
        simple[0].is_some()
    }

    fn with_features(font: Font, features: &[(&str, u32)]) -> Font {
        let features = features
            .iter()
            .map(|&(tag, value)| (tag.parse().unwrap(), value));
        Font {
            features: FontFeatures::new(features),
            ..font
        }
    }

    #[test]
    fn simple_lines_have_the_layout_of_cosmic_text() {
        let text_system = text_system(&[PLEX, PLEX_SEMIBOLD, LILEX]);
        let plex = font("IBM Plex Sans");
        let lilex = font("Lilex");
        let fonts = [
            plex.clone(),
            plex.clone().bold(),
            with_features(plex.clone(), &[("kern", 0), ("liga", 0)]),
            Font {
                fallbacks: Some(FontFallbacks::from_fonts(vec!["Lilex".into()])),
                ..plex
            },
            lilex.clone(),
            with_features(lilex.clone(), &[("calt", 0)]),
            with_features(lilex, &[("zero", 1), ("ss01", 1)]),
        ];
        for font in &fonts {
            for text in LINES {
                for size in [0.0, 0.3, 11.0, 13.7, 14.0, 250.0] {
                    let is_simple = check(&text_system, text, size, &[(font, text.len())]);
                    assert!(is_simple, "{text:?} in {}", font.family);
                }
            }
        }
    }

    #[test]
    fn fonts_with_features_axes_and_colors_have_the_layout_of_cosmic_text() {
        let text_system = text_system(&[FEATURES, VARIABLE, COLOR]);
        let features = font("GpuiTestFeatures");
        let variable = font("GpuiTestVariable");
        let letters = "abcdefghijklmnopqrstuv";
        for (font, text) in [
            (&features, letters),
            (
                &with_features(features.clone(), &[("calt", 0), ("smcp", 1)]),
                letters,
            ),
            (&variable, "mmm"),
            (&variable.clone().bold(), "mmm"),
            (&font("GpuiTestColor"), "AAA"),
        ] {
            let is_simple = check(&text_system, text, 14.0, &[(font, text.len())]);
            assert!(is_simple, "{text:?} in {}", font.family);
        }
    }

    #[test]
    fn punctuation_is_joined_as_in_cosmic_text() {
        let text_system = text_system(&[PLEX, LILEX]);
        let punctuation = || (' '..='~').filter(char::is_ascii_punctuation);
        for font in ["Lilex", "IBM Plex Sans"].map(font) {
            for a in punctuation() {
                for b in punctuation() {
                    let text = format!("x{a}{b}y {a}{b} {a} {b}{a}{b}1{a}{b}ж{a}");
                    let is_simple = check(&text_system, &text, 14.0, &[(&font, text.len())]);
                    assert!(is_simple, "{text}");
                }
            }
        }
        let lilex = text_system.font_id(&font("Lilex")).unwrap();
        let state = text_system.0.read();
        let pairs = &state.simple_words.fonts[&lilex].joined_pairs;
        assert_eq!(pairs[&['-', '>']], Some(true));
        assert_eq!(pairs[&['}', '(']], Some(false));
    }

    #[test]
    fn lines_in_several_fonts_have_the_layout_of_cosmic_text() {
        let text_system = text_system(&[PLEX, PLEX_SEMIBOLD, PLEX_ITALIC, LILEX]);
        let plex = font("IBM Plex Sans");
        let semibold = Font {
            weight: FontWeight::SEMIBOLD,
            ..plex.clone()
        };
        let italic = plex.clone().italic();
        let lilex = font("Lilex");
        let without_kerning = with_features(plex.clone(), &[("kern", 0)]);
        for text in LINES {
            for (at, _) in text.char_indices() {
                for [first, second] in [
                    [&plex, &semibold],
                    [&semibold, &italic],
                    [&italic, &lilex],
                    [&lilex, &plex],
                ] {
                    let runs = [(first, at), (second, text.len() - at)];
                    check(&text_system, text, 14.0, &runs);
                }
                // Neighboring runs in one font are shaped together.
                let runs = [(&plex, at), (&lilex, 0), (&plex, text.len() - at)];
                let whole = check(&text_system, text, 14.0, &[(&plex, text.len())]);
                assert_eq!(check(&text_system, text, 14.0, &runs), whole);
                let runs = [(&plex, at), (&without_kerning, text.len() - at)];
                assert!(at == 0 || !check(&text_system, text, 14.0, &runs));
            }
        }
        // cosmic-text looks for joined punctuation with the features of the first run.
        let without_joining = with_features(plex.clone(), &[("calt", 0)]);
        let runs = [(&without_joining, 1), (&lilex, 3)];
        assert!(!check(&text_system, "a->b", 14.0, &runs));
        let text = "bold and plain";
        assert!(check(
            &text_system,
            text,
            14.0,
            &[(&semibold, 4), (&plex, 10)]
        ));
        assert!(!check(
            &text_system,
            text,
            14.0,
            &[(&semibold, 4), (&plex, 9)]
        ));
    }

    #[test]
    fn lines_with_emoji_have_the_layout_of_cosmic_text() {
        let text_system = text_system(&[PLEX, PLEX_SEMIBOLD, LILEX, EMOJI]);
        let plex = font("IBM Plex Sans");
        let with_fallback = Font {
            fallbacks: Some(FontFallbacks::from_fonts(vec!["GpuiTestEmoji".into()])),
            ..plex.clone()
        };
        let without_joining = with_features(plex.clone(), &[("ccmp", 0), ("kern", 0)]);
        let semibold = Font {
            weight: FontWeight::SEMIBOLD,
            ..plex.clone()
        };
        let emoji = font("GpuiTestEmoji");
        for text in EMOJI_LINES {
            for font in [&plex, &semibold, &with_fallback] {
                for size in [0.3, 13.7, 14.0, 250.0] {
                    let is_simple = check(&text_system, text, size, &[(font, text.len())]);
                    assert!(is_simple, "{text:?}");
                }
            }
            check(&text_system, text, 14.0, &[(&without_joining, text.len())]);
            // Emoji at the ends of runs, and runs that end within an emoji.
            for (at, _) in text.char_indices() {
                for other in [&plex, &semibold, &without_joining, &emoji] {
                    let lens = [at, text.len() - at];
                    check(
                        &text_system,
                        text,
                        14.0,
                        &[(&plex, lens[0]), (other, lens[1])],
                    );
                    check(
                        &text_system,
                        text,
                        14.0,
                        &[(other, lens[0]), (&plex, lens[1])],
                    );
                }
            }
        }
        let text = "bold 😀 plain";
        let runs = [(&semibold, "bold 😀".len()), (&plex, " plain".len())];
        assert!(check(&text_system, text, 14.0, &runs));
    }

    #[test]
    fn lines_in_fallback_fonts_have_the_layout_of_cosmic_text() {
        let text_system = text_system(&[PLEX, PLEX_SEMIBOLD, LILEX, TOFU]);
        let plex = font("IBM Plex Sans");
        let semibold = Font {
            weight: FontWeight::SEMIBOLD,
            ..plex.clone()
        };
        let with_fallback = Font {
            fallbacks: Some(FontFallbacks::from_fonts(vec!["Lilex".into()])),
            ..plex.clone()
        };
        for text in [
            "漢字",
            "明天下午3点在Starbucks见面，记得带“iPhone”充电器！",
            "《中文》…（中文）、「中文」\u{3000}中文 12:30。",
            "すべての人間は、カーソルとﾃｷｽﾄ。",
            "모든 인간은 (자유로우며) 동등하다. OK?",
            "ＡＢＣ１２３％ ㄅㄆㄇ 㐀 豈 \u{20000}",
            // IBM Plex Sans draws it as an "O" with a mark.
            "Ǫ",
            "Ա→Բ",
        ] {
            for font in [&plex, &semibold, &with_fallback] {
                for size in [0.3, 13.7, 14.0, 250.0] {
                    let is_simple = check(&text_system, text, size, &[(font, text.len())]);
                    assert!(is_simple, "{text:?}");
                }
            }
            for (at, _) in text.char_indices() {
                let runs = [(&plex, at), (&semibold, text.len() - at)];
                check(&text_system, text, 14.0, &runs);
                // The words of the first line are cached, also those that end with its first run.
                check(&text_system, &text[at..], 14.0, &[(&plex, text.len() - at)]);
            }
        }
        let text = "中文 text";
        let runs = [(&semibold, "中文".len()), (&plex, " text".len())];
        assert!(check(&text_system, text, 14.0, &runs));
        // The fallback of a character can depend on the rest of its word.
        let text = "中。";
        let runs = [(&semibold, "中".len()), (&plex, "。".len())];
        assert!(!check(&text_system, text, 14.0, &runs));
    }

    /// Both fallback fonts have a wide space. It stays in the font of the text before.
    #[test]
    fn wide_spaces_stay_in_the_fallback_font_of_their_line() {
        let text_system = text_system(&[PLEX, LILEX, TOFU, EMOJI]);
        let fallbacks = ["Lilex", "GpuiVisualTofu"].map(String::from).to_vec();
        let font = Font {
            fallbacks: Some(FontFallbacks::from_fonts(fallbacks)),
            ..font("IBM Plex Sans")
        };
        for (text, is_simple) in [
            ("\u{3000}中文", true),
            ("中文 \u{3000}", true),
            ("中文\u{3000}", false),
            ("😀\u{3000}", false),
        ] {
            let runs = [(&font, text.len())];
            assert_eq!(
                check(&text_system, text, 14.0, &runs),
                is_simple,
                "{text:?}"
            );
        }
    }

    #[test]
    fn new_fallback_fonts_empty_the_cache_of_words() {
        for (font, text) in [(EMOJI, "word 😀"), (TOFU, "word 中文")] {
            let mut system_db = cosmic_text::fontdb::Database::new();
            system_db.load_font_data(font.to_vec());
            let text_system = CosmicTextSystem::from_locale_and_system_db(
                "en-US".into(),
                system_db,
                "IBM Plex Sans",
            );
            text_system.add_fonts(vec![Cow::Borrowed(PLEX)]).unwrap();
            let font_id = text_system.font_id(&gpui::font("IBM Plex Sans")).unwrap();
            let mut state = text_system.0.write();
            let mut layout = |text: &str| {
                let len = text.len();
                let layout = state.layout_simple_line(text, px(14.0), &[FontRun { len, font_id }]);
                (layout.is_some(), state.simple_words.fonts.len())
            };
            assert_eq!(layout("word"), (true, 1));
            assert_eq!(layout(text), (false, 0));
            assert_eq!(layout(text), (true, 1));
        }
    }

    #[test]
    fn other_lines_are_left_to_cosmic_text() {
        let text_system = text_system(&[PLEX, LILEX, EMOJI]);
        let plex = font("IBM Plex Sans");
        for text in [
            "",
            "tab\t",
            "form\u{c}feed",
            "soft\u{ad}hyphen",
            "thin\u{2009}space",
            "a\u{200b}b",
            "😀\u{fe0e}",
            // A line can break within these.
            " \u{fe0f}",
            "😀🏽",
            // cosmic-text looks for joined punctuation in the font of the emoji.
            "!#\u{fe0f}",
            // No font has these.
            "🎄",
            "\u{5d0}\u{5d1}",
            "漢字",
            "Ա",
        ] {
            let is_simple = check(&text_system, text, 14.0, &[(&plex, text.len())]);
            assert!(!is_simple, "{text:?}");
        }
    }

    #[test]
    fn words_leave_the_cache_when_unused_or_when_fonts_change() {
        let text_system = text_system(&[PLEX]);
        let plex = font("IBM Plex Sans");
        let layout = |text: &str| assert!(check(&text_system, text, 14.0, &[(&plex, text.len())]));
        let font_id = text_system.font_id(&plex).unwrap();
        let is_cached = |word: &str| {
            let state = text_system.0.read();
            let words = state.simple_words.fonts.get(&font_id);
            words.is_some_and(|font| font.words.contains_key(word))
        };
        layout("first");
        assert!(is_cached("first"));
        for line in 0..2_000 {
            layout(&format!("line {line} of the text"));
        }
        assert!(is_cached("text"));
        assert!(!is_cached("first"));
        layout(&"word ".repeat(super::super::SHAPED_TEXT_BEFORE_TRIM));
        assert!(!is_cached("word"));
        layout("kept dropped");
        text_system.0.write().simple_words.trim();
        layout("kept");
        text_system.0.write().simple_words.trim();
        assert!(is_cached("kept"));
        assert!(!is_cached("dropped"));
        text_system.add_fonts(vec![Cow::Borrowed(LILEX)]).unwrap();
        assert!(!is_cached("kept"));
    }

    #[test]
    fn simple_characters_need_no_rules_of_their_own() {
        for ch in ('\0'..=char::MAX).filter(|&ch| is_simple(ch)) {
            let class = unicode_bidi::bidi_class(ch);
            assert!(
                matches!(class, CS | EN | ES | ET | L | ON | WS),
                "{ch:?} {class:?}"
            );
            assert!(!gpui::starts_or_requests_emoji(ch), "{ch:?}");
            assert!(!super::super::has_complex_script(
                ch.encode_utf8(&mut [0; 4])
            ));
            let clusters = format!("{ch}a{ch}{ch}").graphemes(true).count();
            assert_eq!(clusters, 4, "{ch:?}");
        }
        for ch in ('\0'..=char::MAX).filter(|&ch| can_be_in_emoji(ch)) {
            let class = unicode_bidi::bidi_class(ch);
            assert!(
                matches!(class, BN | CS | EN | ES | ET | L | NSM | ON | WS),
                "{ch:?} {class:?}"
            );
            assert!(!super::super::has_complex_script(
                ch.encode_utf8(&mut [0; 4])
            ));
        }
    }
}
