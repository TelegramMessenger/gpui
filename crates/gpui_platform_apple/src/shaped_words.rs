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
use std::hash::{Hash, Hasher};

use crate::text_system::{
    AppleTextSystemState, INVALID_GLYPH, MAX_SIZED_FONTS, SizedFonts, StringIndexConverter,
    shape_single_font_line,
};

/// Maximum total UTF-8 bytes of word text kept in one generation of [`ShapedWordCache`].
pub(crate) const MAX_SHAPED_WORD_TEXT: usize = 32 * 1024;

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
}

impl ShapedWord {
    #[inline]
    fn matches_context(&self, has_left_space: bool, has_right_space: bool) -> bool {
        (!has_left_space || !self.left_space_kern.is_nan())
            && if has_right_space {
                !self.width_before_space.is_nan()
            } else {
                !self.width_end.is_nan()
            }
    }

    /// Merges newly observed boundary metrics into an existing entry. Returns `false` if the
    /// internal glyph sequence differs (for example, a font with word-boundary contextual forms),
    /// signaling that this word should be marked uncacheable.
    fn merge_from(&mut self, other: &Self) -> bool {
        if self.glyphs.len() != other.glyphs.len() {
            return false;
        }
        for (a, b) in self.glyphs.iter().zip(other.glyphs.iter()) {
            if a.id != b.id || a.index != b.index || a.y != b.y || (a.x - b.x).abs() > 1e-6 {
                return false;
            }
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

/// Whether `character` is a standalone left-to-right character eligible for word-level caching:
/// printable ASCII, Latin/Greek/Cyrillic letters without combining marks, and common punctuation
/// without bidi controls or joiners.
#[inline]
pub(crate) fn is_plain_ltr_char(character: char) -> bool {
    matches!(
        character,
        ' '..='~'
            | '\u{00A0}'..='\u{00AC}'
            | '\u{00AE}'..='\u{02FF}'
            | '\u{0370}'..='\u{0482}'
            | '\u{048A}'..='\u{052F}'
            | '\u{2010}'..='\u{2027}'
            | '\u{2030}'..='\u{205E}'
            | '\u{20AC}'
            | '\u{2116}'
    )
}

#[inline]
fn is_plain_ltr_text(text: &str, text_is_ascii: bool) -> bool {
    if text_is_ascii {
        text.bytes().all(|byte| (b' '..=b'~').contains(&byte))
    } else {
        text.chars().all(is_plain_ltr_char)
    }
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

        let (max_ascent, max_descent, base_font) = {
            let state = state.read();
            let mut max_ascent = 0.0f32;
            let mut max_descent = 0.0f32;
            for run in font_runs {
                let metrics = &state.fonts[run.font_id.0].metrics;
                let font_scale = f32::from(font_size) / metrics.units_per_em as f32;
                max_ascent = max_ascent.max(metrics.ascent * font_scale);
                max_descent = max_descent.max(-metrics.descent * font_scale);
            }
            let base_font = state.fonts[font_id.0].font.native_font();
            (max_ascent, max_descent, base_font)
        };

        let font_key = (font_id, f32::from(font_size).to_bits());

        // Split into space-delimited word spans on the stack.
        let mut words = SmallVec::<[WordSpan; 32]>::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        let mut has_spaces = false;
        while i < bytes.len() {
            if bytes[i] == b' ' {
                has_spaces = true;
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
        // and O(1) skip when this `(FontId, font_size)` has no cached words yet.
        let cached_space;
        let mut hit_count = 0usize;
        let mut missing_bytes = 0usize;
        let mut missing_indices = SmallVec::<[usize; 16]>::new();
        let mut to_promote = SmallVec::<[&str; 16]>::new();

        {
            let cache = self.0.read();
            cached_space = cache.space_metrics.get(&font_key).copied();
            if has_spaces && matches!(cached_space, Some(SpaceMetricsEntry::Unsupported)) {
                return WordLayoutOutcome::Skipped;
            }
            if words.is_empty() {
                if let Some(SpaceMetricsEntry::Supported(space)) = cached_space {
                    return WordLayoutOutcome::LaidOut(assemble_only_spaces(
                        font_id,
                        font_size,
                        max_ascent,
                        max_descent,
                        text.len(),
                        space,
                    ));
                }
            } else {
                let cur_words = cache.current.fonts.get(&font_key).map(|f| &f.words);
                let prev_words = cache.previous.fonts.get(&font_key).map(|f| &f.words);
                let space_ready =
                    !has_spaces || matches!(cached_space, Some(SpaceMetricsEntry::Supported(_)));

                if space_ready && (cur_words.is_some() || prev_words.is_some()) {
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
                                if shaped
                                    .matches_context(span.has_left_space, span.has_right_space) =>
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
                        let space = match cached_space {
                            Some(SpaceMetricsEntry::Supported(space)) => space,
                            _ => SpaceMetrics {
                                space_glyph: 0,
                                space_width: 0.0,
                                multi_space_step: 0.0,
                                space_y: -0.0,
                            },
                        };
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
                    if !cached.matches_context(span.has_left_space, span.has_right_space) {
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

        // Check 2-hit admission first; only compute `space_metrics` if at least one word with a
        // neighboring space actually qualifies for caching.
        let mut to_harvest = SmallVec::<[usize; 16]>::new();
        let mut needs_space_metrics = false;
        if let Some(mut cache) = self.0.try_write() {
            for (word_ix, &span) in words.iter().enumerate() {
                let word_str = &text[span.start..span.end];
                if word_str.len() > MAX_CACHED_WORD_BYTES {
                    continue;
                }
                if cache.contains_word(font_key, word_str) || cache.record_seen(font_key, word_str)
                {
                    needs_space_metrics |= span.has_left_space || span.has_right_space;
                    to_harvest.push(word_ix);
                }
            }
            if to_harvest.is_empty() {
                return WordLayoutOutcome::LaidOut(layout);
            }
            // If space metrics are already ready (or unneeded), harvest under this same write lock.
            if !needs_space_metrics || cached_space.is_some() {
                let space = match cached_space {
                    Some(SpaceMetricsEntry::Supported(space)) => Some(space),
                    Some(SpaceMetricsEntry::Unsupported) if needs_space_metrics => {
                        return WordLayoutOutcome::LaidOut(layout);
                    }
                    _ => None,
                };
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
        } else {
            return WordLayoutOutcome::LaidOut(layout);
        }

        // Compute `space_metrics` outside all locks, then insert metrics + harvested words.
        let computed = compute_space_metrics(state, font_id, sized_font);
        cached_space = Some(computed);
        if let Some(mut cache) = self.0.try_write() {
            cache.insert_space_metrics(font_key, computed);
            if let Some(SpaceMetricsEntry::Supported(space)) = cached_space {
                harvest_selected_words(
                    &mut cache,
                    font_key,
                    text,
                    words,
                    &to_harvest,
                    &raw,
                    line_width,
                    Some(space),
                );
            }
        }

        WordLayoutOutcome::LaidOut(layout)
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
    space: Option<SpaceMetrics>,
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
                slot.as_ref()
                    .is_none_or(|w| w.matches_context(span.has_left_space, span.has_right_space))
            });
        if already_covered {
            continue;
        }
        while raw_cursor < raw.len() && raw[raw_cursor].index < span.start {
            raw_cursor += 1;
        }
        let word = harvest_word_at(raw, raw_cursor, line_width, space, span);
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
) -> SpaceMetricsEntry {
    let one_line = shape_single_font_line(" ", true, sized_font);
    let Some(one_raw) =
        extract_primary_font_glyphs(state, font_id, sized_font, &one_line, " ", true)
    else {
        return SpaceMetricsEntry::Unsupported;
    };
    if one_raw.len() != 1 || one_raw[0].index != 0 || one_raw[0].x != 0.0 || one_raw[0].y != 0.0 {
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
    if !multi_space_step.is_finite() || (two_width - (multi_space_step + space_width)).abs() > 1e-6
    {
        return SpaceMetricsEntry::Unsupported;
    }

    SpaceMetricsEntry::Supported(SpaceMetrics {
        space_glyph,
        space_width,
        multi_space_step,
        space_y: one_raw[0].y,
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

#[cfg(test)]
mod tests {
    use super::{
        MAX_CACHED_FONT_SIZES, MAX_CACHED_WORD_BYTES, MAX_SHAPED_WORD_TEXT, is_plain_ltr_char,
    };
    use crate::AppleTextSystem;
    use crate::text_system::{AppleTextSystemState, MAX_SIZED_FONTS, may_join_another};
    use gpui::{
        FontFallbacks, FontRun, FontStyle, FontWeight, LineLayout, MissingGlyph, MissingGlyphSink,
        PlatformTextSystem, font, px,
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
}
