//! Lays out lines of simple text without a DirectWrite text layout.
//!
//! A text layout takes 4 to 40 µs for a line. Two things make it unnecessary:
//!
//! - Many fonts have no rules for most of their characters. DirectWrite can tell that a text has
//!   only such characters, and then each character has one glyph with the advance of that glyph.
//! - Other words, such as those with kerning, are shaped once and kept. This needs a font that
//!   shapes a word the same in any line, see [`keeps_words_apart`].
//!
//! The glyphs and their positions are the same to the bit as in a text layout of the whole line.

use std::{hash::BuildHasher as _, mem, ops::Range};

use anyhow::Result;
use gpui::{
    FontId, FontRun, GlyphId, LineLayout, Pixels, ShapedGlyph, ShapedGlyphs, ShapedRun, point, px,
};
use gpui_util::{
    ResultExt as _,
    collections::{FxBuildHasher, FxHashMap},
};
use smallvec::SmallVec;
use windows::core::{BOOL, PCWSTR};

use super::{DirectWriteComponents, DirectWriteState, word_rules::keeps_words_apart};

/// How much text is laid out before words that no line had since the last trim leave the cache.
const TEXT_BEFORE_TRIM: usize = 32 * 1024;

/// What is known about the fonts of simple lines.
#[derive(Default)]
pub(super) struct SimpleLines {
    fonts: FxHashMap<FontId, SimpleFont>,
    /// How much text was laid out since the last trim.
    text_len: usize,
    buffers: Buffers,
}

/// Kept to reuse the allocations.
#[derive(Default)]
struct Buffers {
    /// The glyphs of the line.
    glyphs: Vec<ShapedGlyph>,
    /// The glyphs of a text that wasn't in the cache.
    drawn_glyphs: Vec<DrawnGlyph>,
    new_words: NewWords,
    text: Vec<u16>,
    glyph_ids: Vec<u16>,
    advances: Vec<i32>,
}

#[derive(Default)]
struct NewWords {
    /// The words that a line needs and the cache lacks.
    text: String,
    /// The starts of those of them in the line that an earlier line had too.
    repeated: Vec<usize>,
}

struct SimpleFont {
    units_per_em: f32,
    /// Whether a text without rules has the same glyphs in a text layout with this font.
    has_plain_text: bool,
    /// `None` if the font can shape a word in another way next to another word.
    words: Option<FontWords>,
}

#[derive(Default)]
struct FontWords {
    space: Option<WordGlyph>,
    /// Words by the script that their first characters take from the text around them.
    words: [FxHashMap<Box<str>, Word>; 1 + Script::COUNT],
    seen: SeenWords,
}

struct Word {
    /// `None` if the font can't draw the word by itself.
    glyphs: Option<SmallVec<[WordGlyph; 6]>>,
    is_used: bool,
}

/// A glyph of a word, with lengths in font units.
#[derive(Clone, Copy)]
struct WordGlyph {
    id: GlyphId,
    /// The byte offset in the word.
    start: usize,
    advance: f32,
    advance_offset: f32,
    ascender_offset: f32,
}

/// A glyph as DirectWrite draws it, with lengths in pixels.
pub(super) struct DrawnGlyph {
    pub(super) font_id: FontId,
    pub(super) id: GlyphId,
    pub(super) index: usize,
    pub(super) is_emoji: bool,
    pub(super) advance: f32,
    pub(super) advance_offset: f32,
    pub(super) ascender_offset: f32,
}

/// Remembers which words came up, by a bit for the hash of each. Most words of a text come up only
/// once, and keeping their glyphs would take longer than it saves.
struct SeenWords(Box<[u64; 1024]>);

impl Default for SeenWords {
    fn default() -> Self {
        Self(Box::new([0; 1024]))
    }
}

impl SeenWords {
    /// Returns whether the word came up before.
    fn replace(&mut self, word: &str) -> bool {
        let hash = FxBuildHasher.hash_one(word);
        let bit = 1 << (hash % 64);
        let bits = &mut self.0[(hash >> 6) as usize % self.0.len()];
        let is_seen = *bits & bit != 0;
        *bits |= bit;
        is_seen
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Latin,
    Greek,
    Cyrillic,
}

impl Script {
    const COUNT: usize = 3;

    /// Text that gives this script to the characters after it.
    fn sample(self) -> &'static str {
        match self {
            Self::Latin => "a ",
            Self::Greek => "\u{3b1} ",
            Self::Cyrillic => "\u{430} ",
        }
    }
}

enum CharacterKind {
    Letter(Script),
    /// Takes the script of the text before it, or after it at the start of a line.
    Common,
}

/// Whether DirectWrite can lay out a line of simple text in several runs, one for each script and
/// one for the spaces at the end. Returns `None` if the text isn't simple.
fn may_have_several_runs(text: &str) -> Option<bool> {
    let mut first = None;
    let mut has_several_scripts = false;
    for character in text.chars() {
        if let CharacterKind::Letter(script) = CharacterKind::of(character)? {
            has_several_scripts |= *first.get_or_insert(script) != script;
        }
    }
    Some(has_several_scripts || text.ends_with([' ', '\u{A0}']))
}

fn script_of(character: char) -> Option<Script> {
    match CharacterKind::of(character) {
        Some(CharacterKind::Letter(script)) => Some(script),
        _ => None,
    }
}

impl CharacterKind {
    /// Returns `None` for characters that are not simple: those of other scripts, marks, emoji and
    /// what isn't drawn.
    fn of(character: char) -> Option<Self> {
        Some(match character {
            'a'..='z'
            | 'A'..='Z'
            | '\u{C0}'..='\u{D6}'
            | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{24F}' => Self::Letter(Script::Latin),
            '\u{400}'..='\u{481}' | '\u{48A}'..='\u{52F}' => Self::Letter(Script::Cyrillic),
            '\u{386}'
            | '\u{388}'..='\u{38A}'
            | '\u{38C}'
            | '\u{38E}'..='\u{3A1}'
            | '\u{3A3}'..='\u{3CE}' => Self::Letter(Script::Greek),
            ' '..='~'
            | '\u{A0}'..='\u{A8}'
            | '\u{AB}'
            | '\u{AC}'
            | '\u{B0}'..='\u{B4}'
            | '\u{B6}'..='\u{B9}'
            | '\u{BB}'..='\u{BF}'
            | '\u{D7}'
            | '\u{F7}'
            | '\u{2010}'..='\u{2015}'
            | '\u{2018}'..='\u{201E}'
            | '\u{2020}'..='\u{2022}'
            | '\u{2026}'
            | '\u{2030}'
            | '\u{2039}'
            | '\u{203A}'
            | '\u{20AC}'
            | '\u{20B4}'
            | '\u{20BD}'
            | '\u{2116}'
            | '\u{2190}'..='\u{2193}'
            | '\u{2212}'
            | '\u{221E}'
            | '\u{2248}'
            | '\u{2260}'
            | '\u{2264}'
            | '\u{2265}' => Self::Common,
            _ => return None,
        })
    }
}

/// The words and spaces of a simple line.
struct WordsOfText<'a> {
    text: &'a str,
    start: usize,
    script: Option<Script>,
}

enum TextPart {
    Space,
    Word {
        range: Range<usize>,
        /// The script that the characters before the first letter take from the text around.
        script: Option<Script>,
    },
}

impl<'a> WordsOfText<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            start: 0,
            script: text.chars().find_map(script_of),
        }
    }
}

impl Iterator for WordsOfText<'_> {
    type Item = TextPart;

    fn next(&mut self) -> Option<TextPart> {
        let rest = self
            .text
            .get(self.start..)
            .filter(|rest| !rest.is_empty())?;
        let len = rest
            .bytes()
            .position(|byte| byte == b' ')
            .unwrap_or(rest.len());
        if len == 0 {
            self.start += 1;
            return Some(TextPart::Space);
        }
        let range = self.start..self.start + len;
        self.start = range.end;
        let word = &rest[..len];
        let starts_with_letter = word.chars().next().and_then(script_of).is_some();
        let script = self.script.filter(|_| !starts_with_letter);
        if let Some(last) = word.chars().rev().find_map(script_of) {
            self.script = Some(last);
        }
        Some(TextPart::Word { range, script })
    }
}

enum Assembled {
    Line(Extent),
    /// The cache lacks some words, or the space.
    Needs(NeededGlyphs),
    /// The font can't draw one of the words by itself.
    Impossible,
}

enum Placed {
    /// The line has all of its glyphs.
    Glyphs(Extent),
    /// The line needed a text layout, which is its result.
    Line(LineLayout),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NeededGlyphs {
    /// Those of the new words, which are all added to the cache.
    NewWords,
    /// Those of the whole line. Its space and the words that came up before are added to the
    /// cache.
    Line,
}

/// The size of a line, which grows with each glyph.
#[derive(Clone, Copy, Default)]
struct Extent {
    x: f32,
    /// The sum of all lengths in font units.
    units: f32,
}

impl DirectWriteState {
    /// Lays out a line of simple text with the same result as `layout_line_without_separators`,
    /// except that DirectWrite can split the glyphs of a line into several runs of the same font.
    /// Returns `None` for lines that need a text layout.
    pub(super) fn layout_simple_line(
        &mut self,
        components: &DirectWriteComponents,
        text: &str,
        font_size: Pixels,
        font_runs: &[FontRun],
        tab_interval: Option<Pixels>,
    ) -> Result<Option<LineLayout>> {
        let &[run] = font_runs else {
            return Ok(None);
        };
        if text.is_empty() || run.len != text.len() || text.len() > TEXT_BEFORE_TRIM {
            return Ok(None);
        }
        let Some(may_have_several_runs) = may_have_several_runs(text) else {
            return Ok(None);
        };
        let mut lines = mem::take(&mut self.simple_lines);
        let SimpleLines { fonts, buffers, .. } = &mut lines;
        let font = fonts
            .entry(run.font_id)
            .or_insert_with(|| self.simple_font(run.font_id));
        let scale = font_size.as_f32() / font.units_per_em;
        // DirectWrite adds up the advances of each run by itself. Here they are added up for the
        // whole line, which has the same result as long as nothing gets rounded.
        let max_units = if may_have_several_runs {
            max_exact_factor(scale)
        } else {
            f32::INFINITY
        };
        let placed = if max_units < font.units_per_em {
            Ok(None)
        } else {
            self.place_simple_glyphs(
                components,
                text,
                font_size,
                run.font_id,
                tab_interval,
                font,
                buffers,
            )
        };
        let layout = placed.map(|placed| {
            let extent = match placed? {
                Placed::Glyphs(extent) if extent.units <= max_units => extent,
                Placed::Glyphs(_) => return None,
                Placed::Line(layout) => return Some(layout),
            };
            let metrics = self.font_metrics(run.font_id);
            let scale = font_size / metrics.units_per_em as f32;
            // Layouts stay in caches, so they get no spare capacity.
            let glyphs = ShapedGlyphs::from_vec(buffers.glyphs.as_slice().to_vec());
            Some(LineLayout {
                font_size,
                width: px(extent.x.max(0.0)),
                ascent: Pixels::ZERO.max(scale * (metrics.ascent + metrics.line_gap)),
                descent: Pixels::ZERO.max(scale * -metrics.descent),
                runs: vec![ShapedRun {
                    font_id: run.font_id,
                    glyphs,
                }],
                len: text.len(),
            })
        });
        lines.trim(text.len());
        self.simple_lines = lines;
        layout
    }

    /// Puts the glyphs of a simple line into `buffers`. Returns `None` if that isn't possible.
    fn place_simple_glyphs(
        &mut self,
        components: &DirectWriteComponents,
        text: &str,
        font_size: Pixels,
        font_id: FontId,
        tab_interval: Option<Pixels>,
        font: &mut SimpleFont,
        buffers: &mut Buffers,
    ) -> Result<Option<Placed>> {
        let scale = font_size.as_f32() / font.units_per_em;
        let needed = match &mut font.words {
            Some(words) => match words.assemble(text, scale, buffers) {
                Assembled::Line(extent) => return Ok(Some(Placed::Glyphs(extent))),
                Assembled::Needs(needed) => needed,
                Assembled::Impossible => return Ok(None),
            },
            None => NeededGlyphs::Line,
        };

        let new_words = mem::take(&mut buffers.new_words.text);
        let drawn_text = match needed {
            NeededGlyphs::NewWords => new_words.as_str(),
            NeededGlyphs::Line => text,
        };
        let adds_words = font.words.as_ref().is_some_and(|words| {
            needed == NeededGlyphs::NewWords
                || words.space.is_none()
                || !buffers.new_words.repeated.is_empty()
        });
        let is_plain = font.has_plain_text
            && self.draw_plain_text(components, drawn_text, font_id, scale, buffers);
        let mut layout = None;
        if !is_plain && adds_words {
            let mut drawn_glyphs = mem::take(&mut buffers.drawn_glyphs);
            drawn_glyphs.clear();
            self.drawn_glyphs = Some(drawn_glyphs);
            let run = FontRun {
                len: drawn_text.len(),
                font_id,
            };
            let result = self.layout_line_without_separators(
                components,
                drawn_text,
                font_size,
                &[run],
                tab_interval,
            );
            buffers.drawn_glyphs = self.drawn_glyphs.take().unwrap_or_default();
            layout = Some(result?);
        }
        if adds_words && let Some(words) = &mut font.words {
            let starts = match needed {
                NeededGlyphs::NewWords => None,
                NeededGlyphs::Line => Some(buffers.new_words.repeated.as_slice()),
            };
            if !words.add(drawn_text, starts, scale, font_id, &buffers.drawn_glyphs) {
                font.words = None;
            }
        }
        buffers.new_words.text = new_words;

        Ok(match (needed, &mut font.words) {
            (NeededGlyphs::NewWords, Some(words)) => match words.assemble(text, scale, buffers) {
                Assembled::Line(extent) => Some(Placed::Glyphs(extent)),
                _ => None,
            },
            (NeededGlyphs::Line, _) if is_plain => {
                let mut extent = Extent::default();
                buffers.glyphs.clear();
                for glyph in &buffers.drawn_glyphs {
                    let glyph = WordGlyph::new(glyph, 0, scale);
                    let Some(glyph) = glyph else { return Ok(None) };
                    buffers.glyphs.push(glyph.place(&mut extent, 0, scale));
                }
                Some(Placed::Glyphs(extent))
            }
            (NeededGlyphs::Line, _) => layout.map(Placed::Line),
            (NeededGlyphs::NewWords, None) => None,
        })
    }

    /// Puts the glyphs of a text into `buffers` if the font has no rules for its characters.
    fn draw_plain_text(
        &self,
        components: &DirectWriteComponents,
        text: &str,
        font_id: FontId,
        scale: f32,
        buffers: &mut Buffers,
    ) -> bool {
        let Buffers {
            drawn_glyphs,
            text: text_wide,
            glyph_ids,
            advances,
            ..
        } = buffers;
        let font = &self.fonts[font_id.0];
        text_wide.clear();
        text_wide.extend(text.encode_utf16());
        glyph_ids.clear();
        glyph_ids.resize(text_wide.len(), 0);
        advances.clear();
        advances.resize(text_wide.len(), 0);
        let len = text_wide.len() as u32;
        let mut is_plain = BOOL(0);
        let mut plain_len = 0;
        // SAFETY: All buffers have `len` elements and outlive the calls.
        let result = unsafe {
            components.text_analyzer.GetTextComplexity(
                PCWSTR(text_wide.as_ptr()),
                len,
                &font.font_face,
                &mut is_plain,
                &mut plain_len,
                Some(glyph_ids.as_mut_ptr()),
            )
        };
        if result.log_err().is_none()
            || !is_plain.as_bool()
            || plain_len != len
            || glyph_ids.contains(&0)
        {
            return false;
        }
        // SAFETY: As above.
        let result = unsafe {
            font.font_face.GetDesignGlyphAdvances(
                len,
                glyph_ids.as_ptr(),
                advances.as_mut_ptr(),
                false,
            )
        };
        if result.log_err().is_none() {
            return false;
        }
        drawn_glyphs.clear();
        // Each simple character is one UTF-16 unit.
        drawn_glyphs.extend(text.char_indices().zip(glyph_ids).zip(advances).map(
            |(((index, _), id), advance)| {
                let id = GlyphId((*id).into());
                DrawnGlyph {
                    font_id,
                    id,
                    index,
                    is_emoji: font.face_info.is_color_glyph(id),
                    advance: *advance as f32 * scale,
                    advance_offset: 0.0,
                    ascender_offset: 0.0,
                }
            },
        ));
        true
    }

    fn simple_font(&mut self, font_id: FontId) -> SimpleFont {
        let keeps_words_apart = self
            .glyph_for_char(font_id, ' ')
            .is_some_and(|space| keeps_words_apart(&self.fonts[font_id.0].font_face, space));
        SimpleFont {
            units_per_em: self.font_metrics(font_id).units_per_em as f32,
            has_plain_text: self.simple_text_needs_no_typography(font_id),
            words: keeps_words_apart.then(FontWords::default),
        }
    }
}

impl SimpleLines {
    fn trim(&mut self, text_len: usize) {
        self.text_len += text_len;
        if self.text_len <= TEXT_BEFORE_TRIM {
            return;
        }
        self.text_len = 0;
        for font in self.fonts.values_mut() {
            if let Some(FontWords { words, seen, .. }) = &mut font.words {
                *seen = SeenWords::default();
                for words in words {
                    words.retain(|_, word| mem::take(&mut word.is_used));
                }
            }
        }
    }
}

impl FontWords {
    /// Puts the glyphs of a line into `buffers`, or the words that the cache lacks.
    fn assemble(&mut self, text: &str, scale: f32, buffers: &mut Buffers) -> Assembled {
        let Buffers {
            glyphs, new_words, ..
        } = buffers;
        glyphs.clear();
        new_words.text.clear();
        new_words.repeated.clear();
        let mut new_words_script = None;
        let mut extent = Extent::default();
        let mut index = 0;
        for part in WordsOfText::new(text) {
            let (range, script) = match part {
                TextPart::Space => {
                    let Some(space) = &self.space else {
                        return Assembled::Needs(NeededGlyphs::Line);
                    };
                    glyphs.push(space.place(&mut extent, index, scale));
                    index += 1;
                    continue;
                }
                TextPart::Word { range, script } => (range, script),
            };
            index = range.end;
            let word = &text[range.clone()];
            match self.words[words_index(script)].get_mut(word) {
                Some(word) => {
                    word.is_used = true;
                    let Some(word) = &word.glyphs else {
                        return Assembled::Impossible;
                    };
                    glyphs.extend(
                        word.iter()
                            .map(|glyph| glyph.place(&mut extent, range.start, scale)),
                    );
                }
                None => {
                    if let Some(script) = script
                        && new_words_script != Some(script)
                    {
                        new_words.text.push_str(script.sample());
                        new_words_script = Some(script);
                    }
                    new_words.text.push_str(word);
                    new_words.text.push(' ');
                    if self.seen.replace(word) {
                        new_words.repeated.push(range.start);
                    }
                    new_words_script = word.chars().rev().find_map(script_of).or(new_words_script);
                }
            }
        }
        if new_words.text.is_empty() {
            Assembled::Line(extent)
        } else if new_words.text.len() * 2 > text.len() {
            Assembled::Needs(NeededGlyphs::Line)
        } else {
            Assembled::Needs(NeededGlyphs::NewWords)
        }
    }

    /// Adds the words of a text that DirectWrite drew, or only those that start at `starts`.
    /// Returns `false` if their glyphs can't be kept in font units.
    fn add(
        &mut self,
        text: &str,
        starts: Option<&[usize]>,
        scale: f32,
        font_id: FontId,
        drawn: &[DrawnGlyph],
    ) -> bool {
        let mut drawn = drawn.iter().peekable();
        let mut starts = starts.map(|starts| starts.iter().copied().peekable());
        let mut index = 0;
        for part in WordsOfText::new(text) {
            let (range, script) = match part {
                TextPart::Space => (index..index + 1, None),
                TextPart::Word { ref range, script } => (range.clone(), script),
            };
            index = range.end;
            let is_wanted = match (&part, &mut starts) {
                (TextPart::Space, _) => self.space.is_none(),
                (TextPart::Word { .. }, Some(starts)) => starts.next_if_eq(&range.start).is_some(),
                (TextPart::Word { .. }, None) => true,
            };
            let mut glyphs = SmallVec::new();
            let mut has_all = true;
            while let Some(glyph) = drawn.next_if(|glyph| glyph.index < range.end) {
                if !is_wanted || !has_all {
                    continue;
                }
                if glyph.font_id != font_id || glyph.id.0 == 0 || glyph.is_emoji {
                    has_all = false;
                    continue;
                }
                match WordGlyph::new(glyph, range.start, scale) {
                    Some(glyph) => glyphs.push(glyph),
                    None => return false,
                }
            }
            if !is_wanted {
                continue;
            }
            has_all &= !glyphs.is_empty();
            match part {
                TextPart::Space => match glyphs.as_slice() {
                    &[space] if has_all => self.space = Some(space),
                    _ => return false,
                },
                TextPart::Word { .. } => {
                    self.words[words_index(script)]
                        .entry(text[range].into())
                        .or_insert(Word {
                            glyphs: has_all.then_some(glyphs),
                            is_used: true,
                        });
                }
            }
        }
        true
    }
}

impl WordGlyph {
    fn new(glyph: &DrawnGlyph, word_start: usize, scale: f32) -> Option<Self> {
        // DirectWrite scales all lengths from font units, so nothing gets lost here.
        let to_units = |length: f32| {
            let units = (length / scale).round();
            (units * scale == length).then_some(units)
        };
        Some(Self {
            id: glyph.id,
            start: glyph.index.checked_sub(word_start)?,
            advance: to_units(glyph.advance)?,
            advance_offset: to_units(glyph.advance_offset)?,
            ascender_offset: to_units(glyph.ascender_offset)?,
        })
    }

    /// Places the glyph at the end of a line.
    fn place(&self, line: &mut Extent, word_start: usize, scale: f32) -> ShapedGlyph {
        let position = point(
            px(line.x + self.advance_offset * scale),
            px(-(self.ascender_offset * scale)),
        );
        line.x += self.advance * scale;
        line.units += self.advance.abs() + self.advance_offset.abs();
        ShapedGlyph {
            id: self.id,
            position,
            index: word_start + self.start,
            is_emoji: false,
        }
    }
}

/// The largest whole number up to which all products with `factor` and their sums are exact.
fn max_exact_factor(factor: f32) -> f32 {
    let mantissa = factor.to_bits() | 1 << (f32::MANTISSA_DIGITS - 1);
    (1u32 << mantissa.trailing_zeros().min(f32::MANTISSA_DIGITS - 1)) as f32
}

fn words_index(script: Option<Script>) -> usize {
    script.map_or(0, |script| 1 + script as usize)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use anyhow::{Context as _, Result};
    use gpui::{
        Font, FontFeatures, FontId, FontRun, GlyphId, LineLayout, Pixels, PlatformTextSystem as _,
        Point, font, px,
    };
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng, seq::IndexedRandom as _};

    use super::{CharacterKind, FontWords, TEXT_BEFORE_TRIM, max_exact_factor};
    use crate::direct_write::DirectWriteTextSystem;

    fn text_system() -> Result<DirectWriteTextSystem> {
        let system = DirectWriteTextSystem::new()?;
        system.add_fonts(vec![
            Cow::Borrowed(include_bytes!(
                "../../../../assets/fonts/lilex/Lilex-Regular.ttf"
            )),
            Cow::Borrowed(include_bytes!(
                "../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
            )),
            Cow::Borrowed(include_bytes!(
                "../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBoldItalic.ttf"
            )),
        ])?;
        Ok(system)
    }

    fn text_layout(
        system: &DirectWriteTextSystem,
        text: &str,
        size: Pixels,
        font_id: FontId,
    ) -> Result<LineLayout> {
        let run = FontRun {
            font_id,
            len: text.len(),
        };
        system.state.write().layout_line_without_separators(
            &system.components,
            text,
            size,
            &[run],
            Some(size),
        )
    }

    fn simple_line(
        system: &DirectWriteTextSystem,
        text: &str,
        size: Pixels,
        runs: &[FontRun],
    ) -> Result<Option<LineLayout>> {
        system
            .state
            .write()
            .layout_simple_line(&system.components, text, size, runs, Some(size))
    }

    /// Lays out a line in both ways, checks that the results are the same and returns whether the
    /// line was simple.
    fn check_line(
        system: &DirectWriteTextSystem,
        text: &str,
        size: Pixels,
        font_id: FontId,
    ) -> Result<bool> {
        let run = FontRun {
            font_id,
            len: text.len(),
        };
        let Some(simple) = simple_line(system, text, size, &[run])? else {
            return Ok(false);
        };
        let expected = text_layout(system, text, size, font_id)?;
        assert_eq!(
            glyphs(&simple),
            glyphs(&expected),
            "{text:?} in font {} at {size}",
            font_id.0
        );
        let size_of = |line: &LineLayout| {
            (
                line.font_size,
                line.width,
                line.ascent,
                line.descent,
                line.len,
            )
        };
        assert_eq!(size_of(&simple), size_of(&expected), "{text:?} at {size}");
        Ok(true)
    }

    fn glyphs(line: &LineLayout) -> Vec<(FontId, GlyphId, Point<Pixels>, usize, bool)> {
        line.runs
            .iter()
            .flat_map(|run| {
                run.glyphs.iter().map(|glyph| {
                    (
                        run.font_id,
                        glyph.id,
                        glyph.position,
                        glyph.index,
                        glyph.is_emoji,
                    )
                })
            })
            .collect()
    }

    fn random_word(letters: &str, rng: &mut StdRng) -> String {
        const OTHERS: &str = "0123456789.,:;!?-=<>/()[]«»“”’…—№₽→≠";
        const LIGATURES: [&str; 6] = ["ffi", "fl", "->", "!=", "...", "1/2"];

        let letters: Vec<char> = letters.chars().collect();
        let others: Vec<char> = OTHERS.chars().collect();
        let mut word = String::new();
        for _ in 0..rng.random_range(1..8) {
            match rng.random_range(0..10) {
                0 | 1 => word.extend(others.choose(rng)),
                2 => word.extend(LIGATURES.choose(rng).copied()),
                _ => word.extend(letters.choose(rng)),
            }
        }
        word
    }

    #[test]
    fn random_lines_match_text_layouts() -> Result<()> {
        const LETTERS: [&str; 4] = [
            "aeiourstlnfWTAVoy",
            "аеиотнсрлвГТУАд",
            "αειοντρςΑΤΥλ",
            "éïöşŁÅđȘàÀ",
        ];

        let system = text_system()?;
        let without_kerning = Font {
            features: FontFeatures::new([("kern".parse()?, 0), ("tnum".parse()?, 1)]),
            ..font("IBM Plex Sans")
        };
        let mut rng = StdRng::seed_from_u64(1);
        for font in [
            font("Segoe UI"),
            font("Segoe UI").bold(),
            font("Consolas").italic(),
            font("Arial"),
            font("Lilex"),
            font("IBM Plex Sans"),
            font("IBM Plex Sans").bold().italic(),
            without_kerning,
        ] {
            let font_id = system.font_id(&font)?;
            // Few enough that most lines have words of earlier lines.
            let words = LETTERS.map(|letters| -> Vec<String> {
                (0..20).map(|_| random_word(letters, &mut rng)).collect()
            });
            let mut simple_lines = 0;
            for _ in 0..200 {
                let mut text = String::new();
                let script = rng.random_range(0..LETTERS.len());
                let has_several_scripts = rng.random_bool(0.2);
                for _ in 0..rng.random_range(1..12) {
                    let script = if has_several_scripts {
                        rng.random_range(0..LETTERS.len())
                    } else {
                        script
                    };
                    let word = words[script].choose(&mut rng).context("no words")?;
                    text.push_str(word);
                    text.push_str([" ", " ", " ", "  "][rng.random_range(0..4)]);
                }
                if rng.random_bool(0.8) {
                    text.truncate(text.trim_end().len());
                }
                let size = [px(11.), px(14.), px(15.5), px(17.3)][rng.random_range(0..4)];
                simple_lines += usize::from(check_line(&system, &text, size, font_id)?);
            }
            // Consolas and Arial have rules for the space, so few of their lines are simple.
            if !matches!(font.family.as_ref(), "Consolas" | "Arial") {
                assert!(
                    simple_lines > 50,
                    "{font:?} has only {simple_lines} simple lines"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn digits_take_the_script_of_the_text_around() -> Result<()> {
        let system = text_system()?;
        let font_id = system.font_id(&font("Segoe UI"))?;
        for _ in 0..3 {
            for text in ["AV 00", "АУ 00", "00", "AV 00 АУ 00", "АУ 00 AV 00 "] {
                assert!(check_line(&system, text, px(16.), font_id)?);
            }
        }
        // A font can have other rules for each script, so the words are kept apart.
        let state = system.state.read();
        let font = state.simple_lines.fonts.get(&font_id).context("no font")?;
        let words = &font
            .words
            .as_ref()
            .context("the font keeps no words")?
            .words;
        assert_eq!(
            words.each_ref().map(|words| words.contains_key("00")),
            [true, true, false, true]
        );
        Ok(())
    }

    #[test]
    fn words_with_missing_letters_match_text_layouts() -> Result<()> {
        let system = text_system()?;
        // This font has no `ƀ`.
        let font_id = system.font_id(&font("IBM Plex Sans"))?;
        for _ in 0..4 {
            for text in ["AV ƀ", "Aƀ ƀV", "ƀA AƀV", "ƀ"] {
                check_line(&system, text, px(16.), font_id)?;
            }
        }
        // They don't keep the font from being used for other words.
        check_line(&system, "AV", px(16.), font_id)?;
        assert!(check_line(&system, "AV", px(16.), font_id)?);
        Ok(())
    }

    #[test]
    fn other_lines_are_not_simple() -> Result<()> {
        let system = text_system()?;
        let font_id = system.font_id(&font("Segoe UI"))?;
        for text in [
            "",
            "a\tb",
            "a\nb",
            "a\u{ad}b",
            "e\u{301}",
            "а\u{483}",
            "שלום",
            "مرحبا",
            "你好",
            "1\u{fe0f}\u{20e3}",
            "😀",
        ] {
            let run = FontRun {
                font_id,
                len: text.len(),
            };
            let line = simple_line(&system, text, px(16.), &[run])?;
            assert!(line.is_none(), "{text:?} is simple");
        }

        let other = system.font_id(&font("Lilex"))?;
        let runs = [font_id, other].map(|font_id| FontRun { font_id, len: 1 });
        assert!(simple_line(&system, "ab", px(16.), &runs)?.is_none());
        assert!(simple_line(&system, "ab", px(16.), &runs[..1])?.is_none());
        Ok(())
    }

    #[test]
    fn words_are_kept_while_lines_have_them() -> Result<()> {
        let system = text_system()?;
        // Its kerning needs a text layout.
        let font_id = system.font_id(&font("IBM Plex Sans"))?;
        let has_word = |word: &str| -> Result<bool> {
            let state = system.state.read();
            let font = state.simple_lines.fonts.get(&font_id).context("no font")?;
            let words: &FontWords = font.words.as_ref().context("the font keeps no words")?;
            Ok(words.words.iter().any(|words| words.contains_key(word)))
        };

        assert!(check_line(&system, "AVATAR once", px(16.), font_id)?);
        assert!(!has_word("AVATAR")?);
        assert!(check_line(&system, "AVATAR again", px(16.), font_id)?);
        assert!(has_word("AVATAR")?);
        assert!(!has_word("again")?);

        let line = "AVATAR ".repeat(100) + "AVATAR";
        for _ in 0..=TEXT_BEFORE_TRIM / line.len() * 2 {
            assert!(check_line(&system, &line, px(16.), font_id)?);
        }
        assert!(has_word("AVATAR")?);
        let line = "Today ".repeat(100) + "Today";
        for _ in 0..=TEXT_BEFORE_TRIM / line.len() * 2 {
            assert!(check_line(&system, &line, px(16.), font_id)?);
        }
        assert!(!has_word("AVATAR")?);
        assert!(has_word("Today")?);
        Ok(())
    }

    #[test]
    fn exact_factors() {
        for factor in [1.0_f32, 14.0 / 2048.0, 15.5 / 1000.0, 17.3 / 2048.0] {
            let max = max_exact_factor(factor);
            for units in [max, max - 1.0, (max / 3.0).floor()] {
                assert_eq!(
                    f64::from(units * factor),
                    f64::from(units) * f64::from(factor)
                );
            }
        }
        assert!(max_exact_factor(14.0 / 2048.0) >= 1_000_000.0);
    }

    #[test]
    fn simple_characters_are_one_utf16_unit() {
        let simple = ('\0'..=char::MAX).filter(|character| CharacterKind::of(*character).is_some());
        assert!(simple.clone().count() > 500);
        assert!(
            simple
                .into_iter()
                .all(|character| character.len_utf16() == 1)
        );
    }
}
