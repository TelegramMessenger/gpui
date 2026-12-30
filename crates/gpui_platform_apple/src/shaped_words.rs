//! Word-level shaping cache for single-run lines on Apple platforms.
//!
//! Core Text runs full OpenType/AAT lookup tables (`GSUB`, `GPOS`, `kern`, `morx`, `trak`) for
//! every `CTLine`. For eligible single-script LTR lines (plain text, interior combining marks,
//! Devanagari, Thai) and simple bidi/RTL lines (Arabic or Hebrew with ASCII Latin, digits, and
//! non-mirrored punctuation), each space-separated word's internal glyphs are independent of the
//! words across adjacent spaces, and any kerning or tracking across a space decomposes into three
//! per-word boundary metrics (`left_space_kern`, `width_before_space`, `width_end`) plus the
//! font's space advance (`space_width`, `multi_space_step`).
//!
//! Words are admitted on their second appearance via a fixed-size fingerprint filter so unique
//! tokens (such as message numbers or IDs) never allocate cache entries. Cache lookups use a
//! shared `RwLock` read guard, Core Text always runs with no lock held, and cache writes use
//! `try_write` so concurrent layout threads never block on one another.

use core_foundation_sys::base::CFIndex;
use core_graphics::base::CGGlyph;
use core_text::{
    font::{CTFont, CTFontNameSpecifier},
    line::CTLine,
    string_attributes::kCTFontAttributeName,
};
use gpui::{
    FontId, FontRun, GlyphId, LineLayout, Pixels, ShapedGlyph, ShapedGlyphs, ShapedRun,
    TextCacheTrimMode, point, px,
};
use gpui_util::collections::{FxHashMap, FxHasher};
use parking_lot::RwLock;
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use unicode_segmentation::UnicodeSegmentation;

use crate::text_system::{
    AppleTextSystemState, INVALID_GLYPH, LINEAR_CACHE_SIZE_BITS, MAX_SIZED_FONTS,
    MIN_LINEAR_FONT_SIZE, SizedFonts, StringIndexConverter, is_right_to_left,
    is_standalone_grapheme_char, join_clusters, run_span_may_join, shape_single_font_line,
};

/// Maximum total UTF-8 bytes of word text kept in one generation of [`ShapedWordCache`].
///
/// Each glyph takes 16 bytes in [`ShapedWordGlyph`], and with per-word metadata and map overhead
/// (~24 bytes per glyph/character overall), a full generation holds about 0.8 MB (about 1.6 MB
/// across both generations).
pub(crate) const MAX_SHAPED_WORD_TEXT: usize = 32 * 1024;

/// Floating-point tolerance when comparing cached glyph coordinates and word boundary metrics.
const METRIC_TOLERANCE: f64 = 1e-6;

/// Maximum byte length of a single cached word. Longer tokens are still shaped via Core Text.
/// Sized at 256 bytes so multi-syllable Thai/CJK space-delimited phrases fit in the cache.
const MAX_CACHED_WORD_BYTES: usize = 256;

/// Maximum line length handled by the word cache.
const MAX_WORD_CACHE_LINE_BYTES: usize = 32 * 1024;

/// Maximum distinct `(FontId, font_size)` tables kept in a single generation.
const MAX_CACHED_FONT_SIZES: usize = 64;

/// Minimum cached bytes needed before partial-hit batch shaping beats shaping the whole line.
const MIN_CACHED_BYTES_FOR_PARTIAL: usize = 12;

/// Number of slots in the fixed-size 2-hit admission fingerprint table (8 KiB total).
const SEEN_FILTER_SLOTS: usize = 1024;

/// Result of attempting to lay out a single-run plain LTR line through [`ShapedWordCache`].
pub(crate) enum WordLayoutOutcome {
    /// Line was laid out directly from cached words or whole-line Core Text shaping.
    LaidOut(LineLayout),
    /// Core Text already shaped `text` into `line`, but it used a fallback font, missing glyph,
    /// or color glyph; hand `line` to the general extractor so Core Text is never called twice.
    FallbackLine {
        line: CTLine,
        sized_font: CTFont,
        run_index: usize,
        utf16_len: CFIndex,
        max_ascent: f32,
        max_descent: f32,
    },
    /// Line is not eligible for word-level caching (multiple non-empty runs, non-plain text, etc.).
    Skipped,
}

/// A thread-safe cache of shaped space-delimited words for single-run plain LTR lines.
pub(crate) struct ShapedWordCache(RwLock<ShapedWordCacheState>);

impl Default for ShapedWordCache {
    fn default() -> Self {
        Self(RwLock::new(ShapedWordCacheState::default()))
    }
}

impl ShapedWordCache {
    pub(crate) fn trim_caches(&self, mode: TextCacheTrimMode) {
        let mut state = self.0.write();
        state.current = WordGeneration::default();
        state.previous = WordGeneration::default();
        match mode {
            TextCacheTrimMode::Idle => {}
            TextCacheTrimMode::Hidden => {
                state.seen.fill(0);
            }
        }
    }
}

struct ShapedWordCacheState {
    font_support: FxHashMap<FontId, FontWordCacheSupport>,
    space_metrics: FxHashMap<(FontId, u32), SpaceMetricsEntry>,
    /// Fixed-size direct-mapped fingerprint table tracking words seen once so unique tokens
    /// never allocate cache entries.
    seen: Box<[u64; SEEN_FILTER_SLOTS]>,
    current: WordGeneration,
    previous: WordGeneration,
}

impl Default for ShapedWordCacheState {
    fn default() -> Self {
        Self {
            font_support: FxHashMap::default(),
            space_metrics: FxHashMap::default(),
            seen: Box::new([0; SEEN_FILTER_SLOTS]),
            current: WordGeneration::default(),
            previous: WordGeneration::default(),
        }
    }
}

#[derive(Default)]
struct WordGeneration {
    fonts: FxHashMap<(FontId, u32), FontWordCache>,
    rtl_fonts: FxHashMap<(FontId, u32), FontWordCache>,
    /// Separate space-kerning buckets for bidi words adjacent to an opposite-direction space:
    /// indexed by `((cross_mask << 1) | u8::from(is_rtl)) - 2` for `cross_mask` in `1..=3`.
    cross_fonts: [FxHashMap<(FontId, u32), FontWordCache>; 6],
    text_len: usize,
}

impl WordGeneration {
    #[inline]
    fn table(&self, bucket: u8) -> &FxHashMap<(FontId, u32), FontWordCache> {
        match bucket {
            0 => &self.fonts,
            1 => &self.rtl_fonts,
            other => &self.cross_fonts[usize::from(other - 2)],
        }
    }

    #[inline]
    fn table_mut(&mut self, bucket: u8) -> &mut FxHashMap<(FontId, u32), FontWordCache> {
        match bucket {
            0 => &mut self.fonts,
            1 => &mut self.rtl_fonts,
            other => &mut self.cross_fonts[usize::from(other - 2)],
        }
    }

    #[inline]
    fn font_table_count(&self) -> usize {
        self.fonts.len()
            + self.rtl_fonts.len()
            + self.cross_fonts.iter().map(FxHashMap::len).sum::<usize>()
    }
}

#[derive(Default)]
struct FontWordCache {
    /// `None` records a word that required a fallback font, missing glyph, color glyph, or
    /// context-dependent shaping so future lines bail out immediately without probing again.
    words: FxHashMap<Box<str>, Option<ShapedWord>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FontWordCacheSupport {
    /// Words shape independently across spaces; glyphs do not depend on adjacent spaces.
    Full,
    /// No lookup reaches across a space or alters the space glyph, but a contextual lookup checks
    /// for an immediately adjacent space. Cached words must match their exact
    /// `(has_left_space, has_right_space)` boundary context.
    BoundarySensitive,
    /// The font has lookups that can reach across a space or alter the space glyph itself.
    Unsupported,
}

impl FontWordCacheSupport {
    #[inline]
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unsupported, _) | (_, Self::Unsupported) => Self::Unsupported,
            (Self::BoundarySensitive, _) | (_, Self::BoundarySensitive) => Self::BoundarySensitive,
            (Self::Full, Self::Full) => Self::Full,
        }
    }
}

#[derive(Clone, Copy)]
enum SpaceMetricsEntry {
    Supported(SpaceMetrics),
    Unsupported,
}

#[derive(Clone, Copy)]
struct SpaceMetrics {
    space_glyph: CGGlyph,
    space_width: f64,
    multi_space_step: f64,
    space_y: f32,
    boundary_context_sensitive: bool,
}

impl SpaceMetrics {
    #[inline]
    fn scaled(self, scale: f64) -> Self {
        if scale == 1.0 {
            return self;
        }
        Self {
            space_glyph: self.space_glyph,
            space_width: self.space_width * scale,
            multi_space_step: self.multi_space_step * scale,
            space_y: (f64::from(self.space_y) * scale) as f32,
            boundary_context_sensitive: self.boundary_context_sensitive,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ShapedWordGlyph {
    id: CGGlyph,
    index: u16,
    x: f64,
    y: f32,
}

#[derive(Clone, PartialEq, Eq)]
enum WordFallbackRuns {
    /// Every glyph uses the same `(font_id, is_emoji)` pair.
    Uniform { font_id: FontId, is_emoji: bool },
    /// Run-length encoded `(font_id, is_emoji, glyph_count)` segments summing to `glyphs.len()`.
    Mixed(Box<[(FontId, bool, u16)]>),
}

#[derive(Clone)]
struct ShapedWord {
    glyphs: Box<[ShapedWordGlyph]>,
    /// `None` when every glyph uses the line's primary `font_id` with `!is_emoji`.
    fallback_runs: Option<Box<WordFallbackRuns>>,
    /// Kerning/tracking delta added to the preceding space (`f64::NAN` if not yet observed).
    left_space_kern: f64,
    /// Advance from word start to a following space (`f64::NAN` if not yet observed).
    width_before_space: f64,
    /// Advance from word start to end of line (`f64::NAN` if not yet observed).
    width_end: f64,
    /// Bitmask of observed `(has_left_space, has_right_space)` contexts.
    observed_contexts: u8,
}

#[inline]
fn context_bit(has_left_space: bool, has_right_space: bool) -> u8 {
    1u8 << ((u8::from(has_left_space) << 1) | u8::from(has_right_space))
}

#[inline]
fn metric_compatible(a: f64, b: f64) -> bool {
    a.is_nan() || b.is_nan() || (a - b).abs() <= METRIC_TOLERANCE
}

impl ShapedWord {
    #[inline]
    fn is_primary(&self) -> bool {
        self.fallback_runs.is_none()
    }

    fn normalized(mut self, inv_scale: f64) -> Self {
        for g in self.glyphs.iter_mut() {
            g.x *= inv_scale;
            g.y = (f64::from(g.y) * inv_scale) as f32;
        }
        if !self.left_space_kern.is_nan() {
            self.left_space_kern *= inv_scale;
        }
        if !self.width_before_space.is_nan() {
            self.width_before_space *= inv_scale;
        }
        if !self.width_end.is_nan() {
            self.width_end *= inv_scale;
        }
        self
    }

    #[inline]
    fn matches_context(
        &self,
        has_left_space: bool,
        has_right_space: bool,
        boundary_context_sensitive: bool,
    ) -> bool {
        if boundary_context_sensitive
            && (self.observed_contexts & context_bit(has_left_space, has_right_space)) == 0
        {
            return false;
        }
        (!has_left_space || !self.left_space_kern.is_nan())
            && if has_right_space {
                !self.width_before_space.is_nan()
            } else {
                !self.width_end.is_nan()
            }
    }

    /// Merges newly observed boundary metrics into an existing entry. Returns `false` if the
    /// internal glyph sequence, resolved fonts, or any already-observed boundary metric differs
    /// (for example, a font with context-dependent forms or spacing), signaling that this word
    /// should be marked uncacheable.
    fn merge_from(&mut self, other: &Self) -> bool {
        if self.fallback_runs != other.fallback_runs || self.glyphs.len() != other.glyphs.len() {
            return false;
        }
        for (a, b) in self.glyphs.iter().zip(other.glyphs.iter()) {
            if a.id != b.id
                || a.index != b.index
                || a.y != b.y
                || (a.x - b.x).abs() > METRIC_TOLERANCE
            {
                return false;
            }
        }
        if !metric_compatible(self.left_space_kern, other.left_space_kern)
            || !metric_compatible(self.width_before_space, other.width_before_space)
            || !metric_compatible(self.width_end, other.width_end)
        {
            return false;
        }
        if self.left_space_kern.is_nan() && !other.left_space_kern.is_nan() {
            self.left_space_kern = other.left_space_kern;
        }
        if self.width_before_space.is_nan() && !other.width_before_space.is_nan() {
            self.width_before_space = other.width_before_space;
        }
        if self.width_end.is_nan() && !other.width_end.is_nan() {
            self.width_end = other.width_end;
        }
        self.observed_contexts |= other.observed_contexts;
        true
    }
}

#[derive(Clone, Copy)]
struct WordSpan {
    start: usize,
    end: usize,
    has_left_space: bool,
    has_right_space: bool,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum WordCharClass {
    Common = 0,
    Cjk = 1,
    EmojiBase = 2,
    Latin = 3,
    Greek = 4,
    Coptic = 5,
    Cyrillic = 6,
    Devanagari = 7,
    Thai = 8,
    EmojiModifier = 9,
    Zwj = 10,
    CombiningMark = 11,
    DevanagariMark = 12,
    ThaiMark = 13,
    CyrillicMark = 14,
}

#[inline]
fn word_char_class(character: char) -> Option<WordCharClass> {
    if character <= '\u{052F}' {
        return match character {
            'A'..='Z'
            | 'a'..='z'
            | '\u{00AA}'
            | '\u{00BA}'
            | '\u{00C0}'..='\u{00D6}'
            | '\u{00D8}'..='\u{00F6}'
            | '\u{00F8}'..='\u{02B8}'
            | '\u{02E0}'..='\u{02E4}' => Some(WordCharClass::Latin),
            ' '..='~'
            | '\u{00A0}'..='\u{00AC}'
            | '\u{00AE}'..='\u{00BF}'
            | '\u{00D7}'
            | '\u{00F7}'
            | '\u{02B9}'..='\u{02DF}'
            | '\u{02E5}'..='\u{02FF}' => Some(WordCharClass::Common),
            '\u{0370}'..='\u{03E1}' | '\u{03F0}'..='\u{03FF}' => Some(WordCharClass::Greek),
            '\u{03E2}'..='\u{03EF}' => Some(WordCharClass::Coptic),
            '\u{0400}'..='\u{0482}' | '\u{048A}'..='\u{052F}' => Some(WordCharClass::Cyrillic),
            _ => None,
        };
    }
    match character {
        '\u{2010}'..='\u{2027}'
        | '\u{2030}'..='\u{205E}'
        | '\u{20AC}'
        | '\u{2100}'..='\u{2BFF}' => Some(WordCharClass::Common),
        '\u{3001}'..='\u{3029}'
        | '\u{3030}'..='\u{3098}'
        | '\u{309B}'..='\u{9FFF}'
        | '\u{AC00}'..='\u{D7A3}'
        | '\u{FF01}'..='\u{FF9D}' => Some(WordCharClass::Cjk),
        '\u{1F000}'..='\u{1F3FA}' | '\u{1F400}'..='\u{1FAFF}' => Some(WordCharClass::EmojiBase),
        '\u{1F3FB}'..='\u{1F3FF}' | '\u{FE0E}' | '\u{FE0F}' | '\u{20E3}' => {
            Some(WordCharClass::EmojiModifier)
        }
        '\u{200D}' => Some(WordCharClass::Zwj),
        _ => None,
    }
}

/// Extended LTR character classification including interior combining marks, Latin Extended
/// Additional, Devanagari, and Thai.
#[inline]
fn extended_ltr_char_class(character: char) -> Option<WordCharClass> {
    if let Some(class) = word_char_class(character) {
        return Some(class);
    }
    match character {
        '\u{0300}'..='\u{036F}'
        | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}'
        | '\u{20D0}'..='\u{20FF}'
        | '\u{FE20}'..='\u{FE2F}' => Some(WordCharClass::CombiningMark),
        '\u{0483}'..='\u{0489}' => Some(WordCharClass::CyrillicMark),
        '\u{1E00}'..='\u{1EFF}' => Some(WordCharClass::Latin),
        '\u{0900}'..='\u{0903}'
        | '\u{093A}'..='\u{094F}'
        | '\u{0951}'..='\u{0957}'
        | '\u{0962}'..='\u{0963}' => Some(WordCharClass::DevanagariMark),
        '\u{0904}'..='\u{0939}'
        | '\u{0950}'
        | '\u{0958}'..='\u{0961}'
        | '\u{0964}'..='\u{097F}' => Some(WordCharClass::Devanagari),
        '\u{0E31}' | '\u{0E34}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}' => {
            Some(WordCharClass::ThaiMark)
        }
        '\u{0E01}'..='\u{0E30}'
        | '\u{0E32}'..='\u{0E33}'
        | '\u{0E3F}'..='\u{0E46}'
        | '\u{0E4F}'..='\u{0E5B}' => Some(WordCharClass::Thai),
        _ => None,
    }
}

/// Whether `character` is a standalone left-to-right character eligible for word-level caching:
/// printable ASCII, Latin/Greek/Cyrillic/CJK characters without combining marks, and common
/// punctuation or symbols without bidi controls or joiners.
#[cfg(test)]
#[inline]
pub(crate) fn is_plain_ltr_char(character: char) -> bool {
    matches!(
        word_char_class(character),
        Some(
            WordCharClass::Common
                | WordCharClass::Cjk
                | WordCharClass::Latin
                | WordCharClass::Greek
                | WordCharClass::Coptic
                | WordCharClass::Cyrillic
        )
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheableLineKind {
    Ltr,
    Bidi,
}

/// Returns whether `text` is eligible for LTR word caching (plain LTR plus interior combining
/// marks, Devanagari, and Thai) or for RTL/Bidi word caching (Arabic/Hebrew with ASCII digits,
/// Latin words, and non-mirrored punctuation).
#[inline]
fn classify_cacheable_line(text: &str, text_is_ascii: bool) -> Option<CacheableLineKind> {
    if text_is_ascii {
        return text
            .bytes()
            .all(|byte| (b' '..=b'~').contains(&byte))
            .then_some(CacheableLineKind::Ltr);
    }
    if is_cacheable_ltr_text(text) {
        return Some(CacheableLineKind::Ltr);
    }
    if is_cacheable_bidi_text(text) {
        return Some(CacheableLineKind::Bidi);
    }
    None
}

#[inline]
fn is_cacheable_ltr_text(text: &str) -> bool {
    let mut alpha_script = WordCharClass::Common;
    // 0 = start or immediately after space, 1 = normal character, 2 = immediately after ZWJ.
    let mut prev_state = 0u8;
    for character in text.chars() {
        if character == ' ' {
            if prev_state == 2 {
                return false;
            }
            prev_state = 0;
            continue;
        }
        let Some(class) = extended_ltr_char_class(character) else {
            return false;
        };
        match class {
            WordCharClass::Common | WordCharClass::Cjk | WordCharClass::EmojiBase => {
                prev_state = 1;
            }
            WordCharClass::Latin
            | WordCharClass::Greek
            | WordCharClass::Coptic
            | WordCharClass::Cyrillic
            | WordCharClass::Devanagari
            | WordCharClass::Thai => {
                prev_state = 1;
                if alpha_script != class {
                    if alpha_script != WordCharClass::Common {
                        return false;
                    }
                    alpha_script = class;
                }
            }
            WordCharClass::EmojiModifier | WordCharClass::CombiningMark => {
                if prev_state != 1 {
                    return false;
                }
            }
            WordCharClass::DevanagariMark => {
                if prev_state != 1 {
                    return false;
                }
                if alpha_script != WordCharClass::Devanagari {
                    if alpha_script != WordCharClass::Common {
                        return false;
                    }
                    alpha_script = WordCharClass::Devanagari;
                }
            }
            WordCharClass::ThaiMark => {
                if prev_state != 1 {
                    return false;
                }
                if alpha_script != WordCharClass::Thai {
                    if alpha_script != WordCharClass::Common {
                        return false;
                    }
                    alpha_script = WordCharClass::Thai;
                }
            }
            WordCharClass::CyrillicMark => {
                if prev_state != 1 {
                    return false;
                }
                if alpha_script != WordCharClass::Cyrillic {
                    if alpha_script != WordCharClass::Common {
                        return false;
                    }
                    alpha_script = WordCharClass::Cyrillic;
                }
            }
            WordCharClass::Zwj => {
                if prev_state != 1 {
                    return false;
                }
                prev_state = 2;
            }
        }
    }
    prev_state != 2
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum BidiClass {
    L,
    R,
    Al,
    En,
    An,
    Cs,
    On,
    Ws,
    Nsm,
    Bn,
}

#[inline]
fn bidi_char_class(character: char) -> Option<BidiClass> {
    match character {
        ' ' => Some(BidiClass::Ws),
        'A'..='Z' | 'a'..='z' => Some(BidiClass::L),
        '0'..='9' => Some(BidiClass::En),
        '.' | ',' | ':' | '\u{060C}' => Some(BidiClass::Cs),
        '!' | '?' | ';' => Some(BidiClass::On),
        '\u{05D0}'..='\u{05EA}' => Some(BidiClass::R),
        '\u{061B}'
        | '\u{061F}'
        | '\u{0621}'..='\u{064A}'
        | '\u{066E}'..='\u{066F}'
        | '\u{0671}'..='\u{06D3}'
        | '\u{06D5}' => Some(BidiClass::Al),
        '\u{0300}'..='\u{036F}'
        | '\u{0591}'..='\u{05C7}'
        | '\u{064B}'..='\u{065F}'
        | '\u{0670}' => Some(BidiClass::Nsm),
        '\u{200C}' => Some(BidiClass::Bn),
        _ => None,
    }
}

#[inline]
fn is_strong_rtl_char(character: char) -> bool {
    matches!(
        bidi_char_class(character),
        Some(BidiClass::R | BidiClass::Al)
    )
}

#[inline]
fn is_cacheable_bidi_text(text: &str) -> bool {
    let mut has_hebrew = false;
    let mut has_arabic = false;
    // 0 = start or space, 1 = normal char, 2 = immediately after BN (ZWNJ).
    let mut prev_state = 0u8;
    for character in text.chars() {
        let Some(class) = bidi_char_class(character) else {
            return false;
        };
        match class {
            BidiClass::Ws => {
                if prev_state == 2 {
                    return false;
                }
                prev_state = 0;
            }
            BidiClass::R => {
                if has_arabic {
                    return false;
                }
                has_hebrew = true;
                prev_state = 1;
            }
            BidiClass::Al => {
                if has_hebrew {
                    return false;
                }
                has_arabic = true;
                prev_state = 1;
            }
            BidiClass::Nsm => {
                if prev_state != 1 {
                    return false;
                }
            }
            BidiClass::Bn => {
                if prev_state != 1 {
                    return false;
                }
                prev_state = 2;
            }
            _ => {
                prev_state = 1;
            }
        }
    }
    (has_hebrew || has_arabic) && prev_state != 2
}

#[derive(Clone, Copy)]
struct VisualWord {
    start: usize,
    end: usize,
    is_rtl: bool,
    is_split: bool,
    has_left_space: bool,
    has_right_space: bool,
    /// Bit 0: adjacent left space has opposite bidi direction; bit 1: adjacent right space has
    /// opposite bidi direction. Keeps space kerning across direction changes isolated from
    /// same-direction space kerning.
    cross_mask: u8,
}

impl VisualWord {
    #[inline]
    fn cache_bucket(self) -> u8 {
        (self.cross_mask << 1) | u8::from(self.is_rtl)
    }
}

#[derive(Clone, Copy)]
enum VisualToken {
    Space {
        start: usize,
        end: usize,
        is_rtl: bool,
    },
    Word(usize),
}

struct BidiVisualPlan {
    tokens: SmallVec<[VisualToken; 48]>,
    words: SmallVec<[VisualWord; 32]>,
    /// First strong RTL character in the line, used as a paragraph-direction anchor if a partial
    /// hit shapes an RTL-context token with no strong RTL letters of its own.
    rtl_anchor: char,
}

/// Resolves UAX #9 bidi levels for our bracket-free, override-free character subset and returns
/// the visual left-to-right token stream of space runs and directional words.
fn build_bidi_visual_plan(text: &str) -> Option<BidiVisualPlan> {
    struct CharInfo {
        byte_start: usize,
        byte_end: usize,
        orig: BidiClass,
        resolved: BidiClass,
    }

    let mut chars = SmallVec::<[CharInfo; 128]>::with_capacity(text.len() / 2 + 1);
    let mut base_level: Option<u8> = None;
    let mut rtl_anchor: Option<char> = None;
    for (byte_start, ch) in text.char_indices() {
        let class = bidi_char_class(ch)?;
        if rtl_anchor.is_none() && matches!(class, BidiClass::R | BidiClass::Al) {
            rtl_anchor = Some(ch);
        }
        if base_level.is_none() {
            match class {
                BidiClass::L => base_level = Some(0),
                BidiClass::R | BidiClass::Al => base_level = Some(1),
                _ => {}
            }
        }
        chars.push(CharInfo {
            byte_start,
            byte_end: byte_start + ch.len_utf8(),
            orig: class,
            resolved: class,
        });
    }
    let base_level = base_level?;
    let rtl_anchor = rtl_anchor?;
    let base_dir = if base_level == 0 {
        BidiClass::L
    } else {
        BidiClass::R
    };

    // W1: NSM takes the class of the preceding non-BN character (or sor at start).
    let mut prev_non_bn = base_dir;
    for ch in &mut chars {
        match ch.resolved {
            BidiClass::Bn => {}
            BidiClass::Nsm => ch.resolved = prev_non_bn,
            other => prev_non_bn = other,
        }
    }

    // W2: EN changes to AN when the previous strong type is AL.
    let mut last_strong = base_dir;
    for ch in &mut chars {
        match ch.resolved {
            BidiClass::L | BidiClass::R | BidiClass::Al => last_strong = ch.resolved,
            BidiClass::En if last_strong == BidiClass::Al => ch.resolved = BidiClass::An,
            _ => {}
        }
    }

    // W3: AL changes to R.
    for ch in &mut chars {
        if ch.resolved == BidiClass::Al {
            ch.resolved = BidiClass::R;
        }
    }

    // W4: Single CS between two EN becomes EN, or between two AN becomes AN.
    for i in 0..chars.len() {
        if chars[i].resolved != BidiClass::Cs {
            continue;
        }
        let prev = chars[..i]
            .iter()
            .rev()
            .find(|c| c.resolved != BidiClass::Bn)
            .map(|c| c.resolved);
        let next = chars[i + 1..]
            .iter()
            .find(|c| c.resolved != BidiClass::Bn)
            .map(|c| c.resolved);
        if prev == Some(BidiClass::En) && next == Some(BidiClass::En) {
            chars[i].resolved = BidiClass::En;
        } else if prev == Some(BidiClass::An) && next == Some(BidiClass::An) {
            chars[i].resolved = BidiClass::An;
        }
    }

    // W6: Remaining CS becomes ON.
    for ch in &mut chars {
        if ch.resolved == BidiClass::Cs {
            ch.resolved = BidiClass::On;
        }
    }

    // W7: EN changes to L when the previous strong type (or sor) is L.
    let mut last_strong = base_dir;
    for ch in &mut chars {
        match ch.resolved {
            BidiClass::L | BidiClass::R => last_strong = ch.resolved,
            BidiClass::En if last_strong == BidiClass::L => ch.resolved = BidiClass::L,
            _ => {}
        }
    }

    // N1/N2: Resolve neutral/whitespace sequences (ON, WS, BN).
    let mut i = 0;
    while i < chars.len() {
        if matches!(
            chars[i].resolved,
            BidiClass::On | BidiClass::Ws | BidiClass::Bn
        ) {
            let start = i;
            while i < chars.len()
                && matches!(
                    chars[i].resolved,
                    BidiClass::On | BidiClass::Ws | BidiClass::Bn
                )
            {
                i += 1;
            }
            let left_dir = chars[..start]
                .iter()
                .rev()
                .find(|c| c.resolved != BidiClass::Bn)
                .map_or(base_dir, |c| match c.resolved {
                    BidiClass::L => BidiClass::L,
                    BidiClass::R | BidiClass::En | BidiClass::An => BidiClass::R,
                    _ => base_dir,
                });
            let right_dir = chars[i..]
                .iter()
                .find(|c| c.resolved != BidiClass::Bn)
                .map_or(base_dir, |c| match c.resolved {
                    BidiClass::L => BidiClass::L,
                    BidiClass::R | BidiClass::En | BidiClass::An => BidiClass::R,
                    _ => base_dir,
                });
            let dir = if left_dir == right_dir {
                left_dir
            } else {
                base_dir
            };
            for ch in &mut chars[start..i] {
                if ch.resolved != BidiClass::Bn {
                    ch.resolved = dir;
                }
            }
        } else {
            i += 1;
        }
    }

    // I1/I2: Assign embedding levels.
    let mut levels = SmallVec::<[u8; 128]>::with_capacity(chars.len());
    let mut prev_level = base_level;
    for ch in &chars {
        let level = if ch.resolved == BidiClass::Bn {
            prev_level
        } else if base_level == 0 {
            match ch.resolved {
                BidiClass::L => 0,
                BidiClass::R => 1,
                BidiClass::En | BidiClass::An => 2,
                _ => return None,
            }
        } else {
            match ch.resolved {
                BidiClass::R => 1,
                BidiClass::L | BidiClass::En | BidiClass::An => 2,
                _ => return None,
            }
        };
        levels.push(level);
        prev_level = level;
    }

    // L1: Reset trailing whitespace (and BN) at end of line to the paragraph embedding level.
    for idx in (0..chars.len()).rev() {
        if matches!(chars[idx].orig, BidiClass::Ws | BidiClass::Bn) {
            levels[idx] = base_level;
        } else {
            break;
        }
    }

    // Build contiguous same-level logical runs and apply L2 visual reordering.
    #[derive(Clone, Copy)]
    struct LevelRun {
        byte_start: usize,
        byte_end: usize,
        level: u8,
    }
    let mut runs = SmallVec::<[LevelRun; 16]>::new();
    let mut idx = 0;
    while idx < chars.len() {
        let level = levels[idx];
        let byte_start = chars[idx].byte_start;
        while idx < chars.len() && levels[idx] == level {
            idx += 1;
        }
        runs.push(LevelRun {
            byte_start,
            byte_end: chars[idx - 1].byte_end,
            level,
        });
    }
    for min_level in [2u8, 1u8] {
        let mut r = 0;
        while r < runs.len() {
            if runs[r].level >= min_level {
                let start = r;
                while r < runs.len() && runs[r].level >= min_level {
                    r += 1;
                }
                runs[start..r].reverse();
            } else {
                r += 1;
            }
        }
    }

    // Split each visual level run by ASCII space into raw visual segments, then merge any
    // adjacent non-space segments (a space-delimited token split across a bidi boundary, like
    // `"128."` -> `[RTL ".", LTR "128"]`) into a single atomic `VisualWord` so logical cross-run
    // kerning (e.g. `('8', '.')`) is preserved bit-for-bit.
    let bytes = text.as_bytes();
    let mut raw_tokens = SmallVec::<[(bool, usize, usize, bool); 48]>::new();
    for run in runs {
        let is_rtl = (run.level & 1) == 1;
        let mut run_tokens = SmallVec::<[(bool, usize, usize); 16]>::new();
        let mut pos = run.byte_start;
        while pos < run.byte_end {
            let start = pos;
            if bytes[pos] == b' ' {
                while pos < run.byte_end && bytes[pos] == b' ' {
                    pos += 1;
                }
                run_tokens.push((true, start, pos));
            } else {
                while pos < run.byte_end && bytes[pos] != b' ' {
                    pos += 1;
                }
                run_tokens.push((false, start, pos));
            }
        }
        if is_rtl {
            run_tokens.reverse();
        }
        for (is_space, start, end) in run_tokens {
            raw_tokens.push((is_space, start, end, is_rtl));
        }
    }

    let mut tokens = SmallVec::<[VisualToken; 48]>::new();
    let mut words = SmallVec::<[VisualWord; 32]>::new();
    let mut t = 0;
    while t < raw_tokens.len() {
        let (is_space, start, end, is_rtl) = raw_tokens[t];
        if is_space {
            // Bail out if two distinct-direction space runs meet directly.
            if matches!(tokens.last(), Some(VisualToken::Space { .. })) {
                return None;
            }
            tokens.push(VisualToken::Space { start, end, is_rtl });
            t += 1;
        } else {
            let mut min_start = start;
            let mut max_end = end;
            let mut sum_len = end - start;
            let mut merged_count = 1usize;
            t += 1;
            while t < raw_tokens.len() && !raw_tokens[t].0 {
                let (_, s, e, _) = raw_tokens[t];
                min_start = min_start.min(s);
                max_end = max_end.max(e);
                sum_len += e - s;
                merged_count += 1;
                t += 1;
            }
            if merged_count > 1 && sum_len != max_end - min_start {
                // Non-contiguous pieces met visually without a space; fall back to Core Text.
                return None;
            }
            let is_split = merged_count > 1;
            let word_is_rtl = if is_split { base_level == 1 } else { is_rtl };
            let word_ix = words.len();
            words.push(VisualWord {
                start: min_start,
                end: max_end,
                is_rtl: word_is_rtl,
                is_split,
                has_left_space: false,
                has_right_space: false,
                cross_mask: 0,
            });
            tokens.push(VisualToken::Word(word_ix));
        }
    }

    for i in 0..tokens.len() {
        if let VisualToken::Word(word_ix) = tokens[i] {
            let word_rtl = words[word_ix].is_rtl;
            let (has_left, left_cross) = match i.checked_sub(1).map(|prev| tokens[prev]) {
                Some(VisualToken::Space { is_rtl, .. }) => (true, is_rtl != word_rtl),
                _ => (false, false),
            };
            let (has_right, right_cross) = match tokens.get(i + 1).copied() {
                Some(VisualToken::Space { is_rtl, .. }) => (true, is_rtl != word_rtl),
                _ => (false, false),
            };
            words[word_ix].has_left_space = has_left;
            words[word_ix].has_right_space = has_right;
            words[word_ix].cross_mask = u8::from(left_cross) | (u8::from(right_cross) << 1);
        }
    }

    Some(BidiVisualPlan {
        tokens,
        words,
        rtl_anchor,
    })
}

#[inline]
fn word_fingerprint(font_key: (FontId, u32), bucket: u8, word: &str) -> (usize, u64) {
    let mut hasher = FxHasher::default();
    font_key.hash(&mut hasher);
    bucket.hash(&mut hasher);
    word.hash(&mut hasher);
    let hash = hasher.finish();
    ((hash as usize) & (SEEN_FILTER_SLOTS - 1), hash | 1)
}

impl ShapedWordCacheState {
    fn maybe_rotate(&mut self) {
        if self.current.text_len >= MAX_SHAPED_WORD_TEXT
            || self.current.font_table_count() >= MAX_CACHED_FONT_SIZES
        {
            self.previous = std::mem::take(&mut self.current);
        }
    }

    fn record_seen(&mut self, font_key: (FontId, u32), word: &str) -> bool {
        self.record_seen_bucket(font_key, 0, word)
    }

    fn record_seen_bucket(&mut self, font_key: (FontId, u32), bucket: u8, word: &str) -> bool {
        let (slot, tag) = word_fingerprint(font_key, bucket, word);
        let pair = slot & !1;
        if self.seen[pair] == tag || self.seen[pair + 1] == tag {
            true
        } else {
            self.seen[pair + 1] = self.seen[pair];
            self.seen[pair] = tag;
            false
        }
    }

    fn contains_word(&self, font_key: (FontId, u32), word_text: &str) -> bool {
        self.contains_word_bucket(font_key, 0, word_text)
    }

    fn contains_word_bucket(&self, font_key: (FontId, u32), bucket: u8, word_text: &str) -> bool {
        self.current
            .table(bucket)
            .get(&font_key)
            .is_some_and(|f| f.words.contains_key(word_text))
            || self
                .previous
                .table(bucket)
                .get(&font_key)
                .is_some_and(|f| f.words.contains_key(word_text))
    }

    fn insert_word(&mut self, font_key: (FontId, u32), word_text: &str, word: Option<ShapedWord>) {
        self.insert_word_bucket(font_key, 0, word_text, word);
    }

    fn insert_word_bucket(
        &mut self,
        font_key: (FontId, u32),
        bucket: u8,
        word_text: &str,
        word: Option<ShapedWord>,
    ) {
        if word_text.len() > MAX_CACHED_WORD_BYTES {
            return;
        }
        self.maybe_rotate();
        let font_cache = self.current.table_mut(bucket).entry(font_key).or_default();
        if let Some(existing_slot) = font_cache.words.get_mut(word_text) {
            match (existing_slot.as_mut(), word) {
                (Some(existing), Some(new_word)) => {
                    if !existing.merge_from(&new_word) {
                        *existing_slot = None;
                    }
                }
                (Some(_), None) => {
                    *existing_slot = None;
                }
                (None, _) => {}
            }
            return;
        }
        // Check if `previous` already had an entry for this word so we preserve boundary metrics.
        let merged = if let Some(prev_slot) = self
            .previous
            .table_mut(bucket)
            .get_mut(&font_key)
            .and_then(|font_cache| font_cache.words.remove(word_text))
        {
            self.previous.text_len = self.previous.text_len.saturating_sub(word_text.len());
            match (prev_slot, word) {
                (Some(mut prev), Some(new_word)) => prev.merge_from(&new_word).then_some(prev),
                _ => None,
            }
        } else {
            word
        };
        let len = word_text.len();
        self.current
            .table_mut(bucket)
            .entry(font_key)
            .or_default()
            .words
            .insert(word_text.into(), merged);
        self.current.text_len += len;
    }

    fn promote_from_previous(&mut self, words: &[((FontId, u32), &str)]) {
        for &(font_key, word_text) in words {
            self.promote_one_from_previous(font_key, 0, word_text);
        }
    }

    fn promote_from_previous_bucket(&mut self, words: &[((FontId, u32), u8, &str)]) {
        for &(font_key, bucket, word_text) in words {
            self.promote_one_from_previous(font_key, bucket, word_text);
        }
    }

    fn promote_one_from_previous(&mut self, font_key: (FontId, u32), bucket: u8, word_text: &str) {
        if self
            .current
            .table(bucket)
            .get(&font_key)
            .is_some_and(|cache| cache.words.contains_key(word_text))
        {
            return;
        }
        let Some((key, entry)) = self
            .previous
            .table_mut(bucket)
            .get_mut(&font_key)
            .and_then(|cache| cache.words.remove_entry(word_text))
        else {
            return;
        };
        let len = key.len();
        self.previous.text_len = self.previous.text_len.saturating_sub(len);
        self.maybe_rotate();
        let replaced = self
            .current
            .table_mut(bucket)
            .entry(font_key)
            .or_default()
            .words
            .insert(key, entry);
        if replaced.is_none() {
            self.current.text_len += len;
        }
    }

    fn insert_space_metrics(&mut self, font_key: (FontId, u32), entry: SpaceMetricsEntry) {
        if self.space_metrics.len() >= MAX_SIZED_FONTS
            && !self.space_metrics.contains_key(&font_key)
        {
            self.space_metrics.clear();
        }
        self.space_metrics.insert(font_key, entry);
    }
}

impl ShapedWordCache {
    /// Attempts to lay out a single-run plain LTR line using cached shaped words.
    pub(crate) fn layout_line(
        &self,
        state: &RwLock<AppleTextSystemState>,
        text: &str,
        text_is_ascii: bool,
        font_size: Pixels,
        font_runs: &[FontRun],
        sized_fonts: &SizedFonts,
    ) -> WordLayoutOutcome {
        if text.is_empty() || text.len() > MAX_WORD_CACHE_LINE_BYTES {
            return WordLayoutOutcome::Skipped;
        }
        let Some(line_kind) = classify_cacheable_line(text, text_is_ascii) else {
            return WordLayoutOutcome::Skipped;
        };

        // Require exactly one non-empty run covering `text.len()`, while computing ascent/descent
        // across all runs (including empty ones) to match `AppleTextSystemState::layout_line`.
        let mut single_run = None;
        let mut total_len = 0usize;
        for (run_ix, run) in font_runs.iter().enumerate() {
            total_len += run.len;
            if run.len > 0 {
                if single_run.is_some() {
                    return WordLayoutOutcome::Skipped;
                }
                single_run = Some((run_ix, run.font_id));
            }
        }
        let Some((run_index, font_id)) = single_run else {
            return WordLayoutOutcome::Skipped;
        };
        if total_len != text.len() {
            return WordLayoutOutcome::Skipped;
        }

        let (max_ascent, max_descent, has_custom_features, primary_scales_linearly) = {
            let state = state.read();
            let mut max_ascent = 0.0f32;
            let mut max_descent = 0.0f32;
            for run in font_runs {
                let metrics = &state.fonts[run.font_id.0].metrics;
                let font_scale = if metrics.units_per_em > 0 {
                    f32::from(font_size) / metrics.units_per_em as f32
                } else {
                    0.0
                };
                max_ascent = max_ascent.max(metrics.ascent * font_scale);
                max_descent = max_descent.max(-metrics.descent * font_scale);
            }
            let loaded = &state.fonts[font_id.0];
            (
                max_ascent,
                max_descent,
                loaded.has_custom_features,
                loaded.scales_linearly(),
            )
        };

        let exact_key = (font_id, f32::from(font_size).to_bits());
        let use_linear = primary_scales_linearly && f32::from(font_size) >= MIN_LINEAR_FONT_SIZE;
        let linear_key = (font_id, LINEAR_CACHE_SIZE_BITS);
        let space_key = if use_linear { linear_key } else { exact_key };
        let linear_scale = if use_linear {
            f64::from(f32::from(font_size))
        } else {
            1.0
        };

        if line_kind == CacheableLineKind::Bidi {
            return self.layout_bidi_line(
                state,
                BidiLineContext {
                    font_id,
                    has_custom_features,
                    run_index,
                    space_key,
                    exact_key,
                    use_linear,
                    linear_scale,
                    font_size,
                    max_ascent,
                    max_descent,
                    text,
                },
                sized_fonts,
            );
        }

        // Split into space-delimited word spans on the stack.
        let mut words = SmallVec::<[WordSpan; 32]>::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b' ' {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && bytes[i] != b' ' {
                i += 1;
            }
            words.push(WordSpan {
                start,
                end: i,
                has_left_space: start > 0,
                has_right_space: i < bytes.len(),
            });
        }

        // Phase 1: Shared read lookup. Zero Core Text calls and zero write lock on full hits,
        // and O(1) skip when this font is unsupported or has no cached words yet.
        let cached_space;
        let mut hit_count = 0usize;
        let mut missing_bytes = 0usize;
        let mut missing_indices = SmallVec::<[usize; 16]>::new();
        let mut to_promote = SmallVec::<[((FontId, u32), &str); 16]>::new();

        {
            let cache = self.0.read();
            cached_space = cache.space_metrics.get(&space_key).copied();
            if matches!(cached_space, Some(SpaceMetricsEntry::Unsupported)) {
                return WordLayoutOutcome::Skipped;
            }
            if let Some(SpaceMetricsEntry::Supported(stored_space)) = cached_space {
                if words.is_empty() {
                    return WordLayoutOutcome::LaidOut(assemble_only_spaces(
                        font_id,
                        font_size,
                        max_ascent,
                        max_descent,
                        text.len(),
                        stored_space.scaled(linear_scale),
                    ));
                }
                let cur_primary = cache.current.fonts.get(&space_key).map(|f| &f.words);
                let prev_primary = cache.previous.fonts.get(&space_key).map(|f| &f.words);
                let mut exact_tables: Option<(
                    Option<&FxHashMap<Box<str>, Option<ShapedWord>>>,
                    Option<&FxHashMap<Box<str>, Option<ShapedWord>>>,
                )> = if use_linear { None } else { Some((None, None)) };

                if cur_primary.is_some()
                    || prev_primary.is_some()
                    || (use_linear
                        && !text_is_ascii
                        && (cache.current.fonts.contains_key(&exact_key)
                            || cache.previous.fonts.contains_key(&exact_key)))
                {
                    let mut resolved = SmallVec::<[&ShapedWord; 32]>::new();
                    let mut all_hit = true;
                    let mut all_primary = true;
                    let mut total_word_glyphs = 0usize;
                    let mut total_word_bytes = 0usize;

                    for (word_ix, span) in words.iter().enumerate() {
                        let word_str = &text[span.start..span.end];
                        total_word_bytes += word_str.len();
                        let entry = if let Some(entry) = cur_primary.and_then(|m| m.get(word_str)) {
                            Some((entry, false, space_key))
                        } else if let Some(entry) = prev_primary.and_then(|m| m.get(word_str)) {
                            Some((entry, true, space_key))
                        } else if use_linear {
                            let (cur_exact, prev_exact) = *exact_tables.get_or_insert_with(|| {
                                (
                                    cache.current.fonts.get(&exact_key).map(|f| &f.words),
                                    cache.previous.fonts.get(&exact_key).map(|f| &f.words),
                                )
                            });
                            if let Some(entry) = cur_exact.and_then(|m| m.get(word_str)) {
                                Some((entry, false, exact_key))
                            } else if let Some(entry) = prev_exact.and_then(|m| m.get(word_str)) {
                                Some((entry, true, exact_key))
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        match entry {
                            Some((None, _, _)) => {
                                return WordLayoutOutcome::Skipped;
                            }
                            Some((Some(shaped), from_prev, hit_key))
                                if shaped.matches_context(
                                    span.has_left_space,
                                    span.has_right_space,
                                    stored_space.boundary_context_sensitive,
                                ) =>
                            {
                                hit_count += 1;
                                if from_prev {
                                    to_promote.push((hit_key, word_str));
                                }
                                if all_hit {
                                    total_word_glyphs += shaped.glyphs.len();
                                    all_primary &= shaped.is_primary();
                                    resolved.push(shaped);
                                }
                            }
                            _ => {
                                all_hit = false;
                                missing_bytes += word_str.len();
                                missing_indices.push(word_ix);
                            }
                        }
                    }

                    if all_hit {
                        let space_count = text.len() - total_word_bytes;
                        let layout = assemble_line_from_words(
                            font_id,
                            font_size,
                            max_ascent,
                            max_descent,
                            text.len(),
                            stored_space,
                            if all_primary && use_linear {
                                stored_space
                            } else {
                                stored_space.scaled(linear_scale)
                            },
                            linear_scale,
                            &words,
                            all_primary,
                            |ix| {
                                let w = resolved[ix];
                                (
                                    w,
                                    if use_linear && w.is_primary() {
                                        linear_scale
                                    } else {
                                        1.0
                                    },
                                )
                            },
                            total_word_glyphs + space_count,
                        );
                        drop(resolved);
                        drop(cache);
                        if !to_promote.is_empty()
                            && let Some(mut cache) = self.0.try_write()
                        {
                            cache.promote_from_previous(&to_promote);
                        }
                        return WordLayoutOutcome::LaidOut(layout);
                    }
                }
            }
        }

        let sized_font = sized_fonts.get(font_id, font_size, || {
            state.read().fonts[font_id.0].font.native_font()
        });

        // Phase 2: Partial hit where a meaningful share of the line is already cached. Shape ONLY
        // the deduplicated missing words in one compact batched `CTLine` call (no locks held).
        let cached_bytes = text.len().saturating_sub(missing_bytes);
        if hit_count > 0
            && cached_bytes >= MIN_CACHED_BYTES_FOR_PARTIAL
            && missing_bytes * 2 < text.len()
            && let Some(SpaceMetricsEntry::Supported(stored_space)) = cached_space
            && let Some(layout) = self.layout_partial_hit(
                state,
                font_id,
                space_key,
                exact_key,
                use_linear,
                linear_scale,
                font_size,
                max_ascent,
                max_descent,
                &sized_font,
                stored_space.scaled(linear_scale),
                text,
                &words,
                &missing_indices,
                &to_promote,
            )
        {
            return WordLayoutOutcome::LaidOut(layout);
        }

        // Phase 3: Cold / mostly-miss line. Shape the whole original line once (identical cost to
        // baseline), never computing `space_metrics` unless at least one word repeats. If Core
        // Text emitted a missing/LastResort/RTL glyph, hand the already-shaped `CTLine` back so
        // Core Text is never invoked twice.
        self.layout_whole_line_and_harvest(
            state,
            font_id,
            has_custom_features,
            run_index,
            space_key,
            exact_key,
            use_linear,
            linear_scale,
            font_size,
            max_ascent,
            max_descent,
            &sized_font,
            cached_space,
            text,
            text_is_ascii,
            &words,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_partial_hit(
        &self,
        state: &RwLock<AppleTextSystemState>,
        font_id: FontId,
        space_key: (FontId, u32),
        exact_key: (FontId, u32),
        use_linear: bool,
        linear_scale: f64,
        font_size: Pixels,
        max_ascent: f32,
        max_descent: f32,
        sized_font: &CTFont,
        space: SpaceMetrics,
        text: &str,
        words: &[WordSpan],
        missing_indices: &[usize],
        to_promote: &[((FontId, u32), &str)],
    ) -> Option<LineLayout> {
        // Preserve exact `(has_left_space, has_right_space)` boundary context for every missing
        // word: a start-of-line miss goes first with no leading space, middle misses are
        // deduplicated between spaces, and an end-of-line miss goes last with no trailing space.
        // Each tuple is `(word_str, has_left_space, has_right_space, repeated_in_line)`.
        let mut batch_words = SmallVec::<[(&str, bool, bool, bool); 16]>::new();
        let mut miss_to_batch = SmallVec::<[usize; 16]>::with_capacity(missing_indices.len());
        let mut middle_start = 0usize;
        let mut end_miss: Option<(usize, &str)> = None;

        for &word_ix in missing_indices {
            let span = words[word_ix];
            let word_str = &text[span.start..span.end];
            if !span.has_left_space {
                debug_assert!(batch_words.is_empty() && span.has_right_space);
                batch_words.push((word_str, false, true, false));
                miss_to_batch.push(0);
                middle_start = 1;
                continue;
            }
            if !span.has_right_space {
                end_miss = Some((miss_to_batch.len(), word_str));
                miss_to_batch.push(usize::MAX);
                continue;
            }
            if let Some(rel_pos) = batch_words[middle_start..]
                .iter()
                .position(|&(existing, _, _, _)| existing == word_str)
            {
                let pos = middle_start + rel_pos;
                batch_words[pos].3 = true;
                miss_to_batch.push(pos);
            } else {
                let repeated = middle_start == 1 && batch_words[0].0 == word_str;
                if repeated {
                    batch_words[0].3 = true;
                }
                let pos = batch_words.len();
                batch_words.push((word_str, true, true, repeated));
                miss_to_batch.push(pos);
            }
        }
        if let Some((slot, word_str)) = end_miss {
            let mut repeated = false;
            for entry in &mut batch_words {
                if entry.0 == word_str {
                    entry.3 = true;
                    repeated = true;
                }
            }
            let pos = batch_words.len();
            batch_words.push((word_str, true, false, repeated));
            miss_to_batch[slot] = pos;
        }

        let leading_space = batch_words
            .first()
            .is_some_and(|&(_, has_left, _, _)| has_left);
        let trailing_space = batch_words
            .last()
            .is_some_and(|&(_, _, has_right, _)| has_right);
        let batch_cap: usize = 1 + batch_words
            .iter()
            .map(|&(w, _, _, _)| w.len() + 1)
            .sum::<usize>();
        let mut batch_text = String::with_capacity(batch_cap);
        let mut batch_spans = SmallVec::<[WordSpan; 16]>::with_capacity(batch_words.len());
        if leading_space {
            batch_text.push(' ');
        }
        for (ix, &(word_str, has_left, has_right, _)) in batch_words.iter().enumerate() {
            let start = batch_text.len();
            batch_text.push_str(word_str);
            let end = batch_text.len();
            let is_last = ix + 1 == batch_words.len();
            if !is_last || trailing_space {
                batch_text.push(' ');
            }
            batch_spans.push(WordSpan {
                start,
                end,
                has_left_space: has_left,
                has_right_space: has_right,
            });
        }

        let batch_is_ascii = batch_text.is_ascii();
        let line = shape_single_font_line(&batch_text, batch_is_ascii, sized_font);
        let (raw, _) = extract_word_cache_glyphs(
            state,
            font_id,
            font_size,
            sized_font,
            &line,
            &batch_text,
            batch_is_ascii,
            true,
            false,
        )?;
        let line_width = line.get_typographic_bounds().width;

        let mut fresh_words = SmallVec::<[ShapedWord; 16]>::with_capacity(batch_spans.len());
        for (ix, &span) in batch_spans.iter().enumerate() {
            let Some(shaped) = harvest_single_word(&raw, font_id, line_width, Some(space), span)
            else {
                let word_str = batch_words[ix].0;
                if let Some(mut cache) = self.0.try_write() {
                    cache.insert_word(exact_key, word_str, None);
                }
                return None;
            };
            fresh_words.push(shaped);
        }

        let layout = {
            let cache = self.0.read();
            let cur_primary = cache.current.fonts.get(&space_key).map(|f| &f.words);
            let prev_primary = cache.previous.fonts.get(&space_key).map(|f| &f.words);
            let (cur_exact, prev_exact) = if use_linear {
                (
                    cache.current.fonts.get(&exact_key).map(|f| &f.words),
                    cache.previous.fonts.get(&exact_key).map(|f| &f.words),
                )
            } else {
                (None, None)
            };

            let mut resolved = SmallVec::<[(&ShapedWord, f64); 32]>::with_capacity(words.len());
            let mut miss_cursor = 0usize;
            let mut all_primary = true;
            let mut total_word_glyphs = 0usize;
            let mut total_word_bytes = 0usize;

            for (word_ix, span) in words.iter().enumerate() {
                let word_str = &text[span.start..span.end];
                total_word_bytes += word_str.len();
                let (word_ref, word_scale) = if miss_cursor < missing_indices.len()
                    && missing_indices[miss_cursor] == word_ix
                {
                    let batch_ix = miss_to_batch[miss_cursor];
                    miss_cursor += 1;
                    (&fresh_words[batch_ix], 1.0)
                } else {
                    let (cached, scale) = cur_primary
                        .and_then(|m| m.get(word_str))
                        .or_else(|| prev_primary.and_then(|m| m.get(word_str)))
                        .map(|entry| (entry, linear_scale))
                        .or_else(|| {
                            cur_exact
                                .and_then(|m| m.get(word_str))
                                .or_else(|| prev_exact.and_then(|m| m.get(word_str)))
                                .map(|entry| (entry, 1.0))
                        })?;
                    let cached = cached.as_ref()?;
                    if !cached.matches_context(
                        span.has_left_space,
                        span.has_right_space,
                        space.boundary_context_sensitive,
                    ) {
                        return None;
                    }
                    (cached, scale)
                };
                total_word_glyphs += word_ref.glyphs.len();
                all_primary &= word_ref.is_primary();
                resolved.push((word_ref, word_scale));
            }

            let space_count = text.len() - total_word_bytes;
            assemble_line_from_words(
                font_id,
                font_size,
                max_ascent,
                max_descent,
                text.len(),
                space,
                space,
                1.0,
                words,
                all_primary,
                |ix| resolved[ix],
                total_word_glyphs + space_count,
            )
        };

        if let Some(mut cache) = self.0.try_write() {
            if !to_promote.is_empty() {
                cache.promote_from_previous(to_promote);
            }
            let inv_scale = 1.0 / linear_scale;
            for ((word_str, _, _, repeated_in_line), shaped) in
                batch_words.into_iter().zip(fresh_words)
            {
                if word_str.len() > MAX_CACHED_WORD_BYTES {
                    continue;
                }
                let (target_key, shaped) = if use_linear && shaped.is_primary() {
                    (space_key, shaped.normalized(inv_scale))
                } else {
                    (exact_key, shaped)
                };
                if cache.contains_word(target_key, word_str)
                    || repeated_in_line
                    || cache.record_seen(target_key, word_str)
                {
                    cache.insert_word(target_key, word_str, Some(shaped));
                }
            }
        }

        Some(layout)
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_whole_line_and_harvest(
        &self,
        state: &RwLock<AppleTextSystemState>,
        font_id: FontId,
        has_custom_features: bool,
        run_index: usize,
        space_key: (FontId, u32),
        exact_key: (FontId, u32),
        use_linear: bool,
        linear_scale: f64,
        font_size: Pixels,
        max_ascent: f32,
        max_descent: f32,
        sized_font: &CTFont,
        mut cached_space: Option<SpaceMetricsEntry>,
        text: &str,
        text_is_ascii: bool,
        words: &[WordSpan],
    ) -> WordLayoutOutcome {
        let line = shape_single_font_line(text, text_is_ascii, sized_font);
        let Some((raw, all_primary)) = extract_word_cache_glyphs(
            state,
            font_id,
            font_size,
            sized_font,
            &line,
            text,
            text_is_ascii,
            true,
            false,
        ) else {
            let utf16_len = if text_is_ascii {
                text.len() as CFIndex
            } else {
                text.encode_utf16().count() as CFIndex
            };
            return WordLayoutOutcome::FallbackLine {
                line,
                sized_font: sized_font.clone(),
                run_index,
                utf16_len,
                max_ascent,
                max_descent,
            };
        };
        let line_width = line.get_typographic_bounds().width;

        let runs = if all_primary {
            if raw.is_empty() {
                Vec::new()
            } else {
                let mut shaped_glyphs = ShapedGlyphs::with_capacity(raw.len());
                for g in &raw {
                    shaped_glyphs.push(ShapedGlyph {
                        id: GlyphId(g.id as u32),
                        position: point(px(g.x as f32), px(g.y)),
                        index: g.index,
                        is_emoji: false,
                    });
                }
                vec![ShapedRun {
                    font_id,
                    glyphs: shaped_glyphs,
                }]
            }
        } else {
            let mut runs = Vec::<ShapedRun>::with_capacity(4);
            for g in &raw {
                let glyphs = match runs.last_mut() {
                    Some(run) if run.font_id == g.font_id => &mut run.glyphs,
                    _ => {
                        runs.push(ShapedRun {
                            font_id: g.font_id,
                            glyphs: ShapedGlyphs::with_capacity(raw.len()),
                        });
                        &mut runs.last_mut().unwrap().glyphs
                    }
                };
                glyphs.push(ShapedGlyph {
                    id: GlyphId(g.id as u32),
                    position: point(px(g.x as f32), px(g.y)),
                    index: g.index,
                    is_emoji: g.is_emoji,
                });
            }
            runs
        };
        let layout = LineLayout {
            runs,
            font_size,
            width: line_width.into(),
            ascent: max_ascent.into(),
            descent: max_descent.into(),
            len: text.len(),
        };

        // Check 2-hit admission first; only inspect the font's shaping tables and compute
        // `space_metrics` once at least one word repeats.
        let mut to_harvest = SmallVec::<[(usize, (FontId, u32)); 16]>::new();
        let cached_support;
        if let Some(mut cache) = self.0.try_write() {
            if cached_space.is_none() {
                cached_space = cache.space_metrics.get(&space_key).copied();
            }
            if matches!(cached_space, Some(SpaceMetricsEntry::Unsupported)) {
                return WordLayoutOutcome::LaidOut(layout);
            }
            let mut raw_cursor = 0usize;
            for (word_ix, &span) in words.iter().enumerate() {
                let word_str = &text[span.start..span.end];
                if word_str.len() > MAX_CACHED_WORD_BYTES {
                    continue;
                }
                let target_key = if use_linear {
                    while raw_cursor < raw.len() && raw[raw_cursor].index < span.start {
                        raw_cursor += 1;
                    }
                    let mut end_ix = raw_cursor;
                    let mut is_primary = end_ix < raw.len() && raw[end_ix].index < span.end;
                    while end_ix < raw.len() && raw[end_ix].index < span.end {
                        if raw[end_ix].font_id != font_id || raw[end_ix].is_emoji {
                            is_primary = false;
                        }
                        end_ix += 1;
                    }
                    if is_primary { space_key } else { exact_key }
                } else {
                    exact_key
                };
                if cache.contains_word(target_key, word_str)
                    || cache.record_seen(target_key, word_str)
                {
                    to_harvest.push((word_ix, target_key));
                }
            }
            if to_harvest.is_empty() {
                return WordLayoutOutcome::LaidOut(layout);
            }
            // If space metrics are already ready, harvest under this same write lock.
            if let Some(SpaceMetricsEntry::Supported(stored_space)) = cached_space {
                harvest_selected_words(
                    &mut cache,
                    font_id,
                    space_key,
                    use_linear,
                    linear_scale,
                    text,
                    words,
                    &to_harvest,
                    &raw,
                    line_width,
                    stored_space.scaled(linear_scale),
                );
                return WordLayoutOutcome::LaidOut(layout);
            }
            cached_support = cache.font_support.get(&font_id).copied();
            if matches!(cached_support, Some(FontWordCacheSupport::Unsupported)) {
                cache.insert_space_metrics(space_key, SpaceMetricsEntry::Unsupported);
                return WordLayoutOutcome::LaidOut(layout);
            }
        } else {
            return WordLayoutOutcome::LaidOut(layout);
        }

        // Compute per-font shaping support (once per `FontId`) and `space_metrics` (once per
        // `space_key`) outside all locks, then insert metrics + harvested words.
        let space_glyph = state.read().fonts[font_id.0]
            .font
            .glyph_for_char(' ')
            .and_then(|gid| CGGlyph::try_from(gid).ok());
        let support = cached_support.unwrap_or_else(|| {
            let Some(space_glyph) = space_glyph else {
                return FontWordCacheSupport::Unsupported;
            };
            classify_font_word_cache_support(sized_font, space_glyph, has_custom_features)
        });
        let computed = match (support, space_glyph) {
            (FontWordCacheSupport::Unsupported, _) | (_, None) => SpaceMetricsEntry::Unsupported,
            (support, Some(space_glyph)) => compute_space_metrics(
                state,
                font_id,
                font_size,
                sized_font,
                space_glyph,
                support == FontWordCacheSupport::BoundarySensitive,
            ),
        };
        let stored_entry = match computed {
            SpaceMetricsEntry::Supported(space) if use_linear => {
                SpaceMetricsEntry::Supported(space.scaled(1.0 / linear_scale))
            }
            other => other,
        };
        if let Some(mut cache) = self.0.try_write() {
            cache.font_support.entry(font_id).or_insert(support);
            cache.insert_space_metrics(space_key, stored_entry);
            if let SpaceMetricsEntry::Supported(space) = computed {
                harvest_selected_words(
                    &mut cache,
                    font_id,
                    space_key,
                    use_linear,
                    linear_scale,
                    text,
                    words,
                    &to_harvest,
                    &raw,
                    line_width,
                    space,
                );
            }
        }

        WordLayoutOutcome::LaidOut(layout)
    }

    fn layout_bidi_line(
        &self,
        state: &RwLock<AppleTextSystemState>,
        ctx: BidiLineContext<'_>,
        sized_fonts: &SizedFonts,
    ) -> WordLayoutOutcome {
        let Some(plan) = build_bidi_visual_plan(ctx.text) else {
            return WordLayoutOutcome::Skipped;
        };
        if plan.words.is_empty() {
            return WordLayoutOutcome::Skipped;
        }

        let has_split = plan.words.iter().any(|span| span.is_split);
        let cached_space;
        let mut hit_count = 0usize;
        let mut missing_bytes = 0usize;
        let mut has_missing_cross = false;
        let mut missing_indices = SmallVec::<[usize; 16]>::new();
        let mut to_promote = SmallVec::<[((FontId, u32), u8, &str); 16]>::new();

        {
            let cache = self.0.read();
            cached_space = cache.space_metrics.get(&ctx.space_key).copied();
            if matches!(cached_space, Some(SpaceMetricsEntry::Unsupported)) {
                return WordLayoutOutcome::Skipped;
            }
            if !has_split && let Some(SpaceMetricsEntry::Supported(stored_space)) = cached_space {
                let cur_p: [Option<&FxHashMap<Box<str>, Option<ShapedWord>>>; 8] =
                    std::array::from_fn(|b| {
                        cache
                            .current
                            .table(b as u8)
                            .get(&ctx.space_key)
                            .map(|f| &f.words)
                    });
                let prev_p: [Option<&FxHashMap<Box<str>, Option<ShapedWord>>>; 8] =
                    std::array::from_fn(|b| {
                        cache
                            .previous
                            .table(b as u8)
                            .get(&ctx.space_key)
                            .map(|f| &f.words)
                    });
                let (cur_e, prev_e) = if ctx.use_linear {
                    (
                        std::array::from_fn(|b| {
                            cache
                                .current
                                .table(b as u8)
                                .get(&ctx.exact_key)
                                .map(|f| &f.words)
                        }),
                        std::array::from_fn(|b| {
                            cache
                                .previous
                                .table(b as u8)
                                .get(&ctx.exact_key)
                                .map(|f| &f.words)
                        }),
                    )
                } else {
                    ([None; 8], [None; 8])
                };

                if cur_p.iter().any(Option::is_some)
                    || prev_p.iter().any(Option::is_some)
                    || cur_e.iter().any(Option::is_some)
                    || prev_e.iter().any(Option::is_some)
                {
                    let mut resolved = SmallVec::<[&ShapedWord; 32]>::new();
                    let mut all_hit = true;
                    let mut all_primary = true;
                    let mut total_word_glyphs = 0usize;
                    let mut total_word_bytes = 0usize;

                    for (word_ix, span) in plan.words.iter().enumerate() {
                        let word_str = &ctx.text[span.start..span.end];
                        total_word_bytes += word_str.len();
                        let bucket = span.cache_bucket();
                        let b = usize::from(bucket);
                        let entry = if let Some(entry) = cur_p[b].and_then(|m| m.get(word_str)) {
                            Some((entry, false, ctx.space_key))
                        } else if let Some(entry) = prev_p[b].and_then(|m| m.get(word_str)) {
                            Some((entry, true, ctx.space_key))
                        } else if ctx.use_linear {
                            if let Some(entry) = cur_e[b].and_then(|m| m.get(word_str)) {
                                Some((entry, false, ctx.exact_key))
                            } else if let Some(entry) = prev_e[b].and_then(|m| m.get(word_str)) {
                                Some((entry, true, ctx.exact_key))
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        match entry {
                            Some((None, _, _)) => {
                                return WordLayoutOutcome::Skipped;
                            }
                            Some((Some(shaped), from_prev, hit_key))
                                if shaped.matches_context(
                                    span.has_left_space,
                                    span.has_right_space,
                                    stored_space.boundary_context_sensitive,
                                ) =>
                            {
                                hit_count += 1;
                                if from_prev {
                                    to_promote.push((hit_key, bucket, word_str));
                                }
                                if all_hit {
                                    total_word_glyphs += shaped.glyphs.len();
                                    all_primary &= shaped.is_primary();
                                    resolved.push(shaped);
                                }
                            }
                            _ => {
                                all_hit = false;
                                missing_bytes += word_str.len();
                                has_missing_cross |= span.cross_mask != 0;
                                missing_indices.push(word_ix);
                            }
                        }
                    }

                    if all_hit {
                        let space = stored_space.scaled(ctx.linear_scale);
                        let space_count = ctx.text.len() - total_word_bytes;
                        let layout = assemble_bidi_line_from_words(
                            ctx,
                            space,
                            &plan,
                            all_primary,
                            total_word_glyphs + space_count,
                            |ix| {
                                let w = resolved[ix];
                                (
                                    w,
                                    if ctx.use_linear && w.is_primary() {
                                        ctx.linear_scale
                                    } else {
                                        1.0
                                    },
                                )
                            },
                        );
                        drop(resolved);
                        drop(cache);
                        if !to_promote.is_empty()
                            && let Some(mut cache) = self.0.try_write()
                        {
                            cache.promote_from_previous_bucket(&to_promote);
                        }
                        return WordLayoutOutcome::LaidOut(layout);
                    }
                }
            }
        }

        let sized_font = sized_fonts.get(ctx.font_id, ctx.font_size, || {
            state.read().fonts[ctx.font_id.0].font.native_font()
        });

        // Phase 2: Partial hit — shape only deduplicated missing directional words.
        // Lines containing any bidi-split token or any missing word adjacent to an
        // opposite-direction space fall through to Phase 3 so Core Text shapes the full line
        // with exact cross-direction space kerning in both LTR and RTL paragraph directions.
        let cached_bytes = ctx.text.len().saturating_sub(missing_bytes);
        if !has_split
            && !has_missing_cross
            && hit_count > 0
            && cached_bytes >= MIN_CACHED_BYTES_FOR_PARTIAL
            && missing_bytes * 2 < ctx.text.len()
            && let Some(SpaceMetricsEntry::Supported(stored_space)) = cached_space
            && let Some(layout) = self.layout_bidi_partial_hit(
                state,
                ctx,
                BidiPartialHit {
                    sized_font: &sized_font,
                    space: stored_space.scaled(ctx.linear_scale),
                    plan: &plan,
                    missing_indices: &missing_indices,
                    to_promote: &to_promote,
                },
            )
        {
            return WordLayoutOutcome::LaidOut(layout);
        }

        // Phase 3: Whole-line shaping and self-verifying bidi harvesting.
        self.layout_bidi_whole_line_and_harvest(state, ctx, &sized_font, cached_space, &plan)
    }

    fn layout_bidi_partial_hit(
        &self,
        state: &RwLock<AppleTextSystemState>,
        ctx: BidiLineContext<'_>,
        hit: BidiPartialHit<'_>,
    ) -> Option<LineLayout> {
        let BidiPartialHit {
            sized_font,
            space,
            plan,
            missing_indices,
            to_promote,
        } = hit;
        // Shape deduplicated missing words in compact same-direction batches.
        // Each tuple: `(word_str, is_rtl, has_left_space, has_right_space, repeated_in_line)`.
        let mut unique_misses = SmallVec::<[(&str, bool, bool, bool, bool); 16]>::new();
        let mut miss_to_unique = SmallVec::<[usize; 16]>::with_capacity(missing_indices.len());

        for &word_ix in missing_indices {
            let span = plan.words[word_ix];
            if span.is_split || span.cross_mask != 0 {
                return None;
            }
            let word_str = &ctx.text[span.start..span.end];
            if let Some(pos) = unique_misses.iter().position(|&(w, rtl, l, r, _)| {
                w == word_str
                    && rtl == span.is_rtl
                    && l == span.has_left_space
                    && r == span.has_right_space
            }) {
                unique_misses[pos].4 = true;
                miss_to_unique.push(pos);
            } else {
                let mut repeated = false;
                for entry in &mut unique_misses {
                    if entry.0 == word_str && entry.1 == span.is_rtl {
                        entry.4 = true;
                        repeated = true;
                    }
                }
                let pos = unique_misses.len();
                unique_misses.push((
                    word_str,
                    span.is_rtl,
                    span.has_left_space,
                    span.has_right_space,
                    repeated,
                ));
                miss_to_unique.push(pos);
            }
        }

        // Partition unique misses into LTR and RTL batches; bail out if a single direction has
        // incompatible edge contexts (e.g. two distinct `!has_left_space` words).
        let mut fresh_words: SmallVec<[Option<ShapedWord>; 16]> =
            SmallVec::from_elem(None, unique_misses.len());

        for is_rtl in [false, true] {
            let mut left_edge: Option<usize> = None;
            let mut right_edge: Option<usize> = None;
            let mut solo_edge: Option<usize> = None;
            let mut middles = SmallVec::<[usize; 16]>::new();

            for (u_ix, &(_, rtl, has_left, has_right, _)) in unique_misses.iter().enumerate() {
                if rtl != is_rtl {
                    continue;
                }
                match (has_left, has_right) {
                    (false, false) => {
                        if solo_edge.is_some() {
                            return None;
                        }
                        solo_edge = Some(u_ix);
                    }
                    (false, true) => {
                        if left_edge.is_some() {
                            return None;
                        }
                        left_edge = Some(u_ix);
                    }
                    (true, false) => {
                        if right_edge.is_some() {
                            return None;
                        }
                        right_edge = Some(u_ix);
                    }
                    (true, true) => middles.push(u_ix),
                }
            }

            if let Some(u_ix) = solo_edge {
                if left_edge.is_some() || right_edge.is_some() || !middles.is_empty() {
                    return None;
                }
                let word_str = unique_misses[u_ix].0;
                if is_rtl && !word_str.chars().any(is_strong_rtl_char) {
                    return None;
                }
                let word_is_ascii = word_str.is_ascii();
                let line = shape_single_font_line(word_str, word_is_ascii, sized_font);
                let (raw, _) = extract_word_cache_glyphs(
                    state,
                    ctx.font_id,
                    ctx.font_size,
                    sized_font,
                    &line,
                    word_str,
                    word_is_ascii,
                    true,
                    is_rtl,
                )?;
                let line_width = line.get_typographic_bounds().width;
                let shaped = harvest_bidi_word_range(
                    &raw,
                    0,
                    raw.len(),
                    ctx.font_id,
                    line_width,
                    Some(space),
                    VisualWord {
                        start: 0,
                        end: word_str.len(),
                        is_rtl,
                        is_split: false,
                        has_left_space: false,
                        has_right_space: false,
                        cross_mask: 0,
                    },
                )?;
                fresh_words[u_ix] = Some(shaped);
                continue;
            }

            let mut ordered = SmallVec::<[usize; 16]>::new();
            if let Some(u_ix) = left_edge {
                ordered.push(u_ix);
            }
            ordered.extend(middles);
            if let Some(u_ix) = right_edge {
                ordered.push(u_ix);
            }
            if ordered.is_empty() {
                continue;
            }

            // Build `batch_text` in logical order so visual left-to-right order matches `ordered`.
            let visual_leading_space = unique_misses[ordered[0]].2;
            let visual_trailing_space = unique_misses[*ordered.last().unwrap()].3;
            let needs_rtl_anchor = is_rtl
                && !ordered
                    .iter()
                    .any(|&u_ix| unique_misses[u_ix].0.chars().any(is_strong_rtl_char));
            let batch_cap: usize = 8 + ordered
                .iter()
                .map(|&u_ix| unique_misses[u_ix].0.len() + 1)
                .sum::<usize>();
            let mut batch_text = String::with_capacity(batch_cap);
            let mut batch_visual_words = SmallVec::<[(usize, VisualWord); 16]>::new();
            // When `needs_rtl_anchor`, place `plan.rtl_anchor` on whichever side already has a
            // space so Core Text sets paragraph base direction to RTL without adding a new edge.
            let mut anchor_on_visual_left: Option<(usize, usize)> = None;
            let mut anchor_on_visual_right: Option<(usize, usize)> = None;

            if !is_rtl {
                if visual_leading_space {
                    batch_text.push(' ');
                }
                for (pos, &u_ix) in ordered.iter().enumerate() {
                    let (word_str, _, has_left, has_right, _) = unique_misses[u_ix];
                    let start = batch_text.len();
                    batch_text.push_str(word_str);
                    let end = batch_text.len();
                    if pos + 1 < ordered.len() || visual_trailing_space {
                        batch_text.push(' ');
                    }
                    batch_visual_words.push((
                        u_ix,
                        VisualWord {
                            start,
                            end,
                            is_rtl: false,
                            is_split: false,
                            has_left_space: has_left,
                            has_right_space: has_right,
                            cross_mask: 0,
                        },
                    ));
                }
            } else {
                // In RTL, logical start is visual right and logical end is visual left.
                if visual_trailing_space {
                    if needs_rtl_anchor && !visual_leading_space {
                        let a_start = batch_text.len();
                        batch_text.push(plan.rtl_anchor);
                        anchor_on_visual_right = Some((a_start, batch_text.len()));
                    }
                    batch_text.push(' ');
                }
                let mut logical_spans = SmallVec::<[(usize, VisualWord); 16]>::new();
                for (pos, &u_ix) in ordered.iter().rev().enumerate() {
                    let (word_str, _, has_left, has_right, _) = unique_misses[u_ix];
                    let start = batch_text.len();
                    batch_text.push_str(word_str);
                    let end = batch_text.len();
                    if pos + 1 < ordered.len() || visual_leading_space {
                        batch_text.push(' ');
                    }
                    logical_spans.push((
                        u_ix,
                        VisualWord {
                            start,
                            end,
                            is_rtl: true,
                            is_split: false,
                            has_left_space: has_left,
                            has_right_space: has_right,
                            cross_mask: 0,
                        },
                    ));
                }
                if needs_rtl_anchor && visual_leading_space {
                    let a_start = batch_text.len();
                    batch_text.push(plan.rtl_anchor);
                    anchor_on_visual_left = Some((a_start, batch_text.len()));
                } else if needs_rtl_anchor && anchor_on_visual_right.is_none() {
                    return None;
                }
                logical_spans.reverse();
                batch_visual_words = logical_spans;
            }

            let batch_is_ascii = batch_text.is_ascii();
            let line = shape_single_font_line(&batch_text, batch_is_ascii, sized_font);
            let (raw, _) = extract_word_cache_glyphs(
                state,
                ctx.font_id,
                ctx.font_size,
                sized_font,
                &line,
                &batch_text,
                batch_is_ascii,
                true,
                is_rtl,
            )?;
            let line_width = line.get_typographic_bounds().width;

            // Walk `raw` sequentially in visual left-to-right order matching `batch_visual_words`.
            let mut raw_ix = 0usize;
            if let Some((a_start, a_end)) = anchor_on_visual_left {
                let start_ix = raw_ix;
                while raw_ix < raw.len()
                    && raw[raw_ix].index >= a_start
                    && raw[raw_ix].index < a_end
                {
                    raw_ix += 1;
                }
                if raw_ix == start_ix {
                    return None;
                }
            }
            if visual_leading_space {
                let sp = raw.get(raw_ix)?;
                if sp.font_id != ctx.font_id
                    || sp.is_emoji
                    || sp.id != space.space_glyph
                    || sp.y != 0.0
                {
                    return None;
                }
                raw_ix += 1;
            }
            for (pos, &(u_ix, span)) in batch_visual_words.iter().enumerate() {
                let start_ix = raw_ix;
                while raw_ix < raw.len()
                    && raw[raw_ix].index >= span.start
                    && raw[raw_ix].index < span.end
                {
                    raw_ix += 1;
                }
                let end_ix = raw_ix;
                let Some(shaped) = harvest_bidi_word_range(
                    &raw,
                    start_ix,
                    end_ix,
                    ctx.font_id,
                    line_width,
                    Some(space),
                    span,
                ) else {
                    let word_str = unique_misses[u_ix].0;
                    if !(is_rtl && !word_str.chars().any(is_strong_rtl_char))
                        && let Some(mut cache) = self.0.try_write()
                    {
                        cache.insert_word_bucket(ctx.exact_key, u8::from(is_rtl), word_str, None);
                    }
                    return None;
                };
                fresh_words[u_ix] = Some(shaped);
                if pos + 1 < batch_visual_words.len() || visual_trailing_space {
                    let sp = raw.get(raw_ix)?;
                    if sp.font_id != ctx.font_id
                        || sp.is_emoji
                        || sp.id != space.space_glyph
                        || sp.y != 0.0
                    {
                        return None;
                    }
                    raw_ix += 1;
                }
            }
            if let Some((a_start, a_end)) = anchor_on_visual_right {
                let start_ix = raw_ix;
                while raw_ix < raw.len()
                    && raw[raw_ix].index >= a_start
                    && raw[raw_ix].index < a_end
                {
                    raw_ix += 1;
                }
                if raw_ix == start_ix {
                    return None;
                }
            }
            if raw_ix != raw.len() {
                return None;
            }
        }

        let layout = {
            let cache = self.0.read();
            let cur_p: [Option<&FxHashMap<Box<str>, Option<ShapedWord>>>; 8] =
                std::array::from_fn(|b| {
                    cache
                        .current
                        .table(b as u8)
                        .get(&ctx.space_key)
                        .map(|f| &f.words)
                });
            let prev_p: [Option<&FxHashMap<Box<str>, Option<ShapedWord>>>; 8] =
                std::array::from_fn(|b| {
                    cache
                        .previous
                        .table(b as u8)
                        .get(&ctx.space_key)
                        .map(|f| &f.words)
                });
            let (cur_e, prev_e) = if ctx.use_linear {
                (
                    std::array::from_fn(|b| {
                        cache
                            .current
                            .table(b as u8)
                            .get(&ctx.exact_key)
                            .map(|f| &f.words)
                    }),
                    std::array::from_fn(|b| {
                        cache
                            .previous
                            .table(b as u8)
                            .get(&ctx.exact_key)
                            .map(|f| &f.words)
                    }),
                )
            } else {
                ([None; 8], [None; 8])
            };

            let mut resolved =
                SmallVec::<[(&ShapedWord, f64); 32]>::with_capacity(plan.words.len());
            let mut miss_cursor = 0usize;
            let mut all_primary = true;
            let mut total_word_glyphs = 0usize;
            let mut total_word_bytes = 0usize;

            for (word_ix, span) in plan.words.iter().enumerate() {
                let word_str = &ctx.text[span.start..span.end];
                total_word_bytes += word_str.len();
                let (word_ref, word_scale) = if miss_cursor < missing_indices.len()
                    && missing_indices[miss_cursor] == word_ix
                {
                    let u_ix = miss_to_unique[miss_cursor];
                    miss_cursor += 1;
                    (fresh_words[u_ix].as_ref()?, 1.0)
                } else {
                    let b = usize::from(span.cache_bucket());
                    let (cached, scale) = cur_p[b]
                        .and_then(|m| m.get(word_str))
                        .or_else(|| prev_p[b].and_then(|m| m.get(word_str)))
                        .map(|entry| (entry, ctx.linear_scale))
                        .or_else(|| {
                            cur_e[b]
                                .and_then(|m| m.get(word_str))
                                .or_else(|| prev_e[b].and_then(|m| m.get(word_str)))
                                .map(|entry| (entry, 1.0))
                        })?;
                    let cached = cached.as_ref()?;
                    if !cached.matches_context(
                        span.has_left_space,
                        span.has_right_space,
                        space.boundary_context_sensitive,
                    ) {
                        return None;
                    }
                    (cached, scale)
                };
                total_word_glyphs += word_ref.glyphs.len();
                all_primary &= word_ref.is_primary();
                resolved.push((word_ref, word_scale));
            }

            let space_count = ctx.text.len() - total_word_bytes;
            assemble_bidi_line_from_words(
                ctx,
                space,
                plan,
                all_primary,
                total_word_glyphs + space_count,
                |ix| resolved[ix],
            )
        };

        if let Some(mut cache) = self.0.try_write() {
            if !to_promote.is_empty() {
                cache.promote_from_previous_bucket(to_promote);
            }
            let inv_scale = 1.0 / ctx.linear_scale;
            for ((word_str, is_rtl, _, _, repeated_in_line), shaped) in
                unique_misses.into_iter().zip(fresh_words)
            {
                let Some(shaped) = shaped else {
                    continue;
                };
                if word_str.len() > MAX_CACHED_WORD_BYTES {
                    continue;
                }
                if is_rtl && !word_str.chars().any(is_strong_rtl_char) {
                    continue;
                }
                let bucket = u8::from(is_rtl);
                let (target_key, shaped) = if ctx.use_linear && shaped.is_primary() {
                    (ctx.space_key, shaped.normalized(inv_scale))
                } else {
                    (ctx.exact_key, shaped)
                };
                if cache.contains_word_bucket(target_key, bucket, word_str)
                    || repeated_in_line
                    || cache.record_seen_bucket(target_key, bucket, word_str)
                {
                    cache.insert_word_bucket(target_key, bucket, word_str, Some(shaped));
                }
            }
        }

        Some(layout)
    }

    fn layout_bidi_whole_line_and_harvest(
        &self,
        state: &RwLock<AppleTextSystemState>,
        ctx: BidiLineContext<'_>,
        sized_font: &CTFont,
        mut cached_space: Option<SpaceMetricsEntry>,
        plan: &BidiVisualPlan,
    ) -> WordLayoutOutcome {
        let line = shape_single_font_line(ctx.text, false, sized_font);
        let Some((raw, all_primary)) = extract_word_cache_glyphs(
            state,
            ctx.font_id,
            ctx.font_size,
            sized_font,
            &line,
            ctx.text,
            false,
            true,
            true,
        ) else {
            let utf16_len = ctx.text.encode_utf16().count() as CFIndex;
            return WordLayoutOutcome::FallbackLine {
                line,
                sized_font: sized_font.clone(),
                run_index: ctx.run_index,
                utf16_len,
                max_ascent: ctx.max_ascent,
                max_descent: ctx.max_descent,
            };
        };
        let line_width = line.get_typographic_bounds().width;

        let runs = if all_primary {
            if raw.is_empty() {
                Vec::new()
            } else {
                let mut shaped_glyphs = ShapedGlyphs::with_capacity(raw.len());
                for g in &raw {
                    shaped_glyphs.push(ShapedGlyph {
                        id: GlyphId(g.id as u32),
                        position: point(px(g.x as f32), px(g.y)),
                        index: g.index,
                        is_emoji: false,
                    });
                }
                vec![ShapedRun {
                    font_id: ctx.font_id,
                    glyphs: shaped_glyphs,
                }]
            }
        } else {
            let mut runs = Vec::<ShapedRun>::with_capacity(4);
            for g in &raw {
                let glyphs = match runs.last_mut() {
                    Some(run) if run.font_id == g.font_id => &mut run.glyphs,
                    _ => {
                        runs.push(ShapedRun {
                            font_id: g.font_id,
                            glyphs: ShapedGlyphs::with_capacity(raw.len()),
                        });
                        &mut runs.last_mut().unwrap().glyphs
                    }
                };
                glyphs.push(ShapedGlyph {
                    id: GlyphId(g.id as u32),
                    position: point(px(g.x as f32), px(g.y)),
                    index: g.index,
                    is_emoji: g.is_emoji,
                });
            }
            runs
        };
        let layout = LineLayout {
            runs,
            font_size: ctx.font_size,
            width: line_width.into(),
            ascent: ctx.max_ascent.into(),
            descent: ctx.max_descent.into(),
            len: ctx.text.len(),
        };

        // Map `raw` onto `plan` in visual left-to-right order; if Core Text's bidi order or
        // space positions differ in any way from `plan`, bail out without poisoning the cache.
        let Some(word_ranges) = map_bidi_raw_glyphs(&raw, plan) else {
            return WordLayoutOutcome::LaidOut(layout);
        };

        let mut to_harvest = SmallVec::<[(usize, (FontId, u32), u8); 16]>::new();
        let cached_support;
        if let Some(mut cache) = self.0.try_write() {
            if cached_space.is_none() {
                cached_space = cache.space_metrics.get(&ctx.space_key).copied();
            }
            if matches!(cached_space, Some(SpaceMetricsEntry::Unsupported)) {
                return WordLayoutOutcome::LaidOut(layout);
            }
            for (word_ix, &span) in plan.words.iter().enumerate() {
                let word_str = &ctx.text[span.start..span.end];
                if span.is_split || word_str.len() > MAX_CACHED_WORD_BYTES {
                    continue;
                }
                let (start_ix, end_ix) = word_ranges[word_ix];
                let bucket = span.cache_bucket();
                let target_key = if ctx.use_linear {
                    let is_primary = raw[start_ix..end_ix]
                        .iter()
                        .all(|g| g.font_id == ctx.font_id && !g.is_emoji);
                    if is_primary {
                        ctx.space_key
                    } else {
                        ctx.exact_key
                    }
                } else {
                    ctx.exact_key
                };
                if cache.contains_word_bucket(target_key, bucket, word_str)
                    || cache.record_seen_bucket(target_key, bucket, word_str)
                {
                    to_harvest.push((word_ix, target_key, bucket));
                }
            }
            if to_harvest.is_empty() {
                return WordLayoutOutcome::LaidOut(layout);
            }
            if let Some(SpaceMetricsEntry::Supported(stored_space)) = cached_space {
                let space = stored_space.scaled(ctx.linear_scale);
                if verify_bidi_spaces(&raw, ctx.font_id, space, line_width, plan) {
                    harvest_selected_bidi_words(
                        &mut cache,
                        ctx,
                        &BidiHarvestBatch {
                            plan,
                            word_ranges: &word_ranges,
                            to_harvest: &to_harvest,
                            raw: &raw,
                            line_width,
                            space,
                        },
                    );
                }
                return WordLayoutOutcome::LaidOut(layout);
            }
            cached_support = cache.font_support.get(&ctx.font_id).copied();
            if matches!(cached_support, Some(FontWordCacheSupport::Unsupported)) {
                cache.insert_space_metrics(ctx.space_key, SpaceMetricsEntry::Unsupported);
                return WordLayoutOutcome::LaidOut(layout);
            }
        } else {
            return WordLayoutOutcome::LaidOut(layout);
        }

        let space_glyph = state.read().fonts[ctx.font_id.0]
            .font
            .glyph_for_char(' ')
            .and_then(|gid| CGGlyph::try_from(gid).ok());
        let support = cached_support.unwrap_or_else(|| {
            let Some(space_glyph) = space_glyph else {
                return FontWordCacheSupport::Unsupported;
            };
            classify_font_word_cache_support(sized_font, space_glyph, ctx.has_custom_features)
        });
        let computed = match (support, space_glyph) {
            (FontWordCacheSupport::Unsupported, _) | (_, None) => SpaceMetricsEntry::Unsupported,
            (support, Some(space_glyph)) => compute_space_metrics(
                state,
                ctx.font_id,
                ctx.font_size,
                sized_font,
                space_glyph,
                support == FontWordCacheSupport::BoundarySensitive,
            ),
        };
        let stored_entry = match computed {
            SpaceMetricsEntry::Supported(space) if ctx.use_linear => {
                SpaceMetricsEntry::Supported(space.scaled(1.0 / ctx.linear_scale))
            }
            other => other,
        };
        if let Some(mut cache) = self.0.try_write() {
            cache.font_support.entry(ctx.font_id).or_insert(support);
            cache.insert_space_metrics(ctx.space_key, stored_entry);
            if let SpaceMetricsEntry::Supported(space) = computed
                && verify_bidi_spaces(&raw, ctx.font_id, space, line_width, plan)
            {
                harvest_selected_bidi_words(
                    &mut cache,
                    ctx,
                    &BidiHarvestBatch {
                        plan,
                        word_ranges: &word_ranges,
                        to_harvest: &to_harvest,
                        raw: &raw,
                        line_width,
                        space,
                    },
                );
            }
        }

        WordLayoutOutcome::LaidOut(layout)
    }

    #[cfg(test)]
    pub(crate) fn font_support(&self, font_id: FontId) -> Option<FontWordCacheSupport> {
        self.0.read().font_support.get(&font_id).copied()
    }

    #[cfg(test)]
    pub(crate) fn current_text_len(&self) -> usize {
        self.0.read().current.text_len
    }

    #[cfg(test)]
    pub(crate) fn previous_text_len(&self) -> usize {
        self.0.read().previous.text_len
    }

    #[cfg(test)]
    pub(crate) fn cached_font_size_count(&self) -> usize {
        self.0.read().current.fonts.len()
    }

    #[cfg(test)]
    pub(crate) fn space_metrics_count(&self) -> usize {
        self.0.read().space_metrics.len()
    }

    #[cfg(test)]
    pub(crate) fn is_word_cached(&self, font_id: FontId, font_size: Pixels, word: &str) -> bool {
        let exact_key = (font_id, f32::from(font_size).to_bits());
        let linear_key = (font_id, LINEAR_CACHE_SIZE_BITS);
        let cache = self.0.read();
        [&cache.current, &cache.previous]
            .into_iter()
            .any(|generation| {
                (0u8..8).any(|bucket| {
                    [linear_key, exact_key].into_iter().any(|key| {
                        generation
                            .table(bucket)
                            .get(&key)
                            .and_then(|f| f.words.get(word))
                            .is_some_and(Option::is_some)
                    })
                })
            })
    }
}

/// Verifies that `raw` matches `plan.tokens` in exact visual left-to-right order and returns the
/// `(start_ix, end_ix)` slice in `raw` for every word in `plan.words`.
fn map_bidi_raw_glyphs(
    raw: &[RawGlyph],
    plan: &BidiVisualPlan,
) -> Option<SmallVec<[(usize, usize); 32]>> {
    let mut ranges = SmallVec::<[(usize, usize); 32]>::from_elem((0, 0), plan.words.len());
    let mut raw_ix = 0usize;
    for &token in &plan.tokens {
        match token {
            VisualToken::Space { start, end, is_rtl } => {
                let count = end - start;
                if raw_ix + count > raw.len() {
                    return None;
                }
                for k in 0..count {
                    let expected_index = if is_rtl { end - 1 - k } else { start + k };
                    if raw[raw_ix + k].index != expected_index {
                        return None;
                    }
                }
                raw_ix += count;
            }
            VisualToken::Word(word_ix) => {
                let span = plan.words[word_ix];
                let start_ix = raw_ix;
                while raw_ix < raw.len()
                    && raw[raw_ix].index >= span.start
                    && raw[raw_ix].index < span.end
                {
                    raw_ix += 1;
                }
                if raw_ix == start_ix {
                    return None;
                }
                ranges[word_ix] = (start_ix, raw_ix);
            }
        }
    }
    (raw_ix == raw.len()).then_some(ranges)
}

/// Verifies that every space run in `raw` uses the primary font's `space_glyph` at `y == 0` with
/// exact `multi_space_step` and (for leading/trailing line-edge spaces) exact `space_width`.
fn verify_bidi_spaces(
    raw: &[RawGlyph],
    primary_font_id: FontId,
    space: SpaceMetrics,
    line_width: f64,
    plan: &BidiVisualPlan,
) -> bool {
    let mut raw_ix = 0usize;
    for (tok_ix, &token) in plan.tokens.iter().enumerate() {
        match token {
            VisualToken::Space { start, end, .. } => {
                let count = end - start;
                if raw_ix + count > raw.len() {
                    return false;
                }
                if tok_ix == 0 && raw[raw_ix].x.abs() > METRIC_TOLERANCE {
                    return false;
                }
                for k in 0..count {
                    let g = &raw[raw_ix + k];
                    if g.font_id != primary_font_id
                        || g.is_emoji
                        || g.id != space.space_glyph
                        || g.y != 0.0
                    {
                        return false;
                    }
                    if k > 0
                        && ((g.x - raw[raw_ix + k - 1].x) - space.multi_space_step).abs()
                            > METRIC_TOLERANCE
                    {
                        return false;
                    }
                }
                if tok_ix + 1 == plan.tokens.len()
                    && ((line_width - raw[raw_ix + count - 1].x) - space.space_width).abs()
                        > METRIC_TOLERANCE
                {
                    return false;
                }
                raw_ix += count;
            }
            VisualToken::Word(word_ix) => {
                let span = plan.words[word_ix];
                while raw_ix < raw.len()
                    && raw[raw_ix].index >= span.start
                    && raw[raw_ix].index < span.end
                {
                    raw_ix += 1;
                }
            }
        }
    }
    true
}

fn harvest_bidi_word_range(
    raw: &[RawGlyph],
    start_ix: usize,
    end_ix: usize,
    primary_font_id: FontId,
    line_width: f64,
    space: Option<SpaceMetrics>,
    span: VisualWord,
) -> Option<ShapedWord> {
    if start_ix >= end_ix || end_ix > raw.len() || span.end - span.start > u16::MAX as usize {
        return None;
    }
    let word_origin = raw[start_ix].x;

    let left_space_kern = if span.has_left_space {
        let space = space?;
        let prev = start_ix.checked_sub(1).and_then(|ix| raw.get(ix))?;
        if prev.font_id != primary_font_id
            || prev.is_emoji
            || prev.id != space.space_glyph
            || prev.y != 0.0
        {
            return None;
        }
        word_origin - prev.x - space.space_width
    } else {
        if start_ix == 0 && word_origin != 0.0 {
            return None;
        }
        f64::NAN
    };

    let (width_before_space, width_end) = if span.has_right_space {
        let space = space?;
        let next = raw.get(end_ix)?;
        if next.font_id != primary_font_id
            || next.is_emoji
            || next.id != space.space_glyph
            || next.y != 0.0
        {
            return None;
        }
        (next.x - word_origin, f64::NAN)
    } else if end_ix == raw.len() {
        (f64::NAN, line_width - word_origin)
    } else {
        (f64::NAN, raw[end_ix].x - word_origin)
    };

    let word_slice = &raw[start_ix..end_ix];
    let mut run_segments = SmallVec::<[(FontId, bool, u16); 4]>::new();
    for g in word_slice {
        match run_segments.last_mut() {
            Some((fid, is_emoji, count))
                if *fid == g.font_id && *is_emoji == g.is_emoji && *count < u16::MAX =>
            {
                *count += 1;
            }
            _ => run_segments.push((g.font_id, g.is_emoji, 1)),
        }
    }
    let fallback_runs = match run_segments.as_slice() {
        [(fid, false, _)] if *fid == primary_font_id => None,
        [(fid, is_emoji, _)] => Some(Box::new(WordFallbackRuns::Uniform {
            font_id: *fid,
            is_emoji: *is_emoji,
        })),
        _ => Some(Box::new(WordFallbackRuns::Mixed(
            run_segments.into_boxed_slice(),
        ))),
    };

    let glyphs: Box<[ShapedWordGlyph]> = word_slice
        .iter()
        .map(|g| ShapedWordGlyph {
            id: g.id,
            index: (g.index - span.start) as u16,
            x: g.x - word_origin,
            y: g.y,
        })
        .collect();

    Some(ShapedWord {
        glyphs,
        fallback_runs,
        left_space_kern,
        width_before_space,
        width_end,
        observed_contexts: context_bit(span.has_left_space, span.has_right_space),
    })
}

#[derive(Clone, Copy)]
struct BidiLineContext<'a> {
    font_id: FontId,
    has_custom_features: bool,
    run_index: usize,
    space_key: (FontId, u32),
    exact_key: (FontId, u32),
    use_linear: bool,
    linear_scale: f64,
    font_size: Pixels,
    max_ascent: f32,
    max_descent: f32,
    text: &'a str,
}

struct BidiPartialHit<'a> {
    sized_font: &'a CTFont,
    space: SpaceMetrics,
    plan: &'a BidiVisualPlan,
    missing_indices: &'a [usize],
    to_promote: &'a [((FontId, u32), u8, &'a str)],
}

struct BidiHarvestBatch<'a> {
    plan: &'a BidiVisualPlan,
    word_ranges: &'a [(usize, usize)],
    to_harvest: &'a [(usize, (FontId, u32), u8)],
    raw: &'a [RawGlyph],
    line_width: f64,
    space: SpaceMetrics,
}

fn harvest_selected_bidi_words(
    cache: &mut ShapedWordCacheState,
    ctx: BidiLineContext<'_>,
    batch: &BidiHarvestBatch<'_>,
) {
    let inv_scale = 1.0 / ctx.linear_scale;
    for &(word_ix, target_key, bucket) in batch.to_harvest {
        let span = batch.plan.words[word_ix];
        let word_str = &ctx.text[span.start..span.end];
        let already_covered = cache
            .current
            .table(bucket)
            .get(&target_key)
            .and_then(|f| f.words.get(word_str))
            .is_some_and(|slot| {
                slot.as_ref().is_none_or(|w| {
                    w.matches_context(
                        span.has_left_space,
                        span.has_right_space,
                        batch.space.boundary_context_sensitive,
                    )
                })
            });
        if already_covered {
            continue;
        }
        let (start_ix, end_ix) = batch.word_ranges[word_ix];
        let word = harvest_bidi_word_range(
            batch.raw,
            start_ix,
            end_ix,
            ctx.font_id,
            batch.line_width,
            Some(batch.space),
            span,
        )
        .map(|w| {
            if ctx.use_linear && target_key == ctx.space_key && w.is_primary() {
                w.normalized(inv_scale)
            } else {
                w
            }
        });
        cache.insert_word_bucket(target_key, bucket, word_str, word);
    }
}

fn assemble_bidi_line_from_words<'a>(
    ctx: BidiLineContext<'_>,
    space: SpaceMetrics,
    plan: &BidiVisualPlan,
    all_primary: bool,
    total_glyphs: usize,
    mut get_word: impl FnMut(usize) -> (&'a ShapedWord, f64),
) -> LineLayout {
    let mut x = 0.0f64;
    let space_glyph_id = GlyphId(space.space_glyph as u32);

    if all_primary {
        let mut glyphs = ShapedGlyphs::with_capacity(total_glyphs);
        for &token in &plan.tokens {
            match token {
                VisualToken::Space { start, end, is_rtl } => {
                    let count = end - start;
                    for k in 0..count {
                        glyphs.push(ShapedGlyph {
                            id: space_glyph_id,
                            position: point(px(x as f32), px(space.space_y)),
                            index: if is_rtl { end - 1 - k } else { start + k },
                            is_emoji: false,
                        });
                        x += if k + 1 < count {
                            space.multi_space_step
                        } else {
                            space.space_width
                        };
                    }
                }
                VisualToken::Word(word_ix) => {
                    let span = plan.words[word_ix];
                    let (word, scale) = get_word(word_ix);
                    if span.has_left_space {
                        x += word.left_space_kern * scale;
                    }
                    let scale_f32 = scale as f32;
                    for g in word.glyphs.iter() {
                        glyphs.push(ShapedGlyph {
                            id: GlyphId(g.id as u32),
                            position: point(px(g.x.mul_add(scale, x) as f32), px(g.y * scale_f32)),
                            index: span.start + usize::from(g.index),
                            is_emoji: false,
                        });
                    }
                    x += (if span.has_right_space {
                        word.width_before_space
                    } else {
                        word.width_end
                    }) * scale;
                }
            }
        }
        let runs = if glyphs.is_empty() {
            Vec::new()
        } else {
            vec![ShapedRun {
                font_id: ctx.font_id,
                glyphs,
            }]
        };
        return LineLayout {
            runs,
            font_size: ctx.font_size,
            width: x.into(),
            ascent: ctx.max_ascent.into(),
            descent: ctx.max_descent.into(),
            len: ctx.text.len(),
        };
    }

    let mut runs = Vec::<ShapedRun>::with_capacity(4);

    fn push_run_glyphs(
        runs: &mut Vec<ShapedRun>,
        run_font_id: FontId,
        extra: usize,
    ) -> &mut ShapedGlyphs {
        if runs.last().is_none_or(|run| run.font_id != run_font_id) {
            runs.push(ShapedRun {
                font_id: run_font_id,
                glyphs: ShapedGlyphs::with_capacity(extra),
            });
        }
        &mut runs.last_mut().unwrap().glyphs
    }

    for &token in &plan.tokens {
        match token {
            VisualToken::Space { start, end, is_rtl } => {
                let count = end - start;
                let glyphs = push_run_glyphs(&mut runs, ctx.font_id, count);
                for k in 0..count {
                    glyphs.push(ShapedGlyph {
                        id: space_glyph_id,
                        position: point(px(x as f32), px(space.space_y)),
                        index: if is_rtl { end - 1 - k } else { start + k },
                        is_emoji: false,
                    });
                    x += if k + 1 < count {
                        space.multi_space_step
                    } else {
                        space.space_width
                    };
                }
            }
            VisualToken::Word(word_ix) => {
                let span = plan.words[word_ix];
                let (word, scale) = get_word(word_ix);
                if span.has_left_space {
                    x += word.left_space_kern * scale;
                }
                let scale_f32 = scale as f32;
                match word.fallback_runs.as_deref() {
                    None => {
                        let glyphs = push_run_glyphs(&mut runs, ctx.font_id, word.glyphs.len());
                        for g in word.glyphs.iter() {
                            glyphs.push(ShapedGlyph {
                                id: GlyphId(g.id as u32),
                                position: point(
                                    px(g.x.mul_add(scale, x) as f32),
                                    px(g.y * scale_f32),
                                ),
                                index: span.start + usize::from(g.index),
                                is_emoji: false,
                            });
                        }
                    }
                    Some(WordFallbackRuns::Uniform {
                        font_id: run_font_id,
                        is_emoji,
                    }) => {
                        let glyphs = push_run_glyphs(&mut runs, *run_font_id, word.glyphs.len());
                        for g in word.glyphs.iter() {
                            glyphs.push(ShapedGlyph {
                                id: GlyphId(g.id as u32),
                                position: point(
                                    px(g.x.mul_add(scale, x) as f32),
                                    px(g.y * scale_f32),
                                ),
                                index: span.start + usize::from(g.index),
                                is_emoji: *is_emoji,
                            });
                        }
                    }
                    Some(WordFallbackRuns::Mixed(segments)) => {
                        let mut offset = 0usize;
                        for &(run_font_id, is_emoji, count) in segments.iter() {
                            let count = usize::from(count);
                            let glyphs = push_run_glyphs(&mut runs, run_font_id, count);
                            for g in &word.glyphs[offset..offset + count] {
                                glyphs.push(ShapedGlyph {
                                    id: GlyphId(g.id as u32),
                                    position: point(
                                        px(g.x.mul_add(scale, x) as f32),
                                        px(g.y * scale_f32),
                                    ),
                                    index: span.start + usize::from(g.index),
                                    is_emoji,
                                });
                            }
                            offset += count;
                        }
                    }
                }
                x += (if span.has_right_space {
                    word.width_before_space
                } else {
                    word.width_end
                }) * scale;
            }
        }
    }

    LineLayout {
        runs,
        font_size: ctx.font_size,
        width: x.into(),
        ascent: ctx.max_ascent.into(),
        descent: ctx.max_descent.into(),
        len: ctx.text.len(),
    }
}

#[allow(clippy::too_many_arguments)]
fn harvest_selected_words(
    cache: &mut ShapedWordCacheState,
    primary_font_id: FontId,
    space_key: (FontId, u32),
    use_linear: bool,
    linear_scale: f64,
    text: &str,
    words: &[WordSpan],
    to_harvest: &[(usize, (FontId, u32))],
    raw: &[RawGlyph],
    line_width: f64,
    space: SpaceMetrics,
) {
    let mut raw_cursor = 0usize;
    let inv_scale = 1.0 / linear_scale;
    for &(word_ix, target_key) in to_harvest {
        let span = words[word_ix];
        let word_str = &text[span.start..span.end];
        let already_covered = cache
            .current
            .fonts
            .get(&target_key)
            .and_then(|f| f.words.get(word_str))
            .is_some_and(|slot| {
                slot.as_ref().is_none_or(|w| {
                    w.matches_context(
                        span.has_left_space,
                        span.has_right_space,
                        space.boundary_context_sensitive,
                    )
                })
            });
        if already_covered {
            continue;
        }
        while raw_cursor < raw.len() && raw[raw_cursor].index < span.start {
            raw_cursor += 1;
        }
        let word = harvest_word_at(
            raw,
            raw_cursor,
            primary_font_id,
            line_width,
            Some(space),
            span,
        )
        .map(|w| {
            if use_linear && target_key == space_key && w.is_primary() {
                w.normalized(inv_scale)
            } else {
                w
            }
        });
        cache.insert_word(target_key, word_str, word);
    }
}

#[derive(Clone, Copy)]
struct RawGlyph {
    id: CGGlyph,
    font_id: FontId,
    index: usize,
    x: f64,
    y: f32,
    is_emoji: bool,
}

/// Extracts all glyphs from a single-font `CTLine`, returning `None` if Core Text emitted a
/// missing/invalid/`LastResort` glyph, a disallowed RTL run or negative-x hanging space, or (when
/// `!allow_fallback`) a fallback font or color glyph. Also returns whether every extracted glyph
/// belongs to `primary_font_id` with `!is_emoji`.
#[allow(clippy::too_many_arguments)]
fn extract_word_cache_glyphs(
    state: &RwLock<AppleTextSystemState>,
    primary_font_id: FontId,
    font_size: Pixels,
    sized_font: &CTFont,
    line: &CTLine,
    text: &str,
    text_is_ascii: bool,
    allow_fallback: bool,
    allow_rtl: bool,
) -> Option<(SmallVec<[RawGlyph; 64]>, bool)> {
    let glyph_runs = line.glyph_runs();
    let mut raw = SmallVec::<[RawGlyph; 64]>::with_capacity(text.len());
    let mut all_primary = true;
    let mut hanging_space_x = 0.0f64;
    let mut typographic_x = 0.0f64;
    let mut space_run_mismatch = false;
    let mut converter = StringIndexConverter::new(text);
    let mut letter_starts: Option<Vec<usize>> = None;
    let mut fonts = state.read();

    for run in glyph_runs.into_iter() {
        let is_rtl = !text_is_ascii && is_right_to_left(&run);
        if is_rtl && !allow_rtl {
            return None;
        }
        let attributes = run.attributes()?;
        // SAFETY: `kCTFontAttributeName` is an immutable string constant exported by Core Text.
        let run_font = unsafe { attributes.find(kCTFontAttributeName) }?.downcast::<CTFont>()?;
        let run_font_id = if run_font == *sized_font {
            primary_font_id
        } else if allow_fallback {
            let (fallback_id, is_last_resort) = AppleTextSystemState::resolve_fallback_font(
                state,
                &mut fonts,
                Some(primary_font_id),
                font_size,
                run_font,
            );
            if is_last_resort {
                return None;
            }
            all_primary = false;
            fallback_id
        } else {
            return None;
        };

        let face_info = &fonts.fonts[run_font_id.0].face_info;
        let glyphs = run.glyphs();
        let positions = run.positions();
        let indices = run.string_indices();
        let run_start = raw.len();
        let mut prev_utf8_ix: Option<usize> = None;
        let mut strictly_increasing = true;
        let mut strictly_decreasing = true;
        let mut min_utf8_ix = usize::MAX;
        let mut max_utf8_ix = 0usize;

        for ((&gid, pos), &utf16_ix) in glyphs.iter().zip(positions.iter()).zip(indices.iter()) {
            if gid == 0 || gid == INVALID_GLYPH {
                return None;
            }
            let is_emoji = face_info.is_color_glyph(GlyphId(u32::from(gid)));
            if is_emoji {
                if !allow_fallback {
                    return None;
                }
                all_primary = false;
            }
            let utf16_ix = usize::try_from(utf16_ix).ok()?;
            let utf8_ix = if text_is_ascii {
                utf16_ix
            } else {
                converter.seek_utf16_ix(utf16_ix);
                converter.utf8_ix
            };
            if pos.x < hanging_space_x && text[utf8_ix..].starts_with(char::is_whitespace) {
                if !allow_rtl {
                    return None;
                }
                hanging_space_x = pos.x;
            }
            if let Some(prev) = prev_utf8_ix {
                if utf8_ix <= prev {
                    strictly_increasing = false;
                }
                if utf8_ix >= prev {
                    strictly_decreasing = false;
                }
            }
            prev_utf8_ix = Some(utf8_ix);
            min_utf8_ix = min_utf8_ix.min(utf8_ix);
            max_utf8_ix = max_utf8_ix.max(utf8_ix);
            raw.push(RawGlyph {
                id: gid,
                font_id: run_font_id,
                index: utf8_ix,
                x: pos.x,
                y: (-pos.y) as f32,
                is_emoji,
            });
        }

        if !text_is_ascii && raw.len() - run_start > 1 {
            let needs_join = if is_rtl {
                !strictly_decreasing || {
                    let max_end = text[max_utf8_ix..]
                        .chars()
                        .next()
                        .map_or(max_utf8_ix, |ch| max_utf8_ix + ch.len_utf8());
                    !text[min_utf8_ix..max_end]
                        .chars()
                        .all(is_standalone_grapheme_char)
                }
            } else {
                !strictly_increasing || run_span_may_join(text, min_utf8_ix, max_utf8_ix)
            };
            if needs_join {
                let starts = letter_starts
                    .get_or_insert_with(|| text.grapheme_indices(true).map(|(ix, _)| ix).collect());
                let mut temp: SmallVec<[ShapedGlyph; 32]> = raw[run_start..]
                    .iter()
                    .enumerate()
                    .map(|(slot, g)| ShapedGlyph {
                        id: GlyphId(slot as u32),
                        position: point(px(g.x as f32), px(g.y)),
                        index: g.index,
                        is_emoji: g.is_emoji,
                    })
                    .collect();
                join_clusters(text, starts, &mut temp, is_rtl);
                let original: SmallVec<[RawGlyph; 32]> = raw[run_start..].iter().copied().collect();
                for (dst, src) in raw[run_start..].iter_mut().zip(temp.iter()) {
                    let mut g = original[src.id.0 as usize];
                    g.index = src.index;
                    *dst = g;
                }
            }
        }
        if allow_rtl {
            // Some fonts (e.g. `InaiMathi`) report a `CTLine` typographic width that differs from
            // the sum of its `CTRun` advances or visual run origins. Detect any drift so cached
            // lines always match `CTLine::get_typographic_bounds().width` bit-for-bit.
            if let Some(first_raw) = raw.get(run_start)
                && first_raw.font_id == primary_font_id
                && text.as_bytes().get(first_raw.index) == Some(&b' ')
                && (first_raw.x - hanging_space_x - typographic_x).abs() > METRIC_TOLERANCE
            {
                space_run_mismatch = true;
            }
            typographic_x += run.get_typographic_bounds().width;
        }
    }
    if allow_rtl
        && (space_run_mismatch
            || (typographic_x - line.get_typographic_bounds().width).abs() > METRIC_TOLERANCE)
    {
        return None;
    }
    if hanging_space_x < 0.0 {
        let shift = -hanging_space_x;
        for g in &mut raw {
            g.x += shift;
        }
    }
    Some((raw, all_primary))
}

fn compute_space_metrics(
    state: &RwLock<AppleTextSystemState>,
    font_id: FontId,
    font_size: Pixels,
    sized_font: &CTFont,
    expected_space_glyph: CGGlyph,
    boundary_context_sensitive: bool,
) -> SpaceMetricsEntry {
    let one_line = shape_single_font_line(" ", true, sized_font);
    let Some((one_raw, _)) = extract_word_cache_glyphs(
        state, font_id, font_size, sized_font, &one_line, " ", true, false, false,
    ) else {
        return SpaceMetricsEntry::Unsupported;
    };
    if one_raw.len() != 1
        || one_raw[0].id != expected_space_glyph
        || one_raw[0].index != 0
        || one_raw[0].x != 0.0
        || one_raw[0].y != 0.0
    {
        return SpaceMetricsEntry::Unsupported;
    }
    let space_glyph = one_raw[0].id;
    let space_width = one_line.get_typographic_bounds().width;
    if !space_width.is_finite() || space_width <= 0.0 {
        return SpaceMetricsEntry::Unsupported;
    }

    let two_line = shape_single_font_line("  ", true, sized_font);
    let Some((two_raw, _)) = extract_word_cache_glyphs(
        state, font_id, font_size, sized_font, &two_line, "  ", true, false, false,
    ) else {
        return SpaceMetricsEntry::Unsupported;
    };
    if two_raw.len() != 2
        || two_raw[0].id != space_glyph
        || two_raw[1].id != space_glyph
        || two_raw[0].index != 0
        || two_raw[1].index != 1
        || two_raw[0].x != 0.0
        || two_raw[0].y != 0.0
        || two_raw[1].y != 0.0
    {
        return SpaceMetricsEntry::Unsupported;
    }
    let multi_space_step = two_raw[1].x;
    let two_width = two_line.get_typographic_bounds().width;
    if !multi_space_step.is_finite()
        || (two_width - (multi_space_step + space_width)).abs() > METRIC_TOLERANCE
    {
        return SpaceMetricsEntry::Unsupported;
    }

    SpaceMetricsEntry::Supported(SpaceMetrics {
        space_glyph,
        space_width,
        multi_space_step,
        space_y: one_raw[0].y,
        boundary_context_sensitive,
    })
}

fn harvest_single_word(
    raw: &[RawGlyph],
    primary_font_id: FontId,
    line_width: f64,
    space: Option<SpaceMetrics>,
    span: WordSpan,
) -> Option<ShapedWord> {
    let start_ix = raw.partition_point(|g| g.index < span.start);
    harvest_word_at(raw, start_ix, primary_font_id, line_width, space, span)
}

fn harvest_word_at(
    raw: &[RawGlyph],
    start_ix: usize,
    primary_font_id: FontId,
    line_width: f64,
    space: Option<SpaceMetrics>,
    span: WordSpan,
) -> Option<ShapedWord> {
    if span.end - span.start > u16::MAX as usize {
        return None;
    }
    let mut end_ix = start_ix;
    while end_ix < raw.len() && raw[end_ix].index < span.end {
        if raw[end_ix].index < span.start {
            return None;
        }
        end_ix += 1;
    }
    if start_ix == end_ix {
        return None;
    }
    if end_ix < raw.len() && raw[end_ix].index < span.end {
        return None;
    }

    let word_origin = raw[start_ix].x;

    let left_space_kern = if span.has_left_space {
        let space = space?;
        let prev = start_ix.checked_sub(1).and_then(|ix| raw.get(ix))?;
        if prev.font_id != primary_font_id
            || prev.is_emoji
            || prev.id != space.space_glyph
            || prev.index != span.start - 1
            || prev.y != 0.0
        {
            return None;
        }
        word_origin - prev.x - space.space_width
    } else {
        if start_ix != 0 || word_origin != 0.0 {
            return None;
        }
        f64::NAN
    };

    let (width_before_space, width_end) = if span.has_right_space {
        let space = space?;
        let next = raw.get(end_ix)?;
        if next.font_id != primary_font_id
            || next.is_emoji
            || next.id != space.space_glyph
            || next.index != span.end
            || next.y != 0.0
        {
            return None;
        }
        (next.x - word_origin, f64::NAN)
    } else {
        if end_ix != raw.len() {
            return None;
        }
        (f64::NAN, line_width - word_origin)
    };

    let word_slice = &raw[start_ix..end_ix];
    let mut run_segments = SmallVec::<[(FontId, bool, u16); 4]>::new();
    for g in word_slice {
        match run_segments.last_mut() {
            Some((fid, is_emoji, count))
                if *fid == g.font_id && *is_emoji == g.is_emoji && *count < u16::MAX =>
            {
                *count += 1;
            }
            _ => run_segments.push((g.font_id, g.is_emoji, 1)),
        }
    }
    let fallback_runs = match run_segments.as_slice() {
        [(fid, false, _)] if *fid == primary_font_id => None,
        [(fid, is_emoji, _)] => Some(Box::new(WordFallbackRuns::Uniform {
            font_id: *fid,
            is_emoji: *is_emoji,
        })),
        _ => Some(Box::new(WordFallbackRuns::Mixed(
            run_segments.into_boxed_slice(),
        ))),
    };

    let glyphs: Box<[ShapedWordGlyph]> = word_slice
        .iter()
        .map(|g| ShapedWordGlyph {
            id: g.id,
            index: (g.index - span.start) as u16,
            x: g.x - word_origin,
            y: g.y,
        })
        .collect();

    Some(ShapedWord {
        glyphs,
        fallback_runs,
        left_space_kern,
        width_before_space,
        width_end,
        observed_contexts: context_bit(span.has_left_space, span.has_right_space),
    })
}

fn assemble_only_spaces(
    font_id: FontId,
    font_size: Pixels,
    max_ascent: f32,
    max_descent: f32,
    space_count: usize,
    space: SpaceMetrics,
) -> LineLayout {
    let mut glyphs = ShapedGlyphs::with_capacity(space_count);
    let mut x = 0.0f64;
    for k in 0..space_count {
        glyphs.push(ShapedGlyph {
            id: GlyphId(space.space_glyph as u32),
            position: point(px(x as f32), px(space.space_y)),
            index: k,
            is_emoji: false,
        });
        x += if k + 1 < space_count {
            space.multi_space_step
        } else {
            space.space_width
        };
    }
    LineLayout {
        runs: vec![ShapedRun { font_id, glyphs }],
        font_size,
        width: x.into(),
        ascent: max_ascent.into(),
        descent: max_descent.into(),
        len: space_count,
    }
}

#[inline(always)]
fn push_spaces(
    glyphs: &mut ShapedGlyphs,
    space: SpaceMetrics,
    space_y: f32,
    scale: f64,
    byte_pos: usize,
    space_count: usize,
    x: &mut f64,
) {
    let glyph_id = GlyphId(space.space_glyph as u32);
    for k in 0..space_count {
        glyphs.push(ShapedGlyph {
            id: glyph_id,
            position: point(px((*x * scale) as f32), px(space_y)),
            index: byte_pos + k,
            is_emoji: false,
        });
        *x += if k + 1 < space_count {
            space.multi_space_step
        } else {
            space.space_width
        };
    }
}

#[allow(clippy::too_many_arguments)]
fn assemble_line_from_words<'a>(
    font_id: FontId,
    font_size: Pixels,
    max_ascent: f32,
    max_descent: f32,
    text_len: usize,
    stored_space: SpaceMetrics,
    space: SpaceMetrics,
    uniform_scale: f64,
    words: &[WordSpan],
    all_primary: bool,
    mut get_word: impl FnMut(usize) -> (&'a ShapedWord, f64),
    total_glyphs: usize,
) -> LineLayout {
    if all_primary {
        let mut glyphs = ShapedGlyphs::with_capacity(total_glyphs);
        let mut x = 0.0f64;
        let mut byte_pos = 0usize;

        if uniform_scale == 1.0 {
            for (word_ix, &span) in words.iter().enumerate() {
                if byte_pos < span.start {
                    push_spaces(
                        &mut glyphs,
                        space,
                        space.space_y,
                        1.0,
                        byte_pos,
                        span.start - byte_pos,
                        &mut x,
                    );
                }
                let (word, scale) = get_word(word_ix);
                if span.has_left_space {
                    x += word.left_space_kern * scale;
                }
                let scale_f32 = scale as f32;
                for g in word.glyphs.iter() {
                    glyphs.push(ShapedGlyph {
                        id: GlyphId(g.id as u32),
                        position: point(px(g.x.mul_add(scale, x) as f32), px(g.y * scale_f32)),
                        index: span.start + usize::from(g.index),
                        is_emoji: false,
                    });
                }
                x += (if span.has_right_space {
                    word.width_before_space
                } else {
                    word.width_end
                }) * scale;
                byte_pos = span.end;
            }
            if byte_pos < text_len {
                push_spaces(
                    &mut glyphs,
                    space,
                    space.space_y,
                    1.0,
                    byte_pos,
                    text_len - byte_pos,
                    &mut x,
                );
            }
        } else {
            let scale_f32 = uniform_scale as f32;
            let space_y = (f64::from(stored_space.space_y) * uniform_scale) as f32;
            for (word_ix, &span) in words.iter().enumerate() {
                if byte_pos < span.start {
                    push_spaces(
                        &mut glyphs,
                        stored_space,
                        space_y,
                        uniform_scale,
                        byte_pos,
                        span.start - byte_pos,
                        &mut x,
                    );
                }
                let (word, _) = get_word(word_ix);
                if span.has_left_space {
                    x += word.left_space_kern;
                }
                let word_x = x * uniform_scale;
                for g in word.glyphs.iter() {
                    glyphs.push(ShapedGlyph {
                        id: GlyphId(g.id as u32),
                        position: point(
                            px(g.x.mul_add(uniform_scale, word_x) as f32),
                            px(g.y * scale_f32),
                        ),
                        index: span.start + usize::from(g.index),
                        is_emoji: false,
                    });
                }
                x += if span.has_right_space {
                    word.width_before_space
                } else {
                    word.width_end
                };
                byte_pos = span.end;
            }
            if byte_pos < text_len {
                push_spaces(
                    &mut glyphs,
                    stored_space,
                    space_y,
                    uniform_scale,
                    byte_pos,
                    text_len - byte_pos,
                    &mut x,
                );
            }
            x *= uniform_scale;
        }

        return LineLayout {
            runs: vec![ShapedRun { font_id, glyphs }],
            font_size,
            width: x.into(),
            ascent: max_ascent.into(),
            descent: max_descent.into(),
            len: text_len,
        };
    }

    let mut runs = Vec::<ShapedRun>::with_capacity(4);
    let mut x = 0.0f64;
    let mut byte_pos = 0usize;

    fn push_run_glyphs(
        runs: &mut Vec<ShapedRun>,
        run_font_id: FontId,
        extra: usize,
    ) -> &mut ShapedGlyphs {
        if runs.last().is_none_or(|run| run.font_id != run_font_id) {
            runs.push(ShapedRun {
                font_id: run_font_id,
                glyphs: ShapedGlyphs::with_capacity(extra),
            });
        }
        &mut runs.last_mut().unwrap().glyphs
    }

    for (word_ix, &span) in words.iter().enumerate() {
        if byte_pos < span.start {
            let space_count = span.start - byte_pos;
            let glyphs = push_run_glyphs(&mut runs, font_id, space_count);
            push_spaces(
                glyphs,
                space,
                space.space_y,
                1.0,
                byte_pos,
                space_count,
                &mut x,
            );
        }
        let (word, scale) = get_word(word_ix);
        if span.has_left_space {
            x += word.left_space_kern * scale;
        }
        let scale_f32 = scale as f32;
        match word.fallback_runs.as_deref() {
            None => {
                let glyphs = push_run_glyphs(&mut runs, font_id, word.glyphs.len());
                for g in word.glyphs.iter() {
                    glyphs.push(ShapedGlyph {
                        id: GlyphId(g.id as u32),
                        position: point(px(g.x.mul_add(scale, x) as f32), px(g.y * scale_f32)),
                        index: span.start + usize::from(g.index),
                        is_emoji: false,
                    });
                }
            }
            Some(WordFallbackRuns::Uniform {
                font_id: run_font_id,
                is_emoji,
            }) => {
                let glyphs = push_run_glyphs(&mut runs, *run_font_id, word.glyphs.len());
                for g in word.glyphs.iter() {
                    glyphs.push(ShapedGlyph {
                        id: GlyphId(g.id as u32),
                        position: point(px(g.x.mul_add(scale, x) as f32), px(g.y * scale_f32)),
                        index: span.start + usize::from(g.index),
                        is_emoji: *is_emoji,
                    });
                }
            }
            Some(WordFallbackRuns::Mixed(segments)) => {
                let mut offset = 0usize;
                for &(run_font_id, is_emoji, count) in segments.iter() {
                    let count = usize::from(count);
                    let glyphs = push_run_glyphs(&mut runs, run_font_id, count);
                    for g in &word.glyphs[offset..offset + count] {
                        glyphs.push(ShapedGlyph {
                            id: GlyphId(g.id as u32),
                            position: point(px(g.x.mul_add(scale, x) as f32), px(g.y * scale_f32)),
                            index: span.start + usize::from(g.index),
                            is_emoji,
                        });
                    }
                    offset += count;
                }
            }
        }
        x += (if span.has_right_space {
            word.width_before_space
        } else {
            word.width_end
        }) * scale;
        byte_pos = span.end;
    }

    if byte_pos < text_len {
        let space_count = text_len - byte_pos;
        let glyphs = push_run_glyphs(&mut runs, font_id, space_count);
        push_spaces(
            glyphs,
            space,
            space.space_y,
            1.0,
            byte_pos,
            space_count,
            &mut x,
        );
    }

    LineLayout {
        runs,
        font_size,
        width: x.into(),
        ascent: max_ascent.into(),
        descent: max_descent.into(),
        len: text_len,
    }
}

/// Returns whether Core Text scales `font`'s glyph IDs and glyph coordinates strictly linearly
/// with font size (allowing unit-em caching across font sizes).
///
/// Rejects private system faces (PostScript names starting with `.`, such as `.SFNS-*`, which
/// apply optical sizing and size-dependent tracking), variable fonts (`fvar`/`avar`), AAT
/// tracking (`trak`), bitmap strike tables (`sbix`/`CBDT`/`CBLC`/`EBLC`/`EBDT`/`bloc`/`bdat`),
/// OpenType `FeatureVariations`, and any `GPOS` Device/VariationIndex adjustments.
pub(crate) fn font_scales_linearly(font: &CTFont) -> bool {
    let Some(name) = font.get_string_by_name_key(CTFontNameSpecifier::PostScript) else {
        return false;
    };
    if name.is_empty() || name.starts_with('.') {
        return false;
    }
    const NON_LINEAR_TABLES: [[u8; 4]; 10] = [
        *b"fvar", *b"avar", *b"trak", *b"sbix", *b"CBDT", *b"CBLC", *b"EBLC", *b"EBDT", *b"bloc",
        *b"bdat",
    ];
    for tag in NON_LINEAR_TABLES {
        if font.get_font_table(u32::from_be_bytes(tag)).is_some() {
            return false;
        }
    }
    if let Some(gsub) = font.get_font_table(u32::from_be_bytes(*b"GSUB"))
        && ot_has_feature_variations(gsub.bytes()) != Some(false)
    {
        return false;
    }
    if let Some(gpos) = font.get_font_table(u32::from_be_bytes(*b"GPOS"))
        && gpos_is_linearly_scalable(gpos.bytes()) != Some(true)
    {
        return false;
    }
    true
}

fn ot_has_feature_variations(bytes: &[u8]) -> Option<bool> {
    if u16_be(bytes, 0)? != 1 {
        return None;
    }
    let minor = u16_be(bytes, 2)?;
    Some(minor >= 1 && u32_be(bytes, 10)? != 0)
}

fn gpos_is_linearly_scalable(bytes: &[u8]) -> Option<bool> {
    const DEVICE_VALUE_MASK: u16 = 0x00F0;

    if ot_has_feature_variations(bytes)? {
        return Some(false);
    }
    let ll = bytes.get(usize::from(u16_be(bytes, 8)?)..)?;
    for lookup_ix in 0..usize::from(u16_be(ll, 0)?) {
        let lookup = ll.get(usize::from(u16_be(ll, 2 + lookup_ix * 2)?)..)?;
        let ltype = u16_be(lookup, 0)?;
        for s in 0..usize::from(u16_be(lookup, 4)?) {
            let mut sub = lookup.get(usize::from(u16_be(lookup, 6 + s * 2)?)..)?;
            let mut eff_type = ltype;
            if ltype == 9 {
                eff_type = u16_be(sub, 2)?;
                sub = sub.get(u32_be(sub, 4)? as usize..)?;
            }
            match eff_type {
                1 => {
                    if (u16_be(sub, 4)? & DEVICE_VALUE_MASK) != 0 {
                        return Some(false);
                    }
                }
                2 => {
                    if ((u16_be(sub, 4)? | u16_be(sub, 6)?) & DEVICE_VALUE_MASK) != 0 {
                        return Some(false);
                    }
                }
                3 => {
                    for i in 0..usize::from(u16_be(sub, 4)?) {
                        let entry = usize::from(u16_be(sub, 6 + i * 4)?);
                        let exit = usize::from(u16_be(sub, 8 + i * 4)?);
                        if !gpos_anchor_is_linear(sub, entry)? || !gpos_anchor_is_linear(sub, exit)?
                        {
                            return Some(false);
                        }
                    }
                }
                4 | 6 => {
                    let class_count = usize::from(u16_be(sub, 6)?);
                    let mark_array = sub.get(usize::from(u16_be(sub, 8)?)..)?;
                    let base_array = sub.get(usize::from(u16_be(sub, 10)?)..)?;
                    if !gpos_mark_array_is_linear(mark_array)?
                        || !gpos_anchor_matrix_is_linear(base_array, class_count)?
                    {
                        return Some(false);
                    }
                }
                5 => {
                    let class_count = usize::from(u16_be(sub, 6)?);
                    let mark_array = sub.get(usize::from(u16_be(sub, 8)?)..)?;
                    let lig_array = sub.get(usize::from(u16_be(sub, 10)?)..)?;
                    if !gpos_mark_array_is_linear(mark_array)? {
                        return Some(false);
                    }
                    for i in 0..usize::from(u16_be(lig_array, 0)?) {
                        let lig_attach =
                            lig_array.get(usize::from(u16_be(lig_array, 2 + i * 2)?)..)?;
                        if !gpos_anchor_matrix_is_linear(lig_attach, class_count)? {
                            return Some(false);
                        }
                    }
                }
                7 | 8 => {}
                _ => return None,
            }
        }
    }
    Some(true)
}

#[inline]
fn gpos_anchor_is_linear(base: &[u8], offset: usize) -> Option<bool> {
    if offset == 0 {
        return Some(true);
    }
    let format = u16_be(base, offset)?;
    Some(format == 1 || format == 2)
}

fn gpos_mark_array_is_linear(mark_array: &[u8]) -> Option<bool> {
    for i in 0..usize::from(u16_be(mark_array, 0)?) {
        let anchor_off = usize::from(u16_be(mark_array, 2 + i * 4 + 2)?);
        if !gpos_anchor_is_linear(mark_array, anchor_off)? {
            return Some(false);
        }
    }
    Some(true)
}

fn gpos_anchor_matrix_is_linear(matrix: &[u8], class_count: usize) -> Option<bool> {
    let row_count = usize::from(u16_be(matrix, 0)?);
    let total = row_count.checked_mul(class_count)?;
    for i in 0..total {
        let anchor_off = usize::from(u16_be(matrix, 2 + i * 2)?);
        if !gpos_anchor_is_linear(matrix, anchor_off)? {
            return Some(false);
        }
    }
    Some(true)
}

#[inline]
fn u16_be(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

#[inline]
fn u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Inspects a font's AAT (`morx`, `mort`, `kerx`, `kern`) and OpenType (`GSUB`, `GPOS`) tables
/// once per `FontId` to decide whether plain LTR words can be shaped independently across spaces.
fn classify_font_word_cache_support(
    font: &CTFont,
    space_glyph: CGGlyph,
    has_custom_features: bool,
) -> FontWordCacheSupport {
    const MORX: u32 = u32::from_be_bytes(*b"morx");
    const MORT: u32 = u32::from_be_bytes(*b"mort");
    const KERX: u32 = u32::from_be_bytes(*b"kerx");
    const KERN: u32 = u32::from_be_bytes(*b"kern");
    const GSUB: u32 = u32::from_be_bytes(*b"GSUB");
    const GPOS: u32 = u32::from_be_bytes(*b"GPOS");

    let mut support = FontWordCacheSupport::Full;

    if let Some(morx) = font.get_font_table(MORX) {
        support = support.combine(
            classify_morx_table(morx.bytes(), space_glyph, has_custom_features)
                .unwrap_or(FontWordCacheSupport::Unsupported),
        );
    } else if font.get_font_table(MORT).is_some() {
        return FontWordCacheSupport::Unsupported;
    }
    if support == FontWordCacheSupport::Unsupported {
        return FontWordCacheSupport::Unsupported;
    }

    if let Some(kerx) = font.get_font_table(KERX)
        && kerx_table_is_word_cacheable(kerx.bytes()) != Some(true)
    {
        return FontWordCacheSupport::Unsupported;
    }
    if let Some(kern) = font.get_font_table(KERN)
        && kern_table_is_word_cacheable(kern.bytes()) != Some(true)
    {
        return FontWordCacheSupport::Unsupported;
    }

    if let Some(gsub) = font.get_font_table(GSUB) {
        support = support.combine(
            classify_opentype_table(gsub.bytes(), false, space_glyph)
                .unwrap_or(FontWordCacheSupport::Unsupported),
        );
        if support == FontWordCacheSupport::Unsupported {
            return FontWordCacheSupport::Unsupported;
        }
    }
    if let Some(gpos) = font.get_font_table(GPOS) {
        support = support.combine(
            classify_opentype_table(gpos.bytes(), true, space_glyph)
                .unwrap_or(FontWordCacheSupport::Unsupported),
        );
    }

    support
}

/// Looks up `glyph` in an AAT Lookup Table (formats 0, 2, 4, 6, 8, 10).
/// Returns `Some(None)` when unmapped (AAT class 1, Out of Bounds), or `None` if malformed.
fn aat_lookup(data: &[u8], glyph: u16) -> Option<Option<u16>> {
    match u16_be(data, 0)? {
        0 => Some(u16_be(data, 2 + usize::from(glyph) * 2)),
        format @ (2 | 4) => {
            let unit_size = usize::from(u16_be(data, 2)?);
            let n_units = usize::from(u16_be(data, 4)?);
            if unit_size < 6 {
                return None;
            }
            for i in 0..n_units {
                let off = 12usize.checked_add(i.checked_mul(unit_size)?)?;
                let last = u16_be(data, off)?;
                let first = u16_be(data, off + 2)?;
                if first == 0xFFFF && last == 0xFFFF {
                    break;
                }
                if glyph >= first && glyph <= last {
                    let val = u16_be(data, off + 4)?;
                    return if format == 2 {
                        Some(Some(val))
                    } else {
                        let entry_off =
                            usize::from(val).checked_add(usize::from(glyph - first) * 2)?;
                        Some(Some(u16_be(data, entry_off)?))
                    };
                }
            }
            Some(None)
        }
        6 => {
            let unit_size = usize::from(u16_be(data, 2)?);
            let n_units = usize::from(u16_be(data, 4)?);
            if unit_size < 4 {
                return None;
            }
            for i in 0..n_units {
                let off = 12usize.checked_add(i.checked_mul(unit_size)?)?;
                let entry_glyph = u16_be(data, off)?;
                if entry_glyph == 0xFFFF {
                    break;
                }
                if entry_glyph == glyph {
                    return Some(Some(u16_be(data, off + 2)?));
                }
            }
            Some(None)
        }
        8 => {
            let first = u16_be(data, 2)?;
            let count = u16_be(data, 4)?;
            if glyph >= first && glyph < first.saturating_add(count) {
                Some(Some(u16_be(data, 6 + usize::from(glyph - first) * 2)?))
            } else {
                Some(None)
            }
        }
        10 => {
            let unit_size = usize::from(u16_be(data, 2)?);
            let first = u16_be(data, 4)?;
            let count = u16_be(data, 6)?;
            if glyph >= first && glyph < first.saturating_add(count) {
                let off = 8usize.checked_add(usize::from(glyph - first).checked_mul(unit_size)?)?;
                match unit_size {
                    1 => Some(Some(u16::from(*data.get(off)?))),
                    2 => Some(Some(u16_be(data, off)?)),
                    _ => None,
                }
            } else {
                Some(None)
            }
        }
        _ => None,
    }
}

/// Checks an AAT `morx` table (version 2 or 3). Every active horizontal state-table subtable must
/// reset cleanly to ground state (0, or 1 when states 0 and 1 have identical rows) with no
/// substitution, ligature, rearrangement, or insertion side effects whenever it reads the space
/// glyph.
fn classify_morx_table(
    bytes: &[u8],
    space_glyph: u16,
    check_all_subtables: bool,
) -> Option<FontWordCacheSupport> {
    const MAX_MORX_STATES: usize = 4096;

    let version = u16_be(bytes, 0)?;
    if version != 2 && version != 3 {
        return None;
    }
    let n_chains = u32_be(bytes, 4)?;

    let mut off = 8usize;
    for _ in 0..n_chains {
        let default_flags = u32_be(bytes, off)?;
        let chain_len = u32_be(bytes, off + 4)? as usize;
        let n_features = u32_be(bytes, off + 8)? as usize;
        let n_subtables = u32_be(bytes, off + 12)? as usize;
        let chain_end = off.checked_add(chain_len)?;
        if chain_len < 16 || chain_end > bytes.len() {
            return None;
        }
        let mut soff = off
            .checked_add(16)?
            .checked_add(n_features.checked_mul(12)?)?;
        for _ in 0..n_subtables {
            let slen = u32_be(bytes, soff)? as usize;
            let coverage = u32_be(bytes, soff + 4)?;
            let sub_flags = u32_be(bytes, soff + 8)?;
            let sub_end = soff.checked_add(slen)?;
            if slen < 12 || sub_end > chain_end {
                return None;
            }
            let active = check_all_subtables || (sub_flags & default_flags) != 0;
            let vertical_only = (coverage & 0x8000_0000) != 0 && (coverage & 0x2000_0000) == 0;
            if active && !vertical_only {
                match coverage & 0xFF {
                    // Non-contextual 1-to-1 glyph substitution never crosses a space.
                    4 => {}
                    sub_type @ (0 | 1 | 2 | 5) => {
                        if !morx_state_table_resets_on_space(
                            &bytes[soff + 12..sub_end],
                            sub_type,
                            space_glyph,
                            MAX_MORX_STATES,
                        )? {
                            return Some(FontWordCacheSupport::Unsupported);
                        }
                    }
                    _ => return None,
                }
            }
            soff = sub_end;
        }
        off = chain_end;
    }
    Some(FontWordCacheSupport::Full)
}

fn morx_state_table_resets_on_space(
    stx: &[u8],
    sub_type: u32,
    space_glyph: u16,
    max_states_limit: usize,
) -> Option<bool> {
    let n_classes = u32_be(stx, 0)? as usize;
    let class_off = u32_be(stx, 4)? as usize;
    let state_off = u32_be(stx, 8)? as usize;
    let entry_off = u32_be(stx, 12)? as usize;
    if n_classes < 4 || class_off >= stx.len() || state_off >= stx.len() || entry_off >= stx.len() {
        return None;
    }
    let space_class = aat_lookup(&stx[class_off..], space_glyph)?.map_or(1usize, usize::from);
    if space_class >= n_classes {
        return None;
    }

    let entry_size = match sub_type {
        0 => 4usize,
        2 => 6,
        1 | 5 => 8,
        _ => return None,
    };
    let state_row_bytes = n_classes.checked_mul(2)?;
    let max_states = ((stx.len() - state_off) / state_row_bytes).min(max_states_limit);
    if max_states == 0 {
        return None;
    }

    let mut visited = vec![false; max_states];
    let mut queue = VecDeque::new();
    for start in [0usize, 1] {
        if start < max_states {
            visited[start] = true;
            queue.push_back(start);
        }
    }
    while let Some(st) = queue.pop_front() {
        let row_off = state_off + st * state_row_bytes;
        for cls in 0..n_classes {
            let eidx = usize::from(u16_be(stx, row_off + cls * 2)?);
            let eoff = entry_off.checked_add(eidx.checked_mul(entry_size)?)?;
            let next_st = usize::from(u16_be(stx, eoff)?);
            if next_st >= max_states {
                return None;
            }
            if !visited[next_st] {
                visited[next_st] = true;
                queue.push_back(next_st);
            }
        }
    }

    let rows_0_1_equal = max_states >= 2
        && stx.get(state_off..state_off + state_row_bytes)
            == stx.get(state_off + state_row_bytes..state_off + state_row_bytes * 2);

    for (st, &is_reachable) in visited.iter().enumerate() {
        if !is_reachable {
            continue;
        }
        let eidx = usize::from(u16_be(
            stx,
            state_off + st * state_row_bytes + space_class * 2,
        )?);
        let eoff = entry_off.checked_add(eidx.checked_mul(entry_size)?)?;
        let next_st = u16_be(stx, eoff)?;
        let flags = u16_be(stx, eoff + 2)?;

        let has_action = match sub_type {
            // Rearrangement: markFirst (0x8000), markLast (0x2000), verb (0x000F)
            0 => (flags & 0xA00F) != 0,
            // Contextual / Insertion: setMark (0x8000), or either action index != 0xFFFF
            1 | 5 => {
                (flags & 0x8000) != 0
                    || u16_be(stx, eoff + 4)? != 0xFFFF
                    || u16_be(stx, eoff + 6)? != 0xFFFF
            }
            // Ligature: setComponent (0x8000), performAction (0x2000)
            2 => (flags & 0xA000) != 0,
            _ => return None,
        };
        let valid_ground_target = next_st == 0 || (next_st == 1 && rows_0_1_equal);
        // `dontAdvance` (0x4000) is safe only when resetting a non-ground state back to ground
        // state so the space glyph is re-dispatched in the ground state (which must advance).
        let bad_dont_advance = (flags & 0x4000) != 0 && st < 2;
        if has_action || !valid_ground_target || bad_dont_advance {
            return Some(false);
        }
    }
    Some(true)
}

/// Checks an AAT `kerx` table: simple pair/class kerning (formats 0, 2, 6) decomposes into
/// per-word boundary metrics, while horizontal state-table (formats 1, 4) or cross-stream
/// subtables can depend on wider context or shift vertical positions.
fn kerx_table_is_word_cacheable(bytes: &[u8]) -> Option<bool> {
    let n_tables = u32_be(bytes, 4)?;
    let mut off = 8usize;
    for _ in 0..n_tables {
        let len = u32_be(bytes, off)? as usize;
        let coverage = u32_be(bytes, off + 4)?;
        let end = off.checked_add(len)?;
        if len < 12 || end > bytes.len() {
            return None;
        }
        if (coverage & 0x8000_0000) == 0
            && ((coverage & 0x4000_0000) != 0 || !matches!(coverage & 0xFF, 0 | 2 | 6))
        {
            return Some(false);
        }
        off = end;
    }
    Some(true)
}

/// Checks a TrueType/AAT `kern` table (Microsoft v0 or Apple v1) for horizontal state-table or
/// cross-stream subtables.
fn kern_table_is_word_cacheable(bytes: &[u8]) -> Option<bool> {
    match u16_be(bytes, 0)? {
        0 => {
            let n_tables = u16_be(bytes, 2)?;
            let mut off = 4usize;
            for _ in 0..n_tables {
                let len = usize::from(u16_be(bytes, off + 2)?);
                let coverage = u16_be(bytes, off + 4)?;
                let end = off.checked_add(len)?;
                if len < 6 || end > bytes.len() {
                    return None;
                }
                if (coverage & 0x0001) != 0
                    && ((coverage & 0x0004) != 0 || !matches!(coverage >> 8, 0 | 2))
                {
                    return Some(false);
                }
                off = end;
            }
            Some(true)
        }
        1 => {
            let n_tables = u32_be(bytes, 4)?;
            let mut off = 8usize;
            for _ in 0..n_tables {
                let len = u32_be(bytes, off)? as usize;
                let coverage = u16_be(bytes, off + 4)?;
                let end = off.checked_add(len)?;
                if len < 8 || end > bytes.len() {
                    return None;
                }
                if (coverage & 0x8000) == 0
                    && ((coverage & 0x4000) != 0 || !matches!(coverage & 0x00FF, 0 | 2))
                {
                    return Some(false);
                }
                off = end;
            }
            Some(true)
        }
        _ => None,
    }
}

/// Checks an OpenType `GSUB` or `GPOS` table across all lookups reachable from the scripts
/// accepted by [`classify_cacheable_line`] (`DFLT`, `latn`, `grek`, `cyrl`, `copt`, `deva`,
/// `dev2`, `thai`, `arab`, `hebr`).
fn classify_opentype_table(
    bytes: &[u8],
    is_gpos: bool,
    space_glyph: u16,
) -> Option<FontWordCacheSupport> {
    if u16_be(bytes, 0)? != 1 {
        return None;
    }
    let minor = u16_be(bytes, 2)?;
    let sl = bytes.get(usize::from(u16_be(bytes, 4)?)..)?;
    let fl = bytes.get(usize::from(u16_be(bytes, 6)?)..)?;
    let ll = bytes.get(usize::from(u16_be(bytes, 8)?)..)?;

    // 1. Collect all feature indices reachable from plain LTR scripts.
    let mut feature_indices = SmallVec::<[u16; 32]>::new();
    for si in 0..usize::from(u16_be(sl, 0)?) {
        let rec_off = 2 + si * 6;
        let tag = sl.get(rec_off..rec_off + 4)?;
        if !matches!(
            tag,
            b"DFLT" | b"latn" | b"grek" | b"cyrl" | b"copt" | b"hani" | b"kana" | b"hang"
        ) {
            continue;
        }
        let st = sl.get(usize::from(u16_be(sl, rec_off + 4)?)..)?;
        let def_off = usize::from(u16_be(st, 0)?);
        if def_off != 0 {
            collect_lang_sys_features(st, def_off, &mut feature_indices)?;
        }
        for li in 0..usize::from(u16_be(st, 2)?) {
            collect_lang_sys_features(
                st,
                usize::from(u16_be(st, 8 + li * 6)?),
                &mut feature_indices,
            )?;
        }
    }
    if feature_indices.is_empty() {
        return Some(FontWordCacheSupport::Full);
    }
    feature_indices.sort_unstable();
    feature_indices.dedup();

    // 2. Collect all lookup indices from those features (including FeatureVariations if present).
    let feature_count = usize::from(u16_be(fl, 0)?);
    let mut visited = vec![false; usize::from(u16_be(ll, 0)?)];
    let mut queue = VecDeque::new();
    for &fi in &feature_indices {
        let fi = usize::from(fi);
        if fi >= feature_count {
            return None;
        }
        let ft = fl.get(usize::from(u16_be(fl, 6 + fi * 6)?)..)?;
        enqueue_feature_lookups(ft, &mut visited, &mut queue)?;
    }
    if minor >= 1 {
        let fv_off = u32_be(bytes, 10)? as usize;
        if fv_off != 0 {
            enqueue_feature_variation_lookups(
                bytes,
                fv_off,
                &feature_indices,
                &mut visited,
                &mut queue,
            )?;
        }
    }

    // 3. Inspect every reachable lookup (following nested SequenceLookupRecords too).
    let mut support = FontWordCacheSupport::Full;
    while let Some(lookup_ix) = queue.pop_front() {
        let lookup = ll.get(usize::from(u16_be(ll, 2 + lookup_ix * 2)?)..)?;
        let ltype = u16_be(lookup, 0)?;
        for s in 0..usize::from(u16_be(lookup, 4)?) {
            let mut sub = lookup.get(usize::from(u16_be(lookup, 6 + s * 2)?)..)?;
            let mut eff_type = ltype;
            if (!is_gpos && ltype == 7) || (is_gpos && ltype == 9) {
                eff_type = u16_be(sub, 2)?;
                sub = sub.get(u32_be(sub, 4)? as usize..)?;
            }
            let sub_support = if !is_gpos {
                classify_gsub_subtable(eff_type, sub, space_glyph, &mut visited, &mut queue)?
            } else {
                classify_gpos_subtable(eff_type, sub, space_glyph, &mut visited, &mut queue)?
            };
            support = support.combine(sub_support);
            if support == FontWordCacheSupport::Unsupported {
                return Some(FontWordCacheSupport::Unsupported);
            }
        }
    }
    Some(support)
}

fn collect_lang_sys_features(
    script_table: &[u8],
    lang_off: usize,
    out: &mut SmallVec<[u16; 32]>,
) -> Option<()> {
    let lt = script_table.get(lang_off..)?;
    let req = u16_be(lt, 2)?;
    if req != 0xFFFF {
        out.push(req);
    }
    for k in 0..usize::from(u16_be(lt, 4)?) {
        out.push(u16_be(lt, 6 + k * 2)?);
    }
    Some(())
}

fn enqueue_feature_lookups(
    feature_table: &[u8],
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<()> {
    for k in 0..usize::from(u16_be(feature_table, 2)?) {
        let idx = usize::from(u16_be(feature_table, 4 + k * 2)?);
        let slot = visited.get_mut(idx)?;
        if !*slot {
            *slot = true;
            queue.push_back(idx);
        }
    }
    Some(())
}

fn enqueue_feature_variation_lookups(
    table: &[u8],
    fv_off: usize,
    feature_indices: &[u16],
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<()> {
    let fv = table.get(fv_off..)?;
    for i in 0..(u32_be(fv, 4)? as usize) {
        let subst_off = u32_be(fv, 8 + i * 8 + 4)? as usize;
        if subst_off == 0 {
            continue;
        }
        let subst = fv.get(subst_off..)?;
        for j in 0..usize::from(u16_be(subst, 4)?) {
            let srec_off = 6 + j * 6;
            let fi = u16_be(subst, srec_off)?;
            if feature_indices.binary_search(&fi).is_ok() {
                let alt_ft = subst.get(u32_be(subst, srec_off + 2)? as usize..)?;
                enqueue_feature_lookups(alt_ft, visited, queue)?;
            }
        }
    }
    Some(())
}

fn enqueue_sequence_lookups(
    data: &[u8],
    records_off: usize,
    count: usize,
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<()> {
    for k in 0..count {
        let idx = usize::from(u16_be(data, records_off + k * 4 + 2)?);
        let slot = visited.get_mut(idx)?;
        if !*slot {
            *slot = true;
            queue.push_back(idx);
        }
    }
    Some(())
}

fn ot_coverage_contains(data: &[u8], glyph: u16) -> Option<bool> {
    let format = u16_be(data, 0)?;
    let count = usize::from(u16_be(data, 2)?);
    let (mut lo, mut hi) = (0usize, count);
    match format {
        1 => {
            if 4 + count * 2 > data.len() {
                return None;
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                match u16_be(data, 4 + mid * 2)?.cmp(&glyph) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => return Some(true),
                }
            }
            Some(false)
        }
        2 => {
            if 4 + count * 6 > data.len() {
                return None;
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let off = 4 + mid * 6;
                if glyph < u16_be(data, off)? {
                    hi = mid;
                } else if glyph > u16_be(data, off + 2)? {
                    lo = mid + 1;
                } else {
                    return Some(true);
                }
            }
            Some(false)
        }
        _ => None,
    }
}

fn ot_class_def(data: &[u8], glyph: u16) -> Option<u16> {
    match u16_be(data, 0)? {
        1 => {
            let start = u16_be(data, 2)?;
            let count = u16_be(data, 4)?;
            if glyph >= start && glyph < start.saturating_add(count) {
                u16_be(data, 6 + usize::from(glyph - start) * 2)
            } else {
                Some(0)
            }
        }
        2 => {
            let count = usize::from(u16_be(data, 2)?);
            if 4 + count * 6 > data.len() {
                return None;
            }
            let (mut lo, mut hi) = (0usize, count);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let off = 4 + mid * 6;
                if glyph < u16_be(data, off)? {
                    hi = mid;
                } else if glyph > u16_be(data, off + 2)? {
                    lo = mid + 1;
                } else {
                    return u16_be(data, off + 4);
                }
            }
            Some(0)
        }
        _ => None,
    }
}

fn classify_gsub_subtable(
    lookup_type: u16,
    sub: &[u8],
    space_glyph: u16,
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<FontWordCacheSupport> {
    match lookup_type {
        // Single, Multiple, and Alternate substitutions act on one glyph and never cross spaces.
        1..=3 => Some(FontWordCacheSupport::Full),
        // Ligature substitution: unsafe if space is the first glyph or any component.
        4 => {
            if ot_coverage_contains(sub.get(usize::from(u16_be(sub, 2)?)..)?, space_glyph)? {
                return Some(FontWordCacheSupport::Unsupported);
            }
            for i in 0..usize::from(u16_be(sub, 4)?) {
                let lset = sub.get(usize::from(u16_be(sub, 6 + i * 2)?)..)?;
                for j in 0..usize::from(u16_be(lset, 0)?) {
                    let lig = lset.get(usize::from(u16_be(lset, 2 + j * 2)?)..)?;
                    for c in 0..usize::from(u16_be(lig, 2)?).saturating_sub(1) {
                        if u16_be(lig, 4 + c * 2)? == space_glyph {
                            return Some(FontWordCacheSupport::Unsupported);
                        }
                    }
                }
            }
            Some(FontWordCacheSupport::Full)
        }
        5 => classify_ot_context_subtable(sub, space_glyph, visited, queue),
        6 => classify_ot_chain_context_subtable(sub, space_glyph, visited, queue),
        8 => classify_ot_reverse_chain_subtable(sub, space_glyph),
        _ => None,
    }
}

fn classify_gpos_subtable(
    lookup_type: u16,
    sub: &[u8],
    space_glyph: u16,
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<FontWordCacheSupport> {
    match lookup_type {
        // Single and Mark positioning never cross spaces in plain LTR text (no combining marks).
        1 | 4..=6 => Some(FontWordCacheSupport::Full),
        // Pair positioning: horizontal `X_ADVANCE` / `X_ADVANCE_DEVICE` on glyph 1 decomposes
        // cleanly into `left_space_kern` and `width_before_space`.
        2 => classify_gpos_pair_subtable(sub, space_glyph),
        3 => {
            if ot_coverage_contains(sub.get(usize::from(u16_be(sub, 2)?)..)?, space_glyph)? {
                Some(FontWordCacheSupport::Unsupported)
            } else {
                Some(FontWordCacheSupport::Full)
            }
        }
        7 => classify_ot_context_subtable(sub, space_glyph, visited, queue),
        8 => classify_ot_chain_context_subtable(sub, space_glyph, visited, queue),
        _ => None,
    }
}

fn classify_gpos_pair_subtable(sub: &[u8], space_glyph: u16) -> Option<FontWordCacheSupport> {
    const ALLOWED_FIRST_GLYPH_VALUE_MASK: u16 = 0x0004 | 0x0040; // X_ADVANCE | X_ADVANCE_DEVICE

    let format = u16_be(sub, 0)?;
    let cov = sub.get(usize::from(u16_be(sub, 2)?)..)?;
    let vf1 = u16_be(sub, 4)?;
    let vf2 = u16_be(sub, 6)?;
    if (vf1 & !ALLOWED_FIRST_GLYPH_VALUE_MASK) == 0 && vf2 == 0 {
        return Some(FontWordCacheSupport::Full);
    }

    let space_is_first = ot_coverage_contains(cov, space_glyph)?;
    let v1_size = (vf1.count_ones() as usize) * 2;
    let v2_size = (vf2.count_ones() as usize) * 2;
    let has_disallowed = |data: &[u8], off: usize| -> Option<bool> {
        Some(
            has_non_zero_disallowed_fields(data, off, vf1, ALLOWED_FIRST_GLYPH_VALUE_MASK)?
                || has_non_zero_disallowed_fields(data, off + v1_size, vf2, 0)?,
        )
    };

    match format {
        1 => {
            if space_is_first {
                return Some(FontWordCacheSupport::Unsupported);
            }
            let record_size = 2 + v1_size + v2_size;
            for i in 0..usize::from(u16_be(sub, 8)?) {
                let ps = sub.get(usize::from(u16_be(sub, 10 + i * 2)?)..)?;
                for j in 0..usize::from(u16_be(ps, 0)?) {
                    let rec_off = 2 + j * record_size;
                    if u16_be(ps, rec_off)? == space_glyph && has_disallowed(ps, rec_off + 2)? {
                        return Some(FontWordCacheSupport::Unsupported);
                    }
                }
            }
            Some(FontWordCacheSupport::Full)
        }
        2 => {
            let cd1 = sub.get(usize::from(u16_be(sub, 8)?)..)?;
            let cd2 = sub.get(usize::from(u16_be(sub, 10)?)..)?;
            let c1_count = usize::from(u16_be(sub, 12)?);
            let c2_count = usize::from(u16_be(sub, 14)?);
            let space_c1 = usize::from(ot_class_def(cd1, space_glyph)?);
            let space_c2 = usize::from(ot_class_def(cd2, space_glyph)?);
            let record_size = v1_size + v2_size;
            let row_size = c2_count.checked_mul(record_size)?;
            if space_is_first && space_c1 < c1_count {
                let row_off = 16 + space_c1 * row_size;
                for c2 in 0..c2_count {
                    if has_disallowed(sub, row_off + c2 * record_size)? {
                        return Some(FontWordCacheSupport::Unsupported);
                    }
                }
            }
            if space_c2 < c2_count {
                for c1 in 0..c1_count {
                    if has_disallowed(sub, 16 + c1 * row_size + space_c2 * record_size)? {
                        return Some(FontWordCacheSupport::Unsupported);
                    }
                }
            }
            Some(FontWordCacheSupport::Full)
        }
        _ => None,
    }
}

fn has_non_zero_disallowed_fields(
    data: &[u8],
    mut off: usize,
    value_format: u16,
    allowed_mask: u16,
) -> Option<bool> {
    for bit in 0..8u16 {
        let mask = 1u16 << bit;
        if (value_format & mask) != 0 {
            let val = u16_be(data, off)?;
            if (allowed_mask & mask) == 0 && val != 0 {
                return Some(true);
            }
            off += 2;
        }
    }
    Some(false)
}

fn classify_ot_context_subtable(
    sub: &[u8],
    space_glyph: u16,
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<FontWordCacheSupport> {
    match u16_be(sub, 0)? {
        format @ (1 | 2) => {
            if ot_coverage_contains(sub.get(usize::from(u16_be(sub, 2)?)..)?, space_glyph)? {
                return Some(FontWordCacheSupport::Unsupported);
            }
            let (target, sets_off) = if format == 1 {
                (space_glyph, 4usize)
            } else {
                (
                    ot_class_def(sub.get(usize::from(u16_be(sub, 4)?)..)?, space_glyph)?,
                    6usize,
                )
            };
            for i in 0..usize::from(u16_be(sub, sets_off)?) {
                let set_off = usize::from(u16_be(sub, sets_off + 2 + i * 2)?);
                if set_off == 0 {
                    continue;
                }
                let set = sub.get(set_off..)?;
                for r in 0..usize::from(u16_be(set, 0)?) {
                    let rule = set.get(usize::from(u16_be(set, 2 + r * 2)?)..)?;
                    let input_len = usize::from(u16_be(rule, 0)?).saturating_sub(1);
                    let scount = usize::from(u16_be(rule, 2)?);
                    for g in 0..input_len {
                        if u16_be(rule, 4 + g * 2)? == target {
                            return Some(FontWordCacheSupport::Unsupported);
                        }
                    }
                    enqueue_sequence_lookups(rule, 4 + input_len * 2, scount, visited, queue)?;
                }
            }
            Some(FontWordCacheSupport::Full)
        }
        3 => {
            let gcount = usize::from(u16_be(sub, 2)?);
            let scount = usize::from(u16_be(sub, 4)?);
            for g in 0..gcount {
                let cov = sub.get(usize::from(u16_be(sub, 6 + g * 2)?)..)?;
                if ot_coverage_contains(cov, space_glyph)? {
                    return Some(FontWordCacheSupport::Unsupported);
                }
            }
            enqueue_sequence_lookups(sub, 6 + gcount * 2, scount, visited, queue)?;
            Some(FontWordCacheSupport::Full)
        }
        _ => None,
    }
}

/// Classifies an OpenType Chaining Contextual Substitution (GSUB Type 6) or Positioning
/// (GPOS Type 8) subtable.
///
/// If the space glyph appears in the input sequence or anywhere other than the outermost
/// backtrack/lookahead position, the rule can alter the space glyph or inspect across it into
/// another word (`Unsupported`). If space appears only at the outermost backtrack or lookahead
/// boundary, the rule depends solely on `(has_left_space, has_right_space)` (`BoundarySensitive`).
fn classify_ot_chain_context_subtable(
    sub: &[u8],
    space_glyph: u16,
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<FontWordCacheSupport> {
    let mut support = FontWordCacheSupport::Full;
    match u16_be(sub, 0)? {
        format @ (1 | 2) => {
            if ot_coverage_contains(sub.get(usize::from(u16_be(sub, 2)?)..)?, space_glyph)? {
                return Some(FontWordCacheSupport::Unsupported);
            }
            let (b_target, i_target, l_target, sets_off) = if format == 1 {
                (space_glyph, space_glyph, space_glyph, 4usize)
            } else {
                (
                    ot_class_def(sub.get(usize::from(u16_be(sub, 4)?)..)?, space_glyph)?,
                    ot_class_def(sub.get(usize::from(u16_be(sub, 6)?)..)?, space_glyph)?,
                    ot_class_def(sub.get(usize::from(u16_be(sub, 8)?)..)?, space_glyph)?,
                    10usize,
                )
            };
            for i in 0..usize::from(u16_be(sub, sets_off)?) {
                let set_off = usize::from(u16_be(sub, sets_off + 2 + i * 2)?);
                if set_off == 0 {
                    continue;
                }
                let set = sub.get(set_off..)?;
                for r in 0..usize::from(u16_be(set, 0)?) {
                    let rule = set.get(usize::from(u16_be(set, 2 + r * 2)?)..)?;
                    support = support.combine(classify_chain_rule_values(
                        rule, b_target, i_target, l_target, visited, queue,
                    )?);
                    if support == FontWordCacheSupport::Unsupported {
                        return Some(FontWordCacheSupport::Unsupported);
                    }
                }
            }
            Some(support)
        }
        3 => {
            let bcount = usize::from(u16_be(sub, 2)?);
            support = support.combine(classify_boundary_coverages(sub, 4, bcount, space_glyph)?);
            let ioff = 4 + bcount * 2;
            let icount = usize::from(u16_be(sub, ioff)?);
            for k in 0..icount {
                let cov = sub.get(usize::from(u16_be(sub, ioff + 2 + k * 2)?)..)?;
                if ot_coverage_contains(cov, space_glyph)? {
                    return Some(FontWordCacheSupport::Unsupported);
                }
            }
            let loff = ioff + 2 + icount * 2;
            let lcount = usize::from(u16_be(sub, loff)?);
            support = support.combine(classify_boundary_coverages(
                sub,
                loff + 2,
                lcount,
                space_glyph,
            )?);
            let soff = loff + 2 + lcount * 2;
            enqueue_sequence_lookups(
                sub,
                soff + 2,
                usize::from(u16_be(sub, soff)?),
                visited,
                queue,
            )?;
            Some(support)
        }
        _ => None,
    }
}

fn classify_boundary_coverages(
    sub: &[u8],
    offsets_start: usize,
    count: usize,
    space_glyph: u16,
) -> Option<FontWordCacheSupport> {
    let mut support = FontWordCacheSupport::Full;
    for k in 0..count {
        let cov = sub.get(usize::from(u16_be(sub, offsets_start + k * 2)?)..)?;
        if ot_coverage_contains(cov, space_glyph)? {
            if k + 1 < count {
                return Some(FontWordCacheSupport::Unsupported);
            }
            support = FontWordCacheSupport::BoundarySensitive;
        }
    }
    Some(support)
}

fn classify_chain_rule_values(
    rule: &[u8],
    b_target: u16,
    i_target: u16,
    l_target: u16,
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> Option<FontWordCacheSupport> {
    let mut support = FontWordCacheSupport::Full;
    let bcount = usize::from(u16_be(rule, 0)?);
    for k in 0..bcount {
        if u16_be(rule, 2 + k * 2)? == b_target {
            if k + 1 < bcount {
                return Some(FontWordCacheSupport::Unsupported);
            }
            support = FontWordCacheSupport::BoundarySensitive;
        }
    }
    let ioff = 2 + bcount * 2;
    let input_tail = usize::from(u16_be(rule, ioff)?).saturating_sub(1);
    for k in 0..input_tail {
        if u16_be(rule, ioff + 2 + k * 2)? == i_target {
            return Some(FontWordCacheSupport::Unsupported);
        }
    }
    let loff = ioff + 2 + input_tail * 2;
    let lcount = usize::from(u16_be(rule, loff)?);
    for k in 0..lcount {
        if u16_be(rule, loff + 2 + k * 2)? == l_target {
            if k + 1 < lcount {
                return Some(FontWordCacheSupport::Unsupported);
            }
            support = FontWordCacheSupport::BoundarySensitive;
        }
    }
    let soff = loff + 2 + lcount * 2;
    enqueue_sequence_lookups(
        rule,
        soff + 2,
        usize::from(u16_be(rule, soff)?),
        visited,
        queue,
    )?;
    Some(support)
}

fn classify_ot_reverse_chain_subtable(
    sub: &[u8],
    space_glyph: u16,
) -> Option<FontWordCacheSupport> {
    if u16_be(sub, 0)? != 1 {
        return None;
    }
    if ot_coverage_contains(sub.get(usize::from(u16_be(sub, 2)?)..)?, space_glyph)? {
        return Some(FontWordCacheSupport::Unsupported);
    }
    let bcount = usize::from(u16_be(sub, 4)?);
    let mut support = classify_boundary_coverages(sub, 6, bcount, space_glyph)?;
    let loff = 6 + bcount * 2;
    let lcount = usize::from(u16_be(sub, loff)?);
    support = support.combine(classify_boundary_coverages(
        sub,
        loff + 2,
        lcount,
        space_glyph,
    )?);
    Some(support)
}

#[cfg(test)]
mod tests {
    use super::{
        CacheableLineKind, FontWordCacheSupport, MAX_CACHED_FONT_SIZES, MAX_CACHED_WORD_BYTES,
        MAX_SHAPED_WORD_TEXT, ShapedWord, ShapedWordCacheState, ShapedWordGlyph,
        classify_cacheable_line, context_bit, font_scales_linearly, gpos_is_linearly_scalable,
        is_plain_ltr_char, ot_has_feature_variations,
    };
    use crate::AppleTextSystem;
    use crate::text_system::{AppleTextSystemState, MAX_SIZED_FONTS, may_join_another};
    use gpui::{
        FontFallbacks, FontId, FontRun, FontStyle, FontWeight, LineLayout, MissingGlyph,
        MissingGlyphSink, PlatformTextSystem, font, px,
    };
    use std::borrow::Cow;
    use std::sync::{Arc, Barrier, Mutex};

    fn layout_uncached(
        fonts: &AppleTextSystem,
        text: &str,
        font_size: gpui::Pixels,
        runs: &[FontRun],
    ) -> LineLayout {
        AppleTextSystemState::layout_line(
            &fonts.state,
            text,
            font_size,
            runs,
            &fonts.sized_fonts,
            None,
        )
    }

    fn assert_layout_matches(actual: &LineLayout, expected: &LineLayout, context: &str) {
        assert_eq!(actual.len, expected.len, "len mismatch: {context}");
        assert_eq!(
            actual.font_size, expected.font_size,
            "font_size mismatch: {context}"
        );
        assert_eq!(
            f32::from(actual.ascent).to_bits(),
            f32::from(expected.ascent).to_bits(),
            "ascent mismatch: {context}"
        );
        assert_eq!(
            f32::from(actual.descent).to_bits(),
            f32::from(expected.descent).to_bits(),
            "descent mismatch: {context}"
        );
        let dw = (f32::from(actual.width) - f32::from(expected.width)).abs();
        assert!(
            dw <= 1e-4,
            "width mismatch ({} vs {}, diff {dw}): {context}",
            f32::from(actual.width),
            f32::from(expected.width)
        );
        assert_eq!(
            actual.runs.len(),
            expected.runs.len(),
            "run count mismatch: {context}"
        );
        for (run_ix, (a_run, e_run)) in actual.runs.iter().zip(expected.runs.iter()).enumerate() {
            assert_eq!(
                a_run.font_id, e_run.font_id,
                "run {run_ix} font_id mismatch: {context}"
            );
            assert_eq!(
                a_run.glyphs.len(),
                e_run.glyphs.len(),
                "run {run_ix} glyph count mismatch: {context}"
            );
            for (g_ix, (a, e)) in a_run.glyphs.iter().zip(e_run.glyphs.iter()).enumerate() {
                assert_eq!(a.id, e.id, "run {run_ix} glyph {g_ix} id: {context}");
                assert_eq!(
                    a.index, e.index,
                    "run {run_ix} glyph {g_ix} index: {context}"
                );
                assert_eq!(
                    a.is_emoji, e.is_emoji,
                    "run {run_ix} glyph {g_ix} is_emoji: {context}"
                );
                assert_eq!(
                    f32::from(a.position.y).to_bits(),
                    f32::from(e.position.y).to_bits(),
                    "run {run_ix} glyph {g_ix} y bits: {context}"
                );
                let dx = (f32::from(a.position.x) - f32::from(e.position.x)).abs();
                assert!(
                    dx <= 1e-4,
                    "run {run_ix} glyph {g_ix} x mismatch ({} vs {}, diff {dx}): {context}",
                    f32::from(a.position.x),
                    f32::from(e.position.x)
                );
            }
        }
    }

    #[test]
    fn plain_ltr_chars_never_join_or_include_controls_or_bidi() {
        for ch in '\0'..=char::MAX {
            if is_plain_ltr_char(ch) {
                assert!(
                    !may_join_another(ch),
                    "plain LTR char U+{:04X} must not overlap may_join_another",
                    ch as u32
                );
                assert!(
                    !ch.is_control(),
                    "plain LTR char U+{:04X} must not be a control character",
                    ch as u32
                );
            }
        }
        for rejected in [
            '\t',
            '\n',
            '\r',
            '\u{00AD}',
            '\u{0301}',
            '\u{0483}',
            '\u{05D0}',
            '\u{0627}',
            '\u{0915}',
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{200E}',
            '\u{200F}',
            '\u{2028}',
            '\u{202A}',
            '\u{202E}',
            '\u{2066}',
            '\u{FE0F}',
            '\u{1F3FD}',
            '😀',
        ] {
            assert!(
                !is_plain_ltr_char(rejected),
                "U+{:04X} should not be a standalone plain LTR char",
                rejected as u32
            );
        }
        for accepted in [
            ' ', 'A', '~', 'é', 'Ж', '—', '€', '№', '\u{00A0}', '✓', '⭐', '中', 'あ', '한',
        ] {
            assert!(
                is_plain_ltr_char(accepted),
                "U+{:04X} should be a standalone plain LTR char",
                accepted as u32
            );
        }
    }

    #[test]
    fn cached_word_layout_matches_core_text_across_fonts_and_contexts() {
        let fonts = AppleTextSystem::new();
        let specs = [
            (".SystemUIFont", FontWeight::NORMAL, FontStyle::Normal),
            (".SystemUIFont", FontWeight::BOLD, FontStyle::Normal),
            ("Helvetica", FontWeight::NORMAL, FontStyle::Normal),
            ("Helvetica", FontWeight::NORMAL, FontStyle::Italic),
            ("Times New Roman", FontWeight::NORMAL, FontStyle::Normal),
            ("Baskerville", FontWeight::NORMAL, FontStyle::Normal),
            ("Baskerville", FontWeight::NORMAL, FontStyle::Italic),
            ("Optima", FontWeight::NORMAL, FontStyle::Normal),
            ("Menlo", FontWeight::NORMAL, FontStyle::Normal),
            ("Courier New", FontWeight::NORMAL, FontStyle::Normal),
        ];

        let lines = [
            // Kerning, tracking, and ligatures across words and spaces
            "Hello, World! To We Yo AVATAR Wafer fi fl ffi",
            "f g, T W V (foo) [bar] fn main() -> Result<(), Error>",
            // Leading, internal double/triple, trailing, and space-only lines
            "   ",
            "  leading space",
            "trailing space  ",
            "   alpha   beta    gamma   ",
            // Single-word lines
            "AVATAR",
            // Context transitions: middle -> start -> end -> solo and reverse
            "alpha AVATAR beta",
            "AVATAR beta",
            "alpha AVATAR",
            "beta Wafer",
            "Wafer alpha",
            "alpha Wafer beta",
            // Accented Latin, Cyrillic, non-breaking space, and punctuation
            "Café naïve résumé über — 100\u{00A0}ms 100€ №5",
            "Съешь ещё этих мягких французских булок, да выпей чаю.",
            // Partial-hit shapes: end miss, start miss, middle misses, duplicate start+end miss
            "Hello, World! To We Yo AVATAR Wafer fi fl typedend",
            "freshstart Hello, World! To We Yo AVATAR Wafer fi fl",
            "Hello, World! midmiss1 midmiss2 midmiss1 AVATAR Wafer",
            "edgeword Hello, World! To We Yo AVATAR edgeword",
            "Hello, World! To We Yo AVATAR Wafer fi fl ffi",
        ];

        for &(family, weight, style) in &specs {
            let mut f = font(family);
            f.weight = weight;
            f.style = style;
            let Ok(font_id) = fonts.font_id(&f) else {
                continue;
            };
            for size in [11.0f32, 14.5, 16.0] {
                let font_size = px(size);
                // Run 3 passes so pass 1 populates the 2-hit filter, pass 2 harvests/caches, and
                // pass 3 exercises full cache hits and partial hits.
                for pass in 0..3 {
                    for &text in &lines {
                        let runs = [FontRun {
                            font_id,
                            len: text.len(),
                        }];
                        let expected = layout_uncached(&fonts, text, font_size, &runs);
                        let actual = fonts.layout_line(text, font_size, &runs);
                        assert_layout_matches(
                            &actual,
                            &expected,
                            &format!("{family} {weight:?} {style:?} {size}px pass={pass} {text:?}"),
                        );
                    }
                }
                assert!(
                    fonts
                        .shaped_words
                        .is_word_cached(font_id, font_size, "Hello,"),
                    "expected repeated word to be cached for {family} {size}px"
                );
                assert!(
                    fonts
                        .shaped_words
                        .is_word_cached(font_id, font_size, "AVATAR"),
                    "expected repeated word to be cached for {family} {size}px"
                );
            }
        }
    }

    #[test]
    fn empty_runs_preserve_tallest_ascent_and_descent() {
        let fonts = AppleTextSystem::new();
        let body = fonts.font_id(&font("Helvetica")).unwrap();
        let tall = fonts.font_id(&font("Baskerville")).unwrap();
        let text = "Café with an empty leading and trailing run";
        let runs = [
            FontRun {
                font_id: tall,
                len: 0,
            },
            FontRun {
                font_id: body,
                len: text.len(),
            },
            FontRun {
                font_id: tall,
                len: 0,
            },
        ];
        for pass in 0..3 {
            let expected = layout_uncached(&fonts, text, px(16.), &runs);
            let actual = fonts.layout_line(text, px(16.), &runs);
            assert_layout_matches(&actual, &expected, &format!("empty runs pass={pass}"));
        }
        assert!(fonts.shaped_words.is_word_cached(body, px(16.), "Café"));
    }

    #[test]
    fn two_hit_filter_skips_unique_words_and_admits_repeats() {
        let fonts = AppleTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        let font_size = px(15.);

        // Unique tokens must neither populate the word cache nor pay for `space_metrics`.
        for ix in 0..200 {
            let text = format!("uniqueA{ix} uniqueB{ix} uniqueC{ix}");
            let runs = [FontRun {
                font_id,
                len: text.len(),
            }];
            let expected = layout_uncached(&fonts, &text, font_size, &runs);
            let actual = fonts.layout_line(&text, font_size, &runs);
            assert_layout_matches(&actual, &expected, &format!("unique line {ix}"));
        }
        assert_eq!(fonts.shaped_words.current_text_len(), 0);
        assert_eq!(fonts.shaped_words.space_metrics_count(), 0);

        // Repeating one word within a single line admits only that word.
        let line1 = "repeat solo repeat";
        let runs1 = [FontRun {
            font_id,
            len: line1.len(),
        }];
        fonts.layout_line(line1, font_size, &runs1);
        assert!(
            fonts
                .shaped_words
                .is_word_cached(font_id, font_size, "repeat")
        );
        assert!(
            !fonts
                .shaped_words
                .is_word_cached(font_id, font_size, "solo")
        );

        // Seeing "solo" a second time admits it.
        let line2 = "solo another";
        let runs2 = [FontRun {
            font_id,
            len: line2.len(),
        }];
        fonts.layout_line(line2, font_size, &runs2);
        assert!(
            fonts
                .shaped_words
                .is_word_cached(font_id, font_size, "solo")
        );
        assert!(
            !fonts
                .shaped_words
                .is_word_cached(font_id, font_size, "another")
        );
    }

    #[test]
    fn fallback_color_and_missing_glyphs_match_core_text() {
        let fonts = AppleTextSystem::new();
        fonts
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!("../../gpui/test_fonts/GpuiTestColor.ttf")),
                Cow::Borrowed(include_bytes!(
                    "../../gpui/test_fonts/GpuiTestFallback-Regular.ttf"
                )),
            ])
            .unwrap();

        let mut primary = font("GpuiTestColor");
        primary.fallbacks = Some(FontFallbacks::from_fonts(vec!["GpuiTestFallback".into()]));
        let color_id = fonts.font_id(&primary).unwrap();
        let font_size = px(16.);

        // Color glyph + fallback glyph lines must match uncached Core Text identically and
        // never cache color/fallback words as primary glyphs.
        for text in ["x x", "y y", "x y x", "a b a"] {
            let runs = [FontRun {
                font_id: color_id,
                len: text.len(),
            }];
            for pass in 0..3 {
                let expected = layout_uncached(&fonts, text, font_size, &runs);
                let actual = fonts.layout_line(text, font_size, &runs);
                assert_layout_matches(
                    &actual,
                    &expected,
                    &format!("color/fallback {text:?} p={pass}"),
                );
            }
        }
        assert!(!fonts.shaped_words.is_word_cached(color_id, font_size, "x"));
        assert!(!fonts.shaped_words.is_word_cached(color_id, font_size, "y"));

        // Missing glyph reporting must fire identically on repeated single-run lines.
        struct TestSink(Arc<Mutex<Vec<Vec<MissingGlyph>>>>);
        impl MissingGlyphSink for TestSink {
            fn report(&self, glyphs: Vec<MissingGlyph>) {
                self.0.lock().unwrap().push(glyphs);
            }
        }
        let reported = Arc::new(Mutex::new(Vec::<Vec<MissingGlyph>>::new()));
        fonts.set_missing_glyph_sink(Some(Arc::new(TestSink(reported.clone()))));
        let courier = fonts.font_id(&font("Courier")).unwrap();
        // Private-use / unassigned codepoint is not plain LTR, while GpuiTestColor with a missing
        // glyph from ASCII exercises the `FallbackLine` handoff directly.
        let uncached_reports_before = reported.lock().unwrap().len();
        let text = "z z";
        let runs = [FontRun {
            font_id: color_id,
            len: text.len(),
        }];
        let expected = layout_uncached(&fonts, text, font_size, &runs);
        let expected_reports = reported.lock().unwrap()[uncached_reports_before..].to_vec();

        reported.lock().unwrap().clear();
        for pass in 0..3 {
            let actual = fonts.layout_line(text, font_size, &runs);
            assert_layout_matches(&actual, &expected, &format!("missing sink pass={pass}"));
        }
        let actual_reports = reported.lock().unwrap().clone();
        assert_eq!(actual_reports.len(), expected_reports.len() * 3);
        for chunk in actual_reports.chunks_exact(expected_reports.len().max(1)) {
            if !expected_reports.is_empty() {
                assert_eq!(chunk, expected_reports.as_slice());
            }
        }

        // Courier + Cyrillic fallback matches uncached Core Text across repeats.
        let cyrillic = "Привет мир Привет";
        let cyr_runs = [FontRun {
            font_id: courier,
            len: cyrillic.len(),
        }];
        for pass in 0..3 {
            let expected = layout_uncached(&fonts, cyrillic, font_size, &cyr_runs);
            let actual = fonts.layout_line(cyrillic, font_size, &cyr_runs);
            assert_layout_matches(&actual, &expected, &format!("courier cyrillic pass={pass}"));
        }
    }

    #[test]
    fn cache_stays_bounded_under_font_zoom_and_word_stream() {
        let fonts = AppleTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        // Exercise both a linearly scalable font (reuses a single entry) and `.SystemUIFont`
        // (size-dependent tracking/optical sizing that creates per-size entries and triggers
        // `MAX_SIZED_FONTS` / `MAX_CACHED_FONT_SIZES` bounds).
        let system_id = fonts.font_id(&font(".SystemUIFont")).unwrap();

        for target_id in [font_id, system_id] {
            for step in 0..(MAX_SIZED_FONTS + 40) {
                let font_size = px(10.0 + step as f32 * 0.125);
                let text = "zoom word zoom word";
                let runs = [FontRun {
                    font_id: target_id,
                    len: text.len(),
                }];
                fonts.layout_line(text, font_size, &runs);
                assert!(
                    fonts.shaped_words.space_metrics_count() <= MAX_SIZED_FONTS,
                    "space_metrics exceeded MAX_SIZED_FONTS at step {step}"
                );
                assert!(
                    fonts.shaped_words.cached_font_size_count() <= MAX_CACHED_FONT_SIZES,
                    "cached font sizes exceeded MAX_CACHED_FONT_SIZES at step {step}"
                );
            }
        }

        // Streaming repeated words past multiple generations must keep both generations bounded
        // while promoting hot words from `previous` into `current`.
        let fixed_size = px(14.0);
        let warm = "frequent frequent";
        fonts.layout_line(
            warm,
            fixed_size,
            &[FontRun {
                font_id,
                len: warm.len(),
            }],
        );
        assert!(
            fonts
                .shaped_words
                .is_word_cached(font_id, fixed_size, "frequent")
        );

        let stream_steps = (MAX_SHAPED_WORD_TEXT * 3) / 16;
        for step in 0..stream_steps {
            let text = format!("frequent streamword{step:05} streamword{step:05}");
            let runs = [FontRun {
                font_id,
                len: text.len(),
            }];
            fonts.layout_line(&text, fixed_size, &runs);
            assert!(
                fonts.shaped_words.current_text_len()
                    <= MAX_SHAPED_WORD_TEXT + MAX_CACHED_WORD_BYTES,
                "current generation text_len exceeded bound at step {step}"
            );
            assert!(
                fonts.shaped_words.previous_text_len()
                    <= MAX_SHAPED_WORD_TEXT + MAX_CACHED_WORD_BYTES,
                "previous generation text_len exceeded bound at step {step}"
            );
            assert!(
                fonts
                    .shaped_words
                    .is_word_cached(font_id, fixed_size, "frequent"),
                "hot word was lost during generation rotation at step {step}"
            );
        }
    }

    #[test]
    fn concurrent_word_layout_matches_single_threaded_and_never_deadlocks() {
        let fonts = Arc::new(AppleTextSystem::new());
        let helvetica = fonts.font_id(&font("Helvetica")).unwrap();
        let system = fonts.font_id(&font(".SystemUIFont")).unwrap();
        let samples = [
            (helvetica, px(14.0), "Hello, World! To We Yo AVATAR Wafer"),
            (helvetica, px(14.0), "Hello, World! partial miss at end"),
            (helvetica, px(14.0), "freshstart Hello, World! AVATAR Wafer"),
            (
                system,
                px(13.0),
                "fn main() -> Result<(), Error> // tracking",
            ),
            (system, px(13.0), "Съешь ещё этих мягких французских булок"),
            (helvetica, px(16.0), "   spaced   words   here   "),
        ];

        let expected: Vec<String> = samples
            .iter()
            .map(|&(font_id, font_size, text)| {
                let runs = [FontRun {
                    font_id,
                    len: text.len(),
                }];
                format!("{:?}", layout_uncached(&fonts, text, font_size, &runs))
            })
            .collect();

        // Hold a shared read lock on `fonts.state` on the main thread while 8 worker threads
        // concurrently shape, miss, partially hit, and promote words.
        let _state_read = fonts.state.read();
        let barrier = Arc::new(Barrier::new(8));
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let fonts = fonts.clone();
                let barrier = barrier.clone();
                let expected = &expected;
                scope.spawn(move || {
                    barrier.wait();
                    for round in 0..25 {
                        let ix = (worker + round) % samples.len();
                        let (font_id, font_size, text) = samples[ix];
                        let runs = [FontRun {
                            font_id,
                            len: text.len(),
                        }];
                        let actual = format!("{:?}", fonts.layout_line(text, font_size, &runs));
                        assert_eq!(
                            actual, expected[ix],
                            "worker {worker} round {round} mismatch on {text:?}"
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn merge_from_rejects_mismatched_boundary_metrics() {
        let make_word =
            |left: f64, before_space: f64, end: f64, left_sp: bool, right_sp: bool| ShapedWord {
                glyphs: Box::new([
                    ShapedWordGlyph {
                        id: 42,
                        index: 0,
                        x: 0.0,
                        y: 0.0,
                    },
                    ShapedWordGlyph {
                        id: 43,
                        index: 1,
                        x: 7.25,
                        y: 0.0,
                    },
                ]),
                fallback_runs: None,
                left_space_kern: left,
                width_before_space: before_space,
                width_end: end,
                observed_contexts: context_bit(left_sp, right_sp),
            };

        // Compatible merges populate missing metrics and accept tiny floating-point noise.
        let mut merged = make_word(f64::NAN, 14.5, f64::NAN, false, true);
        let middle = make_word(-0.26, 14.5 + 1e-7, f64::NAN, true, true);
        assert!(merged.merge_from(&middle));
        assert_eq!(merged.left_space_kern, -0.26);
        assert_eq!(merged.width_before_space, 14.5);
        assert!(merged.width_end.is_nan());

        let end_word = make_word(-0.26 - 1e-7, f64::NAN, 14.75, true, false);
        assert!(merged.merge_from(&end_word));
        assert_eq!(merged.width_end, 14.75);
        assert_eq!(
            merged.observed_contexts,
            context_bit(false, true) | context_bit(true, true) | context_bit(true, false)
        );

        // Disagreeing `left_space_kern`, `width_before_space`, or `width_end` must be rejected.
        let mut a = merged.clone();
        assert!(!a.merge_from(&make_word(0.0, f64::NAN, 14.75, true, false)));
        let mut b = merged.clone();
        assert!(!b.merge_from(&make_word(-0.26, 14.76, f64::NAN, true, true)));
        let mut c = merged.clone();
        assert!(!c.merge_from(&make_word(f64::NAN, f64::NAN, 15.0, false, false)));

        // `insert_word` must mark a rejected word uncacheable (`None`) in both current and
        // rotated previous generations.
        let key = (FontId(0), 13.0f32.to_bits());
        let mut state = ShapedWordCacheState::default();
        state.insert_word(key, "Ta", Some(merged.clone()));
        assert!(state.current.fonts[&key].words["Ta"].is_some());
        state.insert_word(key, "Ta", Some(make_word(0.0, 14.5, f64::NAN, true, true)));
        assert!(state.current.fonts[&key].words["Ta"].is_none());

        let mut rotated = ShapedWordCacheState::default();
        rotated.insert_word(key, "To", Some(merged));
        rotated.previous = std::mem::take(&mut rotated.current);
        rotated.insert_word(
            key,
            "To",
            Some(make_word(-0.26, 15.0, f64::NAN, true, true)),
        );
        assert!(rotated.current.fonts[&key].words["To"].is_none());
    }

    #[test]
    fn mixed_script_lines_skip_word_cache_while_single_script_lines_cache() {
        assert_eq!(
            classify_cacheable_line("Hello, World! 12:30 €5", false),
            Some(CacheableLineKind::Ltr)
        );
        assert_eq!(
            classify_cacheable_line("Hello, World! 12:30", true),
            Some(CacheableLineKind::Ltr)
        );
        assert_eq!(
            classify_cacheable_line("Café naïve — 100€", false),
            Some(CacheableLineKind::Ltr)
        );
        assert_eq!(
            classify_cacheable_line("Τα ΑΥ — 12:30 €5", false),
            Some(CacheableLineKind::Ltr)
        );
        assert_eq!(
            classify_cacheable_line("Привет мир — 12:30 №5", false),
            Some(CacheableLineKind::Ltr)
        );
        assert_eq!(
            classify_cacheable_line("12:30 — 7. €5", false),
            Some(CacheableLineKind::Ltr)
        );

        assert_eq!(classify_cacheable_line("the Τα", false), None);
        assert_eq!(classify_cacheable_line("Τα W", false), None);
        assert_eq!(classify_cacheable_line("the Привет", false), None);
        assert_eq!(classify_cacheable_line("д. W", false), None);
        assert_eq!(classify_cacheable_line("Τα д.", false), None);
        assert_eq!(classify_cacheable_line("Τα \u{03E2}", false), None);

        for &(family, weight) in &[
            ("STIX Two Text", FontWeight::NORMAL),
            ("STIX Two Text", FontWeight::BOLD),
            ("STIX Two Math", FontWeight::NORMAL),
            ("SignPainter", FontWeight::NORMAL),
            ("SignPainter", FontWeight::BOLD),
        ] {
            let fonts = AppleTextSystem::new();
            let mut f = font(family);
            f.weight = weight;
            let Ok(font_id) = fonts.font_id(&f) else {
                continue;
            };
            let size = px(13.0);

            // Mixed-script lines must match Core Text and must never poison the cache.
            for line in ["the Τα the Τα", "Τα W Τα W", "д. W д. W", "Τα д. Τα д."] {
                let runs = [FontRun {
                    font_id,
                    len: line.len(),
                }];
                for pass in 0..3 {
                    let expected = layout_uncached(&fonts, line, size, &runs);
                    let actual = fonts.layout_line(line, size, &runs);
                    assert_layout_matches(
                        &actual,
                        &expected,
                        &format!("{family} {weight:?} mixed {line:?} pass={pass}"),
                    );
                }
            }
            assert_eq!(fonts.shaped_words.current_text_len(), 0);

            // Single-script Latin, Greek, and Cyrillic lines still cache and stay exact.
            for (line, repeated_word) in [
                ("the W 12:30 the W", "W"),
                ("Τα ΑΥ 12:30 Τα ΑΥ", "Τα"),
                ("Привет мир Привет мир", "Привет"),
            ] {
                let runs = [FontRun {
                    font_id,
                    len: line.len(),
                }];
                for pass in 0..3 {
                    let expected = layout_uncached(&fonts, line, size, &runs);
                    let actual = fonts.layout_line(line, size, &runs);
                    assert_layout_matches(
                        &actual,
                        &expected,
                        &format!("{family} {weight:?} single-script {line:?} pass={pass}"),
                    );
                }
                // Only assert caching when the font natively covers the script (no fallback).
                let has_native_glyphs = repeated_word
                    .chars()
                    .all(|ch| fonts.glyph_for_char(font_id, ch).is_some());
                if has_native_glyphs {
                    assert!(
                        fonts
                            .shaped_words
                            .is_word_cached(font_id, size, repeated_word),
                        "expected {repeated_word:?} to be cached in {family} {weight:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn font_word_cache_support_skips_cross_word_fonts_and_preserves_common_fonts() {
        assert_eq!(std::mem::size_of::<ShapedWordGlyph>(), 16);

        let fonts = AppleTextSystem::new();
        let warm_line = "Hello world Hello world";
        let size = px(14.0);

        for family in [
            ".SystemUIFont",
            "Menlo",
            "Monaco",
            "Helvetica",
            "Helvetica Neue",
            "Times New Roman",
            "Georgia",
            "Baskerville",
            "Avenir",
        ] {
            let Ok(font_id) = fonts.font_id(&font(family)) else {
                continue;
            };
            let runs = [FontRun {
                font_id,
                len: warm_line.len(),
            }];
            fonts.layout_line(warm_line, size, &runs);
            assert_eq!(
                fonts.shaped_words.font_support(font_id),
                Some(FontWordCacheSupport::Full),
                "common font {family} should retain Full word cache support"
            );
            assert!(
                fonts.shaped_words.is_word_cached(font_id, size, "Hello"),
                "common font {family} should cache repeated words"
            );
        }

        // Cross-word calligraphic / contextual-space fonts must be skipped and match Core Text.
        for &(family, samples) in &[
            (
                "Zapfino",
                &[
                    "the of the of",
                    "the ",
                    "the  ",
                    "the off THE != V. To Wolf Ta ",
                ][..],
            ),
            (
                "Apple Chancery",
                &["x 'a' x 'a'", "'a'", "x \"No\" x \"No\"", "\"No\""][..],
            ),
            (
                "Publico Text",
                &["5 % 5 %", "a % a %", "1 ½ 1 ½", "a ½"][..],
            ),
        ] {
            let Ok(font_id) = fonts.font_id(&font(family)) else {
                continue;
            };
            for &text in samples {
                let runs = [FontRun {
                    font_id,
                    len: text.len(),
                }];
                for pass in 0..3 {
                    let expected = layout_uncached(&fonts, text, size, &runs);
                    let actual = fonts.layout_line(text, size, &runs);
                    assert_layout_matches(
                        &actual,
                        &expected,
                        &format!("{family} {text:?} pass={pass}"),
                    );
                }
            }
            assert_eq!(
                fonts.shaped_words.font_support(font_id),
                Some(FontWordCacheSupport::Unsupported),
                "cross-word font {family} must be marked Unsupported"
            );
            assert!(!fonts.shaped_words.is_word_cached(font_id, size, "the"));
        }

        // Boundary-sensitive code font (JetBrains Mono): still caches normal code tokens while
        // keeping space-adjacent `\/` and `/\` ligatures exact in all cache orders and partial hits.
        if let Ok(jb_id) = fonts.font_id(&font("JetBrains Mono")) {
            let jb_samples = [
                "fn main() -> Result<(), Error> fn main()",
                "a \\/ b",
                "a \\/ b",
                "\\/ b",
                "a \\/",
                "a /\\ b",
                "a /\\ b",
                "/\\ b",
                "a /\\",
                "fn main() -> \\/ Result<(), Error>",
                "\\/ fn main() -> Result<(), Error> \\/",
            ];
            for text in jb_samples {
                let runs = [FontRun {
                    font_id: jb_id,
                    len: text.len(),
                }];
                let expected = layout_uncached(&fonts, text, size, &runs);
                let actual = fonts.layout_line(text, size, &runs);
                assert_layout_matches(&actual, &expected, &format!("JetBrains Mono {text:?}"));
            }
            assert_eq!(
                fonts.shaped_words.font_support(jb_id),
                Some(FontWordCacheSupport::BoundarySensitive)
            );
            assert!(fonts.shaped_words.is_word_cached(jb_id, size, "fn"));
        }
    }

    /// Lines of random words look the same whether their words are cached or not, in all fonts.
    #[test]
    fn random_lines_match_core_text_in_every_installed_font() {
        const WORDS: [&str; 53] = [
            "the",
            "The",
            "THE",
            "of",
            "off",
            "fi",
            "AV",
            "Ta",
            "To",
            "Wolf",
            "W",
            "V.",
            "T",
            "f",
            "x",
            "10x20",
            "12:30",
            "7.",
            "(A)",
            "(a)",
            "-",
            "—",
            "->",
            "…",
            "“No”",
            "‘a’",
            "&",
            "@me",
            "!=",
            "§",
            "°",
            "€5",
            "Привет",
            "ГУ",
            "д.",
            "ёлка",
            "Τα",
            "ΑΥ",
            "é",
            "Q",
            "'a'",
            "\"No\"",
            "\\/",
            "/\\",
            "東京駅",
            "今日は",
            "오늘은",
            "公園",
            "✓",
            "⭐",
            "😀",
            "🎉",
            "👍🏽",
        ];
        const SPACES: [&str; 6] = [" ", " ", " ", " ", "  ", "   "];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 20) as usize % limit
        };
        let glyphs = |layout: &LineLayout| {
            let glyphs = layout.runs.iter().flat_map(|run| &run.glyphs);
            glyphs
                .map(|glyph| (glyph.id, glyph.index, f32::from(glyph.position.x)))
                .collect::<Vec<_>>()
        };

        let mut families = AppleTextSystem::new().all_font_names();
        families.push(".SystemUIFont".into());
        families.sort();
        families.dedup();

        // Always test known edge-case and core families deeply (including bold weights that have
        // distinct shaping tables), plus sweep every installed family on this system.
        let mut targets: Vec<(String, FontWeight, usize)> = [
            ("STIX Two Text", FontWeight::NORMAL, 300),
            ("STIX Two Text", FontWeight::BOLD, 300),
            ("STIX Two Math", FontWeight::NORMAL, 300),
            ("SignPainter", FontWeight::NORMAL, 300),
            ("SignPainter", FontWeight::BOLD, 300),
            ("Zapfino", FontWeight::NORMAL, 300),
            ("Apple Chancery", FontWeight::NORMAL, 300),
            ("Publico Text", FontWeight::NORMAL, 300),
            (".SystemUIFont", FontWeight::NORMAL, 300),
            ("Menlo", FontWeight::NORMAL, 300),
            ("Helvetica Neue", FontWeight::NORMAL, 300),
            ("Times New Roman", FontWeight::NORMAL, 300),
            ("Baskerville", FontWeight::NORMAL, 300),
            ("JetBrains Mono", FontWeight::NORMAL, 300),
        ]
        .into_iter()
        .map(|(family, weight, rounds)| (family.to_string(), weight, rounds))
        .collect();
        for family in families {
            if !targets
                .iter()
                .any(|(f, w, _)| f == &family && *w == FontWeight::NORMAL)
            {
                targets.push((family, FontWeight::NORMAL, 90));
            }
        }

        let mut wrong = std::collections::BTreeMap::new();
        for (family, weight, rounds) in targets {
            let fonts = AppleTextSystem::new();
            let mut f = font(family.clone());
            f.weight = weight;
            let Ok(font_id) = fonts.font_id(&f) else {
                continue;
            };
            for round in 0..rounds {
                let size = px([13., 15.5, 34.][round % 3]);
                let mut text = String::new();
                for _ in 0..1 + below(9) {
                    text.push_str(WORDS[below(WORDS.len())]);
                    text.push_str(SPACES[below(SPACES.len())]);
                }
                let runs = [FontRun {
                    len: text.len(),
                    font_id,
                }];
                let cached = glyphs(&fonts.layout_line(&text, size, &runs));
                let expected = glyphs(&layout_uncached(&fonts, &text, size, &runs));
                let is_same = cached.len() == expected.len()
                    && cached.iter().zip(&expected).all(|(cached, expected)| {
                        (cached.0, cached.1) == (expected.0, expected.1)
                            && (cached.2 - expected.2).abs() < 1e-3
                    });
                if !is_same {
                    wrong
                        .entry((family.clone(), weight.0 as u32))
                        .or_insert(text);
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn cjk_emoji_and_symbol_words_cache_and_match_core_text() {
        let fonts = AppleTextSystem::new();
        fonts
            .add_fonts(vec![Cow::Borrowed(include_bytes!(
                "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
            ))])
            .unwrap();
        let font_ids = [".SystemUIFont", "IBM Plex Sans", "Helvetica", "Menlo"]
            .map(|family| (family, fonts.font_id(&font(family)).unwrap()));

        let lines = [
            "0. 今天天气很好，我们一起去公园散步吧，然后再去吃午饭，你觉得怎么样",
            "1. 今天天气很好，我们一起去公园散步吧，然后再去吃午饭，你觉得怎么样",
            "2. 今天天气很好，我们一起去公园散步吧，然后再去吃午饭，你觉得怎么样",
            "0. 今日は天気がいいので、公園を散歩してから、お昼ご飯を食べに行きましょう",
            "1. 今日は天気がいいので、公園を散歩してから、お昼ご飯を食べに行きましょう",
            "2. 今日は天気がいいので、公園を散歩してから、お昼ご飯を食べに行きましょう",
            "0. 오늘은 날씨가 좋으니 공원에서 산책하고 점심을 먹으러 갑시다",
            "1. 오늘은 날씨가 좋으니 공원에서 산책하고 점심을 먹으러 갑시다",
            "2. 오늘은 날씨가 좋으니 공원에서 산책하고 점심을 먹으러 갑시다",
            "0. Съешь ещё этих мягких булок, да выпей чаю 😀",
            "1. Съешь ещё этих мягких булок, да выпей чаю 😀",
            "2. Съешь ещё этих мягких булок, да выпей чаю 😀",
            "0. ✓ Съешь ещё этих мягких булок, да выпей чаю ⭐",
            "1. ✓ Съешь ещё этих мягких булок, да выпей чаю ⭐",
            "2. ✓ Съешь ещё этих мягких булок, да выпей чаю ⭐",
            "0 See you at 東京駅 around six, the train leaves at 18:24 🎉",
            "1 See you at 東京駅 around six, the train leaves at 18:24 🎉",
            "2 See you at 東京駅 around six, the train leaves at 18:24 🎉",
            "0 Let me know when you arrive 👍🏽",
            "1 Let me know when you arrive 👍🏽",
            "2 Let me know when you arrive 👍🏽",
            // Multi-glyph emoji sequences (ZWJ, VS16, adjacent emoji) exercising cluster joining.
            "0 family 👨‍👩‍👧‍👦 dev 👩‍💻 heart ❤️ cluster 👍🏽🎉 end",
            "1 family 👨‍👩‍👧‍👦 dev 👩‍💻 heart ❤️ cluster 👍🏽🎉 end",
            "2 family 👨‍👩‍👧‍👦 dev 👩‍💻 heart ❤️ cluster 👍🏽🎉 end",
            // Partial-hit with a missing emoji/CJK token at start, middle, and end.
            "🆕 See you at 東京駅 around six, the train leaves at 18:24 🎉",
            "See you at 大阪駅 around six, the train leaves at 18:24 🎉",
            "See you at 東京駅 around six, the train leaves at 18:24 🚀",
        ];

        for (family, font_id) in font_ids {
            let size = px(14.0);
            for pass in 0..3 {
                for &text in &lines {
                    let runs = [FontRun {
                        font_id,
                        len: text.len(),
                    }];
                    let expected = layout_uncached(&fonts, text, size, &runs);
                    let actual = fonts.layout_line(text, size, &runs);
                    assert_layout_matches(
                        &actual,
                        &expected,
                        &format!("{family} pass={pass} {text:?}"),
                    );
                }
            }
            for cached_word in [
                "今天天气很好，我们一起去公园散步吧，然后再去吃午饭，你觉得怎么样",
                "今日は天気がいいので、公園を散歩してから、お昼ご飯を食べに行きましょう",
                "오늘은",
                "공원에서",
                "東京駅",
                "😀",
                "✓",
                "⭐",
                "🎉",
                "👍🏽",
                "👨‍👩‍👧‍👦",
            ] {
                assert!(
                    fonts
                        .shaped_words
                        .is_word_cached(font_id, size, cached_word),
                    "expected {cached_word:?} to be cached for {family}"
                );
            }
        }
    }

    #[test]
    fn emoji_joiner_and_rtl_boundary_guards_reject_unsafe_text() {
        // Valid interior emoji sequences, symbols, CJK, interior marks, Devanagari, and Thai.
        for accepted in [
            "👍🏽",
            "hello 👍🏽 world",
            "👨‍👩‍👧‍👦",
            "hello 👨‍👩‍👧‍👦 👩‍💻 ❤️ 1\u{20e3}",
            "See you at 東京駅 around six 🎉",
            "✓ Привет ⭐ 😀",
            "0. 今天天气很好，我们一起去公园",
            "0. 今日は天気がいいので、公園",
            "0. 오늘은 날씨가 좋으니 공원에서",
            "e\u{0301}",
            "а\u{0483}",
            "नमस्ते",
            "สวัสดี",
        ] {
            assert_eq!(
                classify_cacheable_line(accepted, false),
                Some(CacheableLineKind::Ltr),
                "expected {accepted:?} to be classified as LTR"
            );
        }

        // Valid single-RTL-script lines route to the bidi word cache.
        for accepted_bidi in ["سلام، امروز", "می\u{200c}خواهی", "שלום"] {
            assert_eq!(
                classify_cacheable_line(accepted_bidi, false),
                Some(CacheableLineKind::Bidi),
                "expected {accepted_bidi:?} to be classified as Bidi"
            );
        }

        // Unsafe joiner, modifier, mark, ZWNJ, Jamo, halfwidth dakuten, and non-ASCII space boundaries.
        for rejected in [
            "\u{200d}👨",
            "👨\u{200d}",
            "👨\u{200d} 👩",
            "👨 \u{200d}👩",
            "👨\u{200d}\u{200d}👩",
            "\u{fe0f}",
            "\u{fe0f}a",
            "a \u{fe0f}",
            "👍 \u{1f3fd}",
            "\u{1f3fd}",
            "1 \u{20e3}",
            "👨\u{200d}\u{fe0f}",
            "\u{0301}e",
            "a \u{0301}b",
            "\u{0483}а",
            "а \u{0483}б",
            "\u{200c}سلام",
            "سلام\u{200c}",
            "می \u{200c}خواهی",
            "می\u{200c} خواهی",
            "\u{1100}\u{1161}",
            "ｶ\u{ff9e}",
            "a\u{3000}b",
        ] {
            assert_eq!(
                classify_cacheable_line(rejected, false),
                None,
                "expected {rejected:?} to be rejected"
            );
        }
    }

    #[test]
    fn linear_scalable_font_detection_and_cross_size_word_parity() {
        let fonts = AppleTextSystem::new();
        fonts
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!(
                    "../../../assets/fonts/lilex/Lilex-Regular.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
                )),
                Cow::Borrowed(include_bytes!("../../gpui/test_fonts/GpuiTestBitmap.ttf")),
                Cow::Borrowed(include_bytes!("../../gpui/test_fonts/GpuiTestVariable.ttf")),
                Cow::Borrowed(include_bytes!(
                    "../../gpui/test_fonts/GpuiTestWeightAxis.ttf"
                )),
            ])
            .unwrap();

        for linear_family in ["Lilex", "IBM Plex Sans", "Helvetica", "Menlo"] {
            let id = fonts.font_id(&font(linear_family)).unwrap();
            let native = fonts.state.read().fonts[id.0].font.native_font();
            assert!(
                font_scales_linearly(&native),
                "expected {linear_family} to scale linearly"
            );
        }
        for non_linear_family in [
            ".SystemUIFont",
            "GpuiTestBitmap",
            "GpuiTestVariable",
            "GpuiTestWeightAxis",
        ] {
            let id = fonts.font_id(&font(non_linear_family)).unwrap();
            let native = fonts.state.read().fonts[id.0].font.native_font();
            assert!(
                !font_scales_linearly(&native),
                "expected {non_linear_family} to be marked non-linear"
            );
        }

        // Synthetic OpenType table checks exercising `FeatureVariations`, `GPOS` Device bits,
        // and `Anchor` format 3 guards.
        let ot_header_v1_1_with_fv: [u8; 14] = [
            0, 1, 0, 1, // major=1, minor=1
            0, 14, 0, 14, 0, 14, // script/feature/lookup offsets
            0, 0, 0, 14, // non-zero FeatureVariations offset
        ];
        assert_eq!(
            ot_has_feature_variations(&ot_header_v1_1_with_fv),
            Some(true)
        );
        assert_eq!(
            gpos_is_linearly_scalable(&ot_header_v1_1_with_fv),
            Some(false)
        );

        let build_single_pos_gpos = |value_format: u16| -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&[0, 1, 0, 0, 0, 10, 0, 10, 0, 10]); // GPOS v1.0, ll_off=10
            b.extend_from_slice(&[0, 1, 0, 4]); // LookupList: count=1, lookup[0]=+4 (off 14)
            b.extend_from_slice(&[0, 1, 0, 0, 0, 1, 0, 8]); // Lookup type=1, subcount=1, sub=+8 (off 22)
            b.extend_from_slice(&[0, 1, 0, 6]); // SinglePos fmt=1, cov_off=6
            b.extend_from_slice(&value_format.to_be_bytes());
            b
        };
        assert_eq!(
            gpos_is_linearly_scalable(&build_single_pos_gpos(0x0004)),
            Some(true)
        );
        assert_eq!(
            gpos_is_linearly_scalable(&build_single_pos_gpos(0x0044)),
            Some(false)
        );

        let build_cursive_gpos = |anchor_format: u16| -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&[0, 1, 0, 0, 0, 10, 0, 10, 0, 10]); // GPOS v1.0, ll_off=10
            b.extend_from_slice(&[0, 1, 0, 4]); // LookupList: count=1, lookup[0]=+4 (off 14)
            b.extend_from_slice(&[0, 3, 0, 0, 0, 1, 0, 8]); // Lookup type=3 (Cursive), sub=+8 (off 22)
            // CursivePos subtable at off 22: fmt=1, cov=0, entryExitCount=1, entry=10, exit=0
            b.extend_from_slice(&[0, 1, 0, 0, 0, 1, 0, 10, 0, 0]);
            // Anchor at sub+10:
            b.extend_from_slice(&anchor_format.to_be_bytes());
            b.extend_from_slice(&[0, 0, 0, 0]);
            b
        };
        assert_eq!(
            gpos_is_linearly_scalable(&build_cursive_gpos(1)),
            Some(true)
        );
        assert_eq!(
            gpos_is_linearly_scalable(&build_cursive_gpos(3)),
            Some(false)
        );

        // Cross-size word cache parity for linear fonts AND mixed linear-primary + non-linear
        // emoji fallback (`Apple Color Emoji` steps discretely across sizes and must NOT scale).
        let plex_id = fonts.font_id(&font("IBM Plex Sans")).unwrap();
        let fresh = AppleTextSystem::new();
        fresh
            .add_fonts(vec![Cow::Borrowed(include_bytes!(
                "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
            ))])
            .unwrap();
        let fresh_plex = fresh.font_id(&font("IBM Plex Sans")).unwrap();

        let sizes = [9.0f32, 11.0997, 13.5, 16.0, 20.0, 28.0, 48.0];
        let text = "Hello, World! To We Yo AVATAR Wafer fi fl";
        for &size in &sizes {
            let runs = [FontRun {
                font_id: fresh_plex,
                len: text.len(),
            }];
            for pass in 0..2 {
                let expected = layout_uncached(&fresh, text, px(size), &runs);
                let actual = fresh.layout_line(text, px(size), &runs);
                assert_layout_matches(&actual, &expected, &format!("linear {size}px pass={pass}"));
            }
        }
        assert_eq!(fresh.shaped_words.space_metrics_count(), 1);
        assert_eq!(fresh.shaped_words.cached_font_size_count(), 1);

        // Mixed linear primary + discrete-strike emoji fallback must match Core Text at EVERY size.
        let emoji_line = "See you at 東京駅 around six, the train leaves at 18:24 🎉";
        for &size in &[12.0f32, 16.0, 20.0, 28.0, 32.0] {
            let runs = [FontRun {
                font_id: plex_id,
                len: emoji_line.len(),
            }];
            for pass in 0..3 {
                let expected = layout_uncached(&fonts, emoji_line, px(size), &runs);
                let actual = fonts.layout_line(emoji_line, px(size), &runs);
                assert_layout_matches(
                    &actual,
                    &expected,
                    &format!("mixed linear+emoji {size}px pass={pass}"),
                );
            }
        }
    }

    #[test]
    fn complex_ltr_scripts_cache_and_match_core_text() {
        // Boundary guards: combining marks / Indic / Thai marks cannot start a line or follow space.
        for rejected in [
            "\u{0301}e",
            "a \u{0301}b",
            "\u{094d}क",
            "क \u{093f}म",
            "\u{0e31}ก",
            "ก \u{0e48}ข",
            "\u{0483}а",
            "а \u{0483}б",
            "hello नमस्ते", // mixed Latin + Devanagari alphabetic scripts
            "hello สวัสดี", // mixed Latin + Thai alphabetic scripts
        ] {
            assert!(
                super::classify_cacheable_line(rejected, false).is_none(),
                "expected {rejected:?} to be rejected"
            );
        }

        let fonts = AppleTextSystem::new();
        fonts
            .add_fonts(vec![Cow::Borrowed(include_bytes!(
                "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
            ))])
            .unwrap();
        let font_ids = [".SystemUIFont", "IBM Plex Sans", "Helvetica", "Menlo"]
            .map(|family| (family, fonts.font_id(&font(family)).unwrap()));

        let lines = [
            "0. नमस्ते, आज मौसम बहुत अच्छा है, क्या हम शाम को पार्क में घूमने चलें और फिर खाना खाएँ?",
            "1. नमस्ते, आज मौसम बहुत अच्छा है, क्या हम शाम को पार्क में घूमने चलें और फिर खाना खाएँ?",
            "2. नमस्ते, आज मौसम बहुत अच्छा है, क्या हम शाम को पार्क में घूमने चलें और फिर खाना खाएँ?",
            "3. नमस्ते, आज मौसम बहुत अच्छा है, क्या हम शाम को पार्क में घूमने चलें और फिर खाना खाएँ?",
            "0. हि पार्टी नमस्ते आज",
            "1. हि पार्टी नमस्ते आज",
            "0. สวัสดี วันนี้อากาศดีมาก ไปเดินเล่น ที่สวนกันไหม แล้วค่อยไปกินข้าว",
            "1. สวัสดี วันนี้อากาศดีมาก ไปเดินเล่น ที่สวนกันไหม แล้วค่อยไปกินข้าว",
            "2. สวัสดี วันนี้อากาศดีมาก ไปเดินเล่น ที่สวนกันไหม แล้วค่อยไปกินข้าว",
            "0. มนุษย์ทั้งหลายเกิดมามีอิสระและเสมอภาคกันในเกียรติศักดิ์ และสิทธิ",
            "1. มนุษย์ทั้งหลายเกิดมามีอิสระและเสมอภาคกันในเกียรติศักดิ์ และสิทธิ",
            "2. มนุษย์ทั้งหลายเกิดมามีอิสระและเสมอภาคกันในเกียรติศักดิ์ และสิทธิ",
            "cafe\u{301} au lait cafe\u{301} au lait ",
            "0. cafe\u{301} au lait re\u{301}sume\u{301}",
            "1. cafe\u{301} au lait re\u{301}sume\u{301}",
            "2. cafe\u{301} au lait re\u{301}sume\u{301}",
            "0. Tiếng Việt rất đẹp",
            "1. Tiếng Việt rất đẹp",
            "2. Tiếng Việt rất đẹp",
        ];

        for (family, font_id) in font_ids {
            let size = px(14.0);
            for pass in 0..3 {
                for &text in &lines {
                    let runs = [FontRun {
                        font_id,
                        len: text.len(),
                    }];
                    let expected = layout_uncached(&fonts, text, size, &runs);
                    let actual = fonts.layout_line(text, size, &runs);
                    assert_layout_matches(
                        &actual,
                        &expected,
                        &format!("{family} pass={pass} {text:?}"),
                    );
                }
            }
            for cached_word in [
                "नमस्ते,",
                "खाएँ?",
                "สวัสดี",
                "มนุษย์ทั้งหลายเกิดมามีอิสระและเสมอภาคกันในเกียรติศักดิ์",
                "cafe\u{301}",
                "Việt",
            ] {
                assert!(
                    fonts
                        .shaped_words
                        .is_word_cached(font_id, size, cached_word),
                    "expected {cached_word:?} to be cached for {family}"
                );
            }
        }
    }

    #[test]
    fn rtl_and_bidi_words_cache_and_match_core_text() {
        // Boundary guards: mirrored brackets, bidi controls, space-adjacent marks or ZWNJ must be rejected.
        for rejected in [
            "(שלום)",
            "[مرحبا]",
            "\u{202e}שלום",
            "\u{200f}שלום",
            "\u{200c}سلام",
            "سلام\u{200c}",
            "می \u{200c}خواهی",
            "می\u{200c} خواهی",
            "می\u{200c}\u{200c}خواهی",
            "\u{064e}سلام",
            "سلام \u{064e}عالم",
            "\u{05b8}שלום",
            "שלום \u{05b8}עולם",
            "שלום سلام", // mixed Hebrew + Arabic RTL scripts
        ] {
            assert!(
                super::classify_cacheable_line(rejected, false).is_none(),
                "expected {rejected:?} to be rejected"
            );
        }

        let fonts = AppleTextSystem::new();
        fonts
            .add_fonts(vec![
                Cow::Borrowed(include_bytes!(
                    "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../gpui_visual_tests/fonts/noto/NotoSansHebrew-Regular.ttf"
                )),
                Cow::Borrowed(include_bytes!(
                    "../../gpui_visual_tests/fonts/noto/NotoSansArabic-Regular.ttf"
                )),
            ])
            .unwrap();
        let font_ids = [
            (
                ".SystemUIFont",
                fonts.font_id(&font(".SystemUIFont")).unwrap(),
            ),
            (
                "IBM Plex Sans",
                fonts.font_id(&font("IBM Plex Sans")).unwrap(),
            ),
            ("Helvetica", fonts.font_id(&font("Helvetica")).unwrap()),
            ("Menlo", fonts.font_id(&font("Menlo")).unwrap()),
            (
                "IBM Plex Sans + Noto",
                fonts
                    .font_id(&gpui::Font {
                        fallbacks: Some(gpui::FontFallbacks::from_fonts(vec![
                            "Noto Sans Hebrew".into(),
                            "Noto Sans Arabic".into(),
                        ])),
                        ..font("IBM Plex Sans")
                    })
                    .unwrap(),
            ),
        ];

        let lines = [
            "0. سلام، امروز هوا خیلی خوب است، می\u{200c}خواهی بعد از ظهر با هم به پارک برویم؟",
            "1. سلام، امروز هوا خیلی خوب است، می\u{200c}خواهی بعد از ظهر با هم به پارک برویم؟",
            "2. سلام، امروز هوا خیلی خوب است، می\u{200c}خواهی بعد از ظهر با هم به پارک برویم؟",
            "128. سلام، امروز هوا خیلی خوب است، می\u{200c}خواهی بعد از ظهر با هم به پارک برویم؟",
            "0. שלום, היום מזג האוויר נעים מאוד, אולי נלך יחד לפארק ואחר כך נאכל ארוחת צהריים?",
            "1. שלום, היום מזג האוויר נעים מאוד, אולי נלך יחד לפארק ואחר כך נאכל ארוחת צהריים?",
            "2. שלום, היום מזג האוויר נעים מאוד, אולי נלך יחד לפארק ואחר כך נאכל ארוחת צהריים?",
            "128. שלום, היום מזג האוויר נעים מאוד, אולי נלך יחד לפארק ואחר כך נאכל ארוחת צהריים?",
            "مَرْحَبًا بِالْعَالَمِ مَرْحَبًا بِالْعَالَمِ ",
            "שלום לכולם שלום לכולם ",
            "1234 مرحبا بالعالم هذه رسالة طويلة للالتفاف",
            "5678 مرحبا بالعالم هذه رسالة طويلة للالتفاف",
            "9999 مرحبا بالعالم هذه رسالة طويلة للالتفاف",
            "מחיר המוצר הוא 100 שקלים בלבד עד סוף החודש",
            "מחיר המוצר הוא 250 שקלים בלבד עד סוף החודש",
            "שלום לכולם 1234 שלום לכולם  ",
            "שלום לכולם 5678 שלום לכולם  ",
            "Before אבגדה after 12 items  ",
            "Before אבגדה after 99 items  ",
            "مَرْحَبًا بِالْعَالَمِ 1234  ",
            "مَرْحَبًا بِالْعَالَمِ 5678  ",
            "في ل\u{652}إ\u{650}س الْإِسْلَامُ زن\u{650} في ل\u{652}إ\u{650}س",
            "ש\u{5b8}\u{5c1}ל שלום ש\u{5b8}\u{5c1}ל שלום",
            // Partial RTL misses at visual start, middle, and end.
            "0. سلام، امروز هوا خیلی عالی است، می\u{200c}خواهی بعد از ظهر با هم به پارک برویم؟",
            "0. سلام، امروز هوا خیلی خوب است، می\u{200c}خواهی بعد از ظهر با هم به خانه برویم؟",
            "0. درود، امروز هوا خیلی خوب است، می\u{200c}خواهی بعد از ظهر با هم به پارک برویم؟",
            // Multiple spaces and leading/trailing spaces in RTL.
            "  שלום   לכולם  ",
            "  مرحبا   بالعالم  ",
        ];

        for (family, font_id) in font_ids {
            for &size in &[px(12.0), px(14.0), px(16.0)] {
                for pass in 0..3 {
                    for &text in &lines {
                        let runs = [FontRun {
                            font_id,
                            len: text.len(),
                        }];
                        let expected = layout_uncached(&fonts, text, size, &runs);
                        let actual = fonts.layout_line(text, size, &runs);
                        assert_layout_matches(
                            &actual,
                            &expected,
                            &format!("{family} {size:?} pass={pass} {text:?}"),
                        );
                    }
                }
            }
            for cached_word in [
                "سلام،",
                "می\u{200c}خواهی",
                "برویم؟",
                "שלום,",
                "צהריים?",
                "مَرْحَبًا",
                "بِالْعَالَمِ",
                "مرحبا",
                "לכולם",
            ] {
                assert!(
                    fonts
                        .shaped_words
                        .is_word_cached(font_id, px(14.0), cached_word),
                    "expected {cached_word:?} to be cached for {family}"
                );
            }
        }
    }

    #[test]
    fn random_complex_ltr_and_bidi_lines_match_core_text_across_fonts() {
        const COMPLEX_LTR_SETS: [&[&str]; 3] = [
            &["नमस्ते,", "आज", "मौसम", "हि", "पार्टी", "खाएँ?", "128.", "42"],
            &[
                "สวัสดี",
                "วันนี้อากาศดีมาก",
                "ไปเดินเล่น",
                "ที่สวนกันไหม",
                "128.",
                "42",
            ],
            &[
                "cafe\u{301}",
                "re\u{301}sume\u{301}",
                "na\u{00ef}ve",
                "au",
                "lait",
                "Tiếng",
                "Việt",
                "12.",
            ],
        ];
        const BIDI_POOLS: [&[&str]; 3] = [
            // Arabic + Latin + digits
            &[
                "سلام،",
                "امروز",
                "می\u{200c}خواهی",
                "برویم؟",
                "مَرْحَبًا",
                "بِالْعَالَمِ",
                "في",
                "ل\u{652}إ\u{650}س",
                "الْإِسْلَامُ",
                "128.",
                "1234",
                "42",
                "Hello",
                "world",
                "10:30",
                "a,b",
            ],
            // Hebrew + Latin + digits
            &[
                "שלום,",
                "לכולם",
                "צהריים?",
                "ש\u{5b8}\u{5c1}ל",
                "אבגדה",
                "128.",
                "1234",
                "42",
                "Hello",
                "world",
                "10:30",
                "a,b",
            ],
            // Mixed Hebrew + Arabic (must bypass word cache safely and match Core Text)
            &["שלום", "سلام", "ل\u{652}إ\u{650}س", "צהריים?", "128.", "a,b"],
        ];
        const SPACES: [&str; 4] = [" ", " ", " ", "  "];

        let mut state = 0x517c_c1b7_2722_0a95_u64;
        let mut below = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 20) as usize % limit
        };

        let target_families = [
            ".SystemUIFont",
            "Menlo",
            "Helvetica",
            "Helvetica Neue",
            "Arial",
            "Times New Roman",
            "Georgia",
            "Geeza Pro",
            "Damascus",
            "Baghdad",
            "Arial Hebrew",
            "Raanana",
            "Kohinoor Devanagari",
            "Devanagari Sangam MN",
            "Thonburi",
            "Sukhumvit Set",
            "STIX Two Text",
            "Zapfino",
            "Apple Chancery",
        ];

        let mut families: Vec<(String, usize)> = target_families
            .into_iter()
            .map(|f| (f.to_string(), 120))
            .collect();
        let mut all_installed = AppleTextSystem::new().all_font_names();
        all_installed.sort();
        all_installed.dedup();
        for family in all_installed {
            if !families.iter().any(|(f, _)| f == &family) {
                families.push((family, 24));
            }
        }

        let mut wrong = std::collections::BTreeMap::<String, String>::new();
        for (family, rounds) in families {
            let fonts = AppleTextSystem::new();
            let Ok(font_id) = fonts.font_id(&font(family.clone())) else {
                continue;
            };
            for round in 0..rounds {
                let size = px([12.0, 14.0, 16.5][round % 3]);
                let mut text = String::new();
                let pool = if round % 2 == 0 {
                    COMPLEX_LTR_SETS[(round / 2) % COMPLEX_LTR_SETS.len()]
                } else {
                    BIDI_POOLS[(round / 2) % BIDI_POOLS.len()]
                };
                if below(4) == 0 {
                    text.push(' ');
                }
                let count = 1 + below(7);
                for i in 0..count {
                    text.push_str(pool[below(pool.len())]);
                    if i + 1 < count || below(3) == 0 {
                        text.push_str(SPACES[below(SPACES.len())]);
                    }
                }
                let runs = [FontRun {
                    font_id,
                    len: text.len(),
                }];
                let expected = layout_uncached(&fonts, &text, size, &runs);
                let actual = fonts.layout_line(&text, size, &runs);
                let diff_msg = if actual.runs.len() != expected.runs.len() {
                    Some(format!(
                        "runs {} vs {} on {size:?} round={round} {text:?}",
                        actual.runs.len(),
                        expected.runs.len()
                    ))
                } else {
                    let mut msg = None;
                    'outer: for (ri, (ar, er)) in actual.runs.iter().zip(&expected.runs).enumerate()
                    {
                        if ar.font_id != er.font_id || ar.glyphs.len() != er.glyphs.len() {
                            msg = Some(format!(
                                "run {ri} mismatch on {size:?} round={round} {text:?}"
                            ));
                            break;
                        }
                        for (gi, (ag, eg)) in ar.glyphs.iter().zip(&er.glyphs).enumerate() {
                            if ag.id != eg.id
                                || ag.index != eg.index
                                || ag.is_emoji != eg.is_emoji
                                || (f32::from(ag.position.x) - f32::from(eg.position.x)).abs()
                                    >= 1e-3
                                || (f32::from(ag.position.y) - f32::from(eg.position.y)).abs()
                                    >= 1e-3
                            {
                                msg = Some(format!(
                                    "run {ri} glyph {gi} {:?} vs {:?} (width {} vs {}) on {size:?} round={round} {text:?}",
                                    ag,
                                    eg,
                                    f32::from(actual.width),
                                    f32::from(expected.width)
                                ));
                                break 'outer;
                            }
                        }
                    }
                    if msg.is_none()
                        && (f32::from(actual.width) - f32::from(expected.width)).abs() >= 1e-3
                    {
                        msg = Some(format!(
                            "width ONLY {} vs {} on {size:?} round={round} {text:?}",
                            f32::from(actual.width),
                            f32::from(expected.width)
                        ));
                    }
                    msg
                };
                if let Some(m) = diff_msg {
                    wrong.entry(family.clone()).or_insert(m);
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn split_bidi_tokens_shape_full_line_in_both_paragraph_directions() {
        let fonts = AppleTextSystem::new();
        let font_id = fonts.font_id(&font(".SystemUIFont")).unwrap();
        let size = px(14.0);

        let warm_rtl = "שלום לכולם שלום לכולם ";
        let warm_rtl_runs = [FontRun {
            font_id,
            len: warm_rtl.len(),
        }];
        for _ in 0..2 {
            let expected = layout_uncached(&fonts, warm_rtl, size, &warm_rtl_runs);
            let actual = fonts.layout_line(warm_rtl, size, &warm_rtl_runs);
            assert_layout_matches(&actual, &expected, "warm rtl");
        }

        let warm_ltr = "Hello world Hello world ";
        let warm_ltr_runs = [FontRun {
            font_id,
            len: warm_ltr.len(),
        }];
        for _ in 0..2 {
            let expected = layout_uncached(&fonts, warm_ltr, size, &warm_ltr_runs);
            let actual = fonts.layout_line(warm_ltr, size, &warm_ltr_runs);
            assert_layout_matches(&actual, &expected, "warm ltr");
        }

        for split_line in [
            "שלום לכולם aא שלום לכולם ",
            "שלום לכולם אa שלום לכולם ",
            "שלום לכולם 128. שלום לכולם ",
            "Hello world aא Hello world ",
            "Hello world אa Hello world ",
            "Hello world צהריים? Hello world ",
        ] {
            let runs = [FontRun {
                font_id,
                len: split_line.len(),
            }];
            let expected = layout_uncached(&fonts, split_line, size, &runs);
            let actual = fonts.layout_line(split_line, size, &runs);
            assert_layout_matches(&actual, &expected, split_line);
        }
    }

    #[test]
    fn cross_direction_space_kerning_stays_separate_on_partial_and_full_hits() {
        let size = px(14.0);
        let s = "שלום לכולם שלום לכולם ";
        let with_a = format!("{s}A {s}");
        let with_ab = format!("{s}A B {s}");

        for family in [
            "Helvetica",
            ".SystemUIFont",
            "Times New Roman",
            "Georgia",
            "Arial",
        ] {
            // Case 1: Cold "A" after warming RTL words (partial-hit candidate -> full hit).
            let fonts = AppleTextSystem::new();
            let font_id = fonts.font_id(&font(family)).unwrap();
            let s_runs = [FontRun {
                font_id,
                len: s.len(),
            }];
            for _ in 0..2 {
                let expected = layout_uncached(&fonts, s, size, &s_runs);
                let actual = fonts.layout_line(s, size, &s_runs);
                assert_layout_matches(&actual, &expected, &format!("{family} warm rtl"));
            }
            for pass in 0..3 {
                for line in [&with_a, &with_ab] {
                    let runs = [FontRun {
                        font_id,
                        len: line.len(),
                    }];
                    let expected = layout_uncached(&fonts, line, size, &runs);
                    let actual = fonts.layout_line(line, size, &runs);
                    assert_layout_matches(
                        &actual,
                        &expected,
                        &format!("{family} cold-cross pass={pass} {line:?}"),
                    );
                }
            }

            // Case 2: Warm same-direction "A" in an LTR line first, then reuse in bidi and LTR.
            let fonts = AppleTextSystem::new();
            let font_id = fonts.font_id(&font(family)).unwrap();
            let ltr = "Hello A world Hello A world ";
            let ltr_runs = [FontRun {
                font_id,
                len: ltr.len(),
            }];
            for _ in 0..2 {
                let expected = layout_uncached(&fonts, ltr, size, &ltr_runs);
                let actual = fonts.layout_line(ltr, size, &ltr_runs);
                assert_layout_matches(&actual, &expected, &format!("{family} warm ltr"));
            }
            for _ in 0..2 {
                let expected = layout_uncached(&fonts, s, size, &s_runs);
                let actual = fonts.layout_line(s, size, &s_runs);
                assert_layout_matches(&actual, &expected, &format!("{family} warm rtl 2"));
            }
            for pass in 0..3 {
                for line in [
                    with_a.as_str(),
                    with_ab.as_str(),
                    ltr,
                    "Hello שלום world Hello שלום world ",
                    "Hello A שלום A world ",
                ] {
                    let runs = [FontRun {
                        font_id,
                        len: line.len(),
                    }];
                    let expected = layout_uncached(&fonts, line, size, &runs);
                    let actual = fonts.layout_line(line, size, &runs);
                    assert_layout_matches(
                        &actual,
                        &expected,
                        &format!("{family} mixed-reuse pass={pass} {line:?}"),
                    );
                }
            }
        }
    }
}
