//! Word-level shaping cache for single-run plain LTR lines on Apple platforms.
//!
//! Core Text runs full OpenType/AAT lookup tables (`GSUB`, `GPOS`, `kern`, `morx`, `trak`) for
//! every `CTLine`. For plain left-to-right text without combining marks, control characters, or
//! fallback fonts, each space-separated word's internal glyphs are independent of the words across
//! adjacent spaces, and any kerning or tracking across a space decomposes into three per-word
//! boundary metrics (`left_space_kern`, `width_before_space`, `width_end`) plus the font's space
//! advance (`space_width`, `multi_space_step`).
//!
//! Words are admitted on their second appearance via a fixed-size fingerprint filter so unique
//! tokens (such as message numbers or IDs) never allocate cache entries. Cache lookups use a
//! shared `RwLock` read guard, Core Text always runs with no lock held, and cache writes use
//! `try_write` so concurrent layout threads never block on one another.

use core_foundation_sys::base::CFIndex;
use core_graphics::base::CGGlyph;
use core_text::{font::CTFont, line::CTLine, string_attributes::kCTFontAttributeName};
use gpui::{
    FontId, FontRun, GlyphId, LineLayout, Pixels, ShapedGlyph, ShapedGlyphs, ShapedRun, point, px,
};
use gpui_util::collections::{FxHashMap, FxHasher};
use parking_lot::RwLock;
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

use crate::text_system::{
    AppleTextSystemState, INVALID_GLYPH, MAX_SIZED_FONTS, SizedFonts, StringIndexConverter,
    shape_single_font_line,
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
const MAX_CACHED_WORD_BYTES: usize = 128;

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
    text_len: usize,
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

#[derive(Clone, Copy, PartialEq)]
struct ShapedWordGlyph {
    id: CGGlyph,
    index: u16,
    x: f64,
    y: f32,
}

#[derive(Clone)]
struct ShapedWord {
    glyphs: Box<[ShapedWordGlyph]>,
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
    /// internal glyph sequence or any already-observed boundary metric differs (for example, a
    /// font with context-dependent forms or spacing), signaling that this word should be marked
    /// uncacheable.
    fn merge_from(&mut self, other: &Self) -> bool {
        if self.glyphs.len() != other.glyphs.len() {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlainLtrScript {
    Common,
    Latin,
    Greek,
    Coptic,
    Cyrillic,
}

#[inline]
fn plain_ltr_char_script(character: char) -> Option<PlainLtrScript> {
    match character {
        'A'..='Z'
        | 'a'..='z'
        | '\u{00AA}'
        | '\u{00BA}'
        | '\u{00C0}'..='\u{00D6}'
        | '\u{00D8}'..='\u{00F6}'
        | '\u{00F8}'..='\u{02B8}'
        | '\u{02E0}'..='\u{02E4}' => Some(PlainLtrScript::Latin),
        ' '..='~'
        | '\u{00A0}'..='\u{00AC}'
        | '\u{00AE}'..='\u{00BF}'
        | '\u{00D7}'
        | '\u{00F7}'
        | '\u{02B9}'..='\u{02DF}'
        | '\u{02E5}'..='\u{02FF}'
        | '\u{2010}'..='\u{2027}'
        | '\u{2030}'..='\u{205E}'
        | '\u{20AC}'
        | '\u{2116}' => Some(PlainLtrScript::Common),
        '\u{0370}'..='\u{03E1}' | '\u{03F0}'..='\u{03FF}' => Some(PlainLtrScript::Greek),
        '\u{03E2}'..='\u{03EF}' => Some(PlainLtrScript::Coptic),
        '\u{0400}'..='\u{0482}' | '\u{048A}'..='\u{052F}' => Some(PlainLtrScript::Cyrillic),
        _ => None,
    }
}

/// Whether `character` is a standalone left-to-right character eligible for word-level caching:
/// printable ASCII, Latin/Greek/Cyrillic letters without combining marks, and common punctuation
/// without bidi controls or joiners.
#[cfg(test)]
#[inline]
pub(crate) fn is_plain_ltr_char(character: char) -> bool {
    plain_ltr_char_script(character).is_some()
}

/// Returns whether `text` is plain single-script LTR text eligible for word-level caching.
///
/// Core Text assigns a space the script of the surrounding text and only applies OpenType kerning
/// within a single script, so mixing letters from multiple scripts (e.g. Latin and Greek) on one
/// line can change space widths around the same word depending on what precedes it.
#[inline]
fn is_plain_ltr_text(text: &str, text_is_ascii: bool) -> bool {
    if text_is_ascii {
        return text.bytes().all(|byte| (b' '..=b'~').contains(&byte));
    }
    let mut line_script = PlainLtrScript::Common;
    for character in text.chars() {
        let Some(script) = plain_ltr_char_script(character) else {
            return false;
        };
        if script != PlainLtrScript::Common {
            if line_script == PlainLtrScript::Common {
                line_script = script;
            } else if line_script != script {
                return false;
            }
        }
    }
    true
}

#[inline]
fn word_fingerprint(font_key: (FontId, u32), word: &str) -> (usize, u64) {
    let mut hasher = FxHasher::default();
    font_key.hash(&mut hasher);
    word.hash(&mut hasher);
    let hash = hasher.finish();
    ((hash as usize) & (SEEN_FILTER_SLOTS - 1), hash | 1)
}

impl ShapedWordCacheState {
    fn maybe_rotate(&mut self) {
        if self.current.text_len >= MAX_SHAPED_WORD_TEXT
            || self.current.fonts.len() >= MAX_CACHED_FONT_SIZES
        {
            self.previous = std::mem::take(&mut self.current);
        }
    }

    fn record_seen(&mut self, font_key: (FontId, u32), word: &str) -> bool {
        let (slot, tag) = word_fingerprint(font_key, word);
        let entry = &mut self.seen[slot];
        if *entry == tag {
            true
        } else {
            *entry = tag;
            false
        }
    }

    fn contains_word(&self, font_key: (FontId, u32), word_text: &str) -> bool {
        self.current
            .fonts
            .get(&font_key)
            .is_some_and(|f| f.words.contains_key(word_text))
            || self
                .previous
                .fonts
                .get(&font_key)
                .is_some_and(|f| f.words.contains_key(word_text))
    }

    fn insert_word(&mut self, font_key: (FontId, u32), word_text: &str, word: Option<ShapedWord>) {
        if word_text.len() > MAX_CACHED_WORD_BYTES {
            return;
        }
        self.maybe_rotate();
        let font_cache = self.current.fonts.entry(font_key).or_default();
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
            .fonts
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
            .fonts
            .entry(font_key)
            .or_default()
            .words
            .insert(word_text.into(), merged);
        self.current.text_len += len;
    }

    fn promote_from_previous(&mut self, font_key: (FontId, u32), words: &[&str]) {
        for &word_text in words {
            if self
                .current
                .fonts
                .get(&font_key)
                .is_some_and(|cache| cache.words.contains_key(word_text))
            {
                continue;
            }
            let Some((key, entry)) = self
                .previous
                .fonts
                .get_mut(&font_key)
                .and_then(|cache| cache.words.remove_entry(word_text))
            else {
                continue;
            };
            let len = key.len();
            self.previous.text_len = self.previous.text_len.saturating_sub(len);
            self.maybe_rotate();
            let replaced = self
                .current
                .fonts
                .entry(font_key)
                .or_default()
                .words
                .insert(key, entry);
            if replaced.is_none() {
                self.current.text_len += len;
            }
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
        if text.is_empty()
            || text.len() > MAX_WORD_CACHE_LINE_BYTES
            || !is_plain_ltr_text(text, text_is_ascii)
        {
            return WordLayoutOutcome::Skipped;
        }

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

        let (max_ascent, max_descent, base_font, has_custom_features) = {
            let state = state.read();
            let mut max_ascent = 0.0f32;
            let mut max_descent = 0.0f32;
            for run in font_runs {
                let metrics = &state.fonts[run.font_id.0].metrics;
                let font_scale = f32::from(font_size) / metrics.units_per_em as f32;
                max_ascent = max_ascent.max(metrics.ascent * font_scale);
                max_descent = max_descent.max(-metrics.descent * font_scale);
            }
            let loaded = &state.fonts[font_id.0];
            (
                max_ascent,
                max_descent,
                loaded.font.native_font(),
                loaded.has_custom_features,
            )
        };

        let font_key = (font_id, f32::from(font_size).to_bits());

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
        // and O(1) skip when this `(FontId, font_size)` is unsupported or has no cached words yet.
        let cached_space;
        let mut hit_count = 0usize;
        let mut missing_bytes = 0usize;
        let mut missing_indices = SmallVec::<[usize; 16]>::new();
        let mut to_promote = SmallVec::<[&str; 16]>::new();

        {
            let cache = self.0.read();
            cached_space = cache.space_metrics.get(&font_key).copied();
            if matches!(cached_space, Some(SpaceMetricsEntry::Unsupported)) {
                return WordLayoutOutcome::Skipped;
            }
            if let Some(SpaceMetricsEntry::Supported(space)) = cached_space {
                if words.is_empty() {
                    return WordLayoutOutcome::LaidOut(assemble_only_spaces(
                        font_id,
                        font_size,
                        max_ascent,
                        max_descent,
                        text.len(),
                        space,
                    ));
                }
                let cur_words = cache.current.fonts.get(&font_key).map(|f| &f.words);
                let prev_words = cache.previous.fonts.get(&font_key).map(|f| &f.words);

                if cur_words.is_some() || prev_words.is_some() {
                    let mut resolved = SmallVec::<[&ShapedWord; 32]>::new();
                    let mut all_hit = true;
                    let mut total_word_glyphs = 0usize;
                    let mut total_word_bytes = 0usize;

                    for (word_ix, span) in words.iter().enumerate() {
                        let word_str = &text[span.start..span.end];
                        total_word_bytes += word_str.len();
                        let entry = if let Some(entry) = cur_words.and_then(|m| m.get(word_str)) {
                            Some((entry, false))
                        } else if let Some(entry) = prev_words.and_then(|m| m.get(word_str)) {
                            Some((entry, true))
                        } else {
                            None
                        };

                        match entry {
                            Some((None, _)) => {
                                // Known uncacheable word (e.g. fallback or color glyph).
                                return WordLayoutOutcome::Skipped;
                            }
                            Some((Some(shaped), from_prev))
                                if shaped.matches_context(
                                    span.has_left_space,
                                    span.has_right_space,
                                    space.boundary_context_sensitive,
                                ) =>
                            {
                                hit_count += 1;
                                if from_prev {
                                    to_promote.push(word_str);
                                }
                                if all_hit {
                                    total_word_glyphs += shaped.glyphs.len();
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
                            space,
                            &words,
                            |ix| resolved[ix],
                            total_word_glyphs + space_count,
                        );
                        drop(resolved);
                        drop(cache);
                        if !to_promote.is_empty()
                            && let Some(mut cache) = self.0.try_write()
                        {
                            cache.promote_from_previous(font_key, &to_promote);
                        }
                        return WordLayoutOutcome::LaidOut(layout);
                    }
                }
            }
        }

        let sized_font = sized_fonts.get(font_id, font_size, || base_font);

        // Phase 2: Partial hit where a meaningful share of the line is already cached. Shape ONLY
        // the deduplicated missing words in one compact batched `CTLine` call (no locks held).
        let cached_bytes = text.len().saturating_sub(missing_bytes);
        if hit_count > 0
            && cached_bytes >= MIN_CACHED_BYTES_FOR_PARTIAL
            && missing_bytes * 2 < text.len()
            && let Some(SpaceMetricsEntry::Supported(space)) = cached_space
            && let Some(layout) = self.layout_partial_hit(
                state,
                font_id,
                font_key,
                font_size,
                max_ascent,
                max_descent,
                &sized_font,
                space,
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
        // Text used a fallback or color glyph, hand the already-shaped `CTLine` back so Core Text
        // is never invoked twice.
        self.layout_whole_line_and_harvest(
            state,
            font_id,
            has_custom_features,
            run_index,
            font_key,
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
        font_key: (FontId, u32),
        font_size: Pixels,
        max_ascent: f32,
        max_descent: f32,
        sized_font: &CTFont,
        space: SpaceMetrics,
        text: &str,
        words: &[WordSpan],
        missing_indices: &[usize],
        to_promote: &[&str],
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
        let raw = extract_primary_font_glyphs(
            state,
            font_id,
            sized_font,
            &line,
            &batch_text,
            batch_is_ascii,
        )?;
        let line_width = line.get_typographic_bounds().width;

        let mut fresh_words = SmallVec::<[ShapedWord; 16]>::with_capacity(batch_spans.len());
        for (ix, &span) in batch_spans.iter().enumerate() {
            let Some(shaped) = harvest_single_word(&raw, line_width, Some(space), span) else {
                let word_str = batch_words[ix].0;
                if let Some(mut cache) = self.0.try_write() {
                    cache.insert_word(font_key, word_str, None);
                }
                return None;
            };
            fresh_words.push(shaped);
        }

        let layout = {
            let cache = self.0.read();
            let cur_words = cache.current.fonts.get(&font_key).map(|f| &f.words);
            let prev_words = cache.previous.fonts.get(&font_key).map(|f| &f.words);

            let mut resolved = SmallVec::<[&ShapedWord; 32]>::with_capacity(words.len());
            let mut miss_cursor = 0usize;
            let mut total_word_glyphs = 0usize;
            let mut total_word_bytes = 0usize;

            for (word_ix, span) in words.iter().enumerate() {
                let word_str = &text[span.start..span.end];
                total_word_bytes += word_str.len();
                let word_ref = if miss_cursor < missing_indices.len()
                    && missing_indices[miss_cursor] == word_ix
                {
                    let batch_ix = miss_to_batch[miss_cursor];
                    miss_cursor += 1;
                    &fresh_words[batch_ix]
                } else {
                    let cached = cur_words
                        .and_then(|m| m.get(word_str))
                        .or_else(|| prev_words.and_then(|m| m.get(word_str)))
                        .and_then(|entry| entry.as_ref())?;
                    if !cached.matches_context(
                        span.has_left_space,
                        span.has_right_space,
                        space.boundary_context_sensitive,
                    ) {
                        return None;
                    }
                    cached
                };
                total_word_glyphs += word_ref.glyphs.len();
                resolved.push(word_ref);
            }

            let space_count = text.len() - total_word_bytes;
            assemble_line_from_words(
                font_id,
                font_size,
                max_ascent,
                max_descent,
                text.len(),
                space,
                words,
                |ix| resolved[ix],
                total_word_glyphs + space_count,
            )
        };

        if let Some(mut cache) = self.0.try_write() {
            if !to_promote.is_empty() {
                cache.promote_from_previous(font_key, to_promote);
            }
            for ((word_str, _, _, repeated_in_line), shaped) in
                batch_words.into_iter().zip(fresh_words)
            {
                if word_str.len() <= MAX_CACHED_WORD_BYTES
                    && (cache.contains_word(font_key, word_str)
                        || repeated_in_line
                        || cache.record_seen(font_key, word_str))
                {
                    cache.insert_word(font_key, word_str, Some(shaped));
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
        font_key: (FontId, u32),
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
        let Some(raw) =
            extract_primary_font_glyphs(state, font_id, sized_font, &line, text, text_is_ascii)
        else {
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

        let mut shaped_glyphs = ShapedGlyphs::with_capacity(raw.len());
        for g in &raw {
            shaped_glyphs.push(ShapedGlyph {
                id: GlyphId(g.id as u32),
                position: point(px(g.x as f32), px(g.y)),
                index: g.index,
                is_emoji: false,
            });
        }
        let runs = if shaped_glyphs.is_empty() {
            Vec::new()
        } else {
            vec![ShapedRun {
                font_id,
                glyphs: shaped_glyphs,
            }]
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
        let mut to_harvest = SmallVec::<[usize; 16]>::new();
        let cached_support;
        if let Some(mut cache) = self.0.try_write() {
            if cached_space.is_none() {
                cached_space = cache.space_metrics.get(&font_key).copied();
            }
            if matches!(cached_space, Some(SpaceMetricsEntry::Unsupported)) {
                return WordLayoutOutcome::LaidOut(layout);
            }
            for (word_ix, &span) in words.iter().enumerate() {
                let word_str = &text[span.start..span.end];
                if word_str.len() > MAX_CACHED_WORD_BYTES {
                    continue;
                }
                if cache.contains_word(font_key, word_str) || cache.record_seen(font_key, word_str)
                {
                    to_harvest.push(word_ix);
                }
            }
            if to_harvest.is_empty() {
                return WordLayoutOutcome::LaidOut(layout);
            }
            // If space metrics are already ready, harvest under this same write lock.
            if let Some(SpaceMetricsEntry::Supported(space)) = cached_space {
                harvest_selected_words(
                    &mut cache,
                    font_key,
                    text,
                    words,
                    &to_harvest,
                    &raw,
                    line_width,
                    space,
                );
                return WordLayoutOutcome::LaidOut(layout);
            }
            cached_support = cache.font_support.get(&font_id).copied();
            if matches!(cached_support, Some(FontWordCacheSupport::Unsupported)) {
                cache.insert_space_metrics(font_key, SpaceMetricsEntry::Unsupported);
                return WordLayoutOutcome::LaidOut(layout);
            }
        } else {
            return WordLayoutOutcome::LaidOut(layout);
        }

        // Compute per-font shaping support (once per `FontId`) and `space_metrics` (once per
        // `(FontId, font_size)`) outside all locks, then insert metrics + harvested words.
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
                sized_font,
                space_glyph,
                support == FontWordCacheSupport::BoundarySensitive,
            ),
        };
        if let Some(mut cache) = self.0.try_write() {
            cache.font_support.entry(font_id).or_insert(support);
            cache.insert_space_metrics(font_key, computed);
            if let SpaceMetricsEntry::Supported(space) = computed {
                harvest_selected_words(
                    &mut cache,
                    font_key,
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
        let key = (font_id, f32::from(font_size).to_bits());
        let cache = self.0.read();
        [&cache.current, &cache.previous]
            .into_iter()
            .any(|generation| {
                generation
                    .fonts
                    .get(&key)
                    .and_then(|f| f.words.get(word))
                    .is_some_and(Option::is_some)
            })
    }
}

#[allow(clippy::too_many_arguments)]
fn harvest_selected_words(
    cache: &mut ShapedWordCacheState,
    font_key: (FontId, u32),
    text: &str,
    words: &[WordSpan],
    to_harvest: &[usize],
    raw: &[RawGlyph],
    line_width: f64,
    space: SpaceMetrics,
) {
    let mut raw_cursor = 0usize;
    for &word_ix in to_harvest {
        let span = words[word_ix];
        let word_str = &text[span.start..span.end];
        let already_covered = cache
            .current
            .fonts
            .get(&font_key)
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
        let word = harvest_word_at(raw, raw_cursor, line_width, Some(space), span);
        cache.insert_word(font_key, word_str, word);
    }
}

struct RawGlyph {
    id: CGGlyph,
    index: usize,
    x: f64,
    y: f32,
}

/// Extracts all glyphs from a single-font `CTLine`, returning `None` if Core Text substituted any
/// fallback font, emitted any missing/invalid glyph, or produced any color glyph.
fn extract_primary_font_glyphs(
    state: &RwLock<AppleTextSystemState>,
    font_id: FontId,
    sized_font: &CTFont,
    line: &CTLine,
    text: &str,
    text_is_ascii: bool,
) -> Option<SmallVec<[RawGlyph; 64]>> {
    let glyph_runs = line.glyph_runs();
    let mut raw = SmallVec::<[RawGlyph; 64]>::with_capacity(text.len());
    let mut converter = StringIndexConverter::new(text);
    let state = state.read();
    let face_info = &state.fonts[font_id.0].face_info;

    for run in glyph_runs.into_iter() {
        let attributes = run.attributes()?;
        // SAFETY: `kCTFontAttributeName` is an immutable string constant exported by Core Text.
        let run_font = unsafe { attributes.find(kCTFontAttributeName) }?.downcast::<CTFont>()?;
        if run_font != *sized_font {
            return None;
        }
        let glyphs = run.glyphs();
        let positions = run.positions();
        let indices = run.string_indices();
        for ((&gid, pos), &utf16_ix) in glyphs.iter().zip(positions.iter()).zip(indices.iter()) {
            if gid == 0 || gid == INVALID_GLYPH {
                return None;
            }
            if face_info.is_color_glyph(GlyphId(u32::from(gid))) {
                return None;
            }
            let utf16_ix = usize::try_from(utf16_ix).ok()?;
            let utf8_ix = if text_is_ascii {
                utf16_ix
            } else {
                converter.seek_utf16_ix(utf16_ix);
                converter.utf8_ix
            };
            if pos.x < 0.0 && text[utf8_ix..].starts_with(char::is_whitespace) {
                return None;
            }
            raw.push(RawGlyph {
                id: gid,
                index: utf8_ix,
                x: pos.x,
                y: (-pos.y) as f32,
            });
        }
    }
    Some(raw)
}

fn compute_space_metrics(
    state: &RwLock<AppleTextSystemState>,
    font_id: FontId,
    sized_font: &CTFont,
    expected_space_glyph: CGGlyph,
    boundary_context_sensitive: bool,
) -> SpaceMetricsEntry {
    let one_line = shape_single_font_line(" ", true, sized_font);
    let Some(one_raw) =
        extract_primary_font_glyphs(state, font_id, sized_font, &one_line, " ", true)
    else {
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
    let Some(two_raw) =
        extract_primary_font_glyphs(state, font_id, sized_font, &two_line, "  ", true)
    else {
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
    line_width: f64,
    space: Option<SpaceMetrics>,
    span: WordSpan,
) -> Option<ShapedWord> {
    let start_ix = raw.partition_point(|g| g.index < span.start);
    harvest_word_at(raw, start_ix, line_width, space, span)
}

fn harvest_word_at(
    raw: &[RawGlyph],
    start_ix: usize,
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
        if prev.id != space.space_glyph || prev.index != span.start - 1 || prev.y != 0.0 {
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
        if next.id != space.space_glyph || next.index != span.end || next.y != 0.0 {
            return None;
        }
        (next.x - word_origin, f64::NAN)
    } else {
        if end_ix != raw.len() {
            return None;
        }
        (f64::NAN, line_width - word_origin)
    };

    let glyphs: Box<[ShapedWordGlyph]> = raw[start_ix..end_ix]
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

#[allow(clippy::too_many_arguments)]
fn assemble_line_from_words<'a>(
    font_id: FontId,
    font_size: Pixels,
    max_ascent: f32,
    max_descent: f32,
    text_len: usize,
    space: SpaceMetrics,
    words: &[WordSpan],
    mut get_word: impl FnMut(usize) -> &'a ShapedWord,
    total_glyphs: usize,
) -> LineLayout {
    let mut glyphs = ShapedGlyphs::with_capacity(total_glyphs);
    let mut x = 0.0f64;
    let mut byte_pos = 0usize;

    for (word_ix, &span) in words.iter().enumerate() {
        if byte_pos < span.start {
            let space_count = span.start - byte_pos;
            for k in 0..space_count {
                glyphs.push(ShapedGlyph {
                    id: GlyphId(space.space_glyph as u32),
                    position: point(px(x as f32), px(space.space_y)),
                    index: byte_pos + k,
                    is_emoji: false,
                });
                x += if k + 1 < space_count {
                    space.multi_space_step
                } else {
                    space.space_width
                };
            }
        }
        let word = get_word(word_ix);
        if span.has_left_space {
            x += word.left_space_kern;
        }
        for g in word.glyphs.iter() {
            glyphs.push(ShapedGlyph {
                id: GlyphId(g.id as u32),
                position: point(px((x + g.x) as f32), px(g.y)),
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
        let space_count = text_len - byte_pos;
        for k in 0..space_count {
            glyphs.push(ShapedGlyph {
                id: GlyphId(space.space_glyph as u32),
                position: point(px(x as f32), px(space.space_y)),
                index: byte_pos + k,
                is_emoji: false,
            });
            x += if k + 1 < space_count {
                space.multi_space_step
            } else {
                space.space_width
            };
        }
    }

    LineLayout {
        runs: vec![ShapedRun { font_id, glyphs }],
        font_size,
        width: x.into(),
        ascent: max_ascent.into(),
        descent: max_descent.into(),
        len: text_len,
    }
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
/// accepted by [`is_plain_ltr_text`] (`DFLT`, `latn`, `grek`, `cyrl`, `copt`).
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
        if !matches!(tag, b"DFLT" | b"latn" | b"grek" | b"cyrl" | b"copt") {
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
        FontWordCacheSupport, MAX_CACHED_FONT_SIZES, MAX_CACHED_WORD_BYTES, MAX_SHAPED_WORD_TEXT,
        ShapedWord, ShapedWordCacheState, ShapedWordGlyph, context_bit, is_plain_ltr_char,
        is_plain_ltr_text,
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
            '\t', '\n', '\r', '\u{00AD}', '\u{0301}', '\u{0483}', '\u{05D0}', '\u{0627}',
            '\u{0915}', '\u{200B}', '\u{200C}', '\u{200D}', '\u{200E}', '\u{200F}', '\u{2028}',
            '\u{202A}', '\u{202E}', '\u{2066}', '\u{4E2D}', '😀',
        ] {
            assert!(
                !is_plain_ltr_char(rejected),
                "U+{:04X} should not be plain LTR",
                rejected as u32
            );
        }
        for accepted in [' ', 'A', '~', 'é', 'Ж', '—', '€', '№', '\u{00A0}'] {
            assert!(
                is_plain_ltr_char(accepted),
                "U+{:04X} should be plain LTR",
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

        // Animating font sizes across more than `MAX_SIZED_FONTS` must stay strictly bounded.
        for step in 0..(MAX_SIZED_FONTS + 40) {
            let font_size = px(10.0 + step as f32 * 0.125);
            let text = "zoom word zoom word";
            let runs = [FontRun {
                font_id,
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
        assert!(is_plain_ltr_text("Hello, World! 12:30 €5", false));
        assert!(is_plain_ltr_text("Hello, World! 12:30", true));
        assert!(is_plain_ltr_text("Café naïve — 100€", false));
        assert!(is_plain_ltr_text("Τα ΑΥ — 12:30 €5", false));
        assert!(is_plain_ltr_text("Привет мир — 12:30 №5", false));
        assert!(is_plain_ltr_text("12:30 — 7. €5", false));

        assert!(!is_plain_ltr_text("the Τα", false));
        assert!(!is_plain_ltr_text("Τα W", false));
        assert!(!is_plain_ltr_text("the Привет", false));
        assert!(!is_plain_ltr_text("д. W", false));
        assert!(!is_plain_ltr_text("Τα д.", false));
        assert!(!is_plain_ltr_text("Τα \u{03E2}", false));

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
        const WORDS: [&str; 44] = [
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
}
