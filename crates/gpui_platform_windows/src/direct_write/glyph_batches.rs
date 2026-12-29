//! Which glyphs to ask DirectWrite for in one run.
//!
//! In a run of its own, a new glyph takes several times longer to rasterize than in a run with
//! others, and an emoji has a glyph for each of its layers. So new glyphs that are drawn soon after
//! each other share a run. Windows keeps their pictures, and asking for each of them afterwards is
//! cheap.

use std::collections::VecDeque;

use gpui::{FontId, GlyphId, LineLayout, Pixels, RenderGlyphParams};
use gpui_util::collections::{FxHashMap, FxHashSet};

const MAX_BATCH_GLYPHS: usize = 32;
/// About the pixels of a batch. Windows keeps 8 MB of pictures for all programs together.
const MAX_BATCH_PIXELS: f32 = 1024.0 * 1024.0;
/// Emoji have a picture for each layer. Most layers cover only a part of the emoji.
const EMOJI_LAYERS: f32 = 8.0;
const MAX_WAITING_GLYPHS: usize = 1024;
const MAX_FONT_SIZES: usize = 16;
const MAX_KNOWN_PICTURES: usize = 8192;

#[derive(Default)]
pub(super) struct GlyphBatches {
    /// The glyphs of new lines, each one once, in the order in which the lines have them.
    waiting: VecDeque<(SizedFont, GlyphId)>,
    /// All glyphs that have been in `waiting`, by the font and the bits of the font size.
    seen: FxHashMap<(FontId, u32), GlyphSet>,
    /// The pictures that DirectWrite was asked for, alone or in a batch.
    known: FxHashSet<Picture>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SizedFont {
    font_id: FontId,
    font_size: u32,
    is_emoji: bool,
}

impl SizedFont {
    fn new(font_id: FontId, font_size: Pixels, is_emoji: bool) -> Self {
        Self {
            font_id,
            font_size: font_size.as_f32().to_bits(),
            is_emoji,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Picture {
    font: SizedFont,
    glyph_id: GlyphId,
    scale_factor: u32,
    subpixel_variant: (u8, u8),
    subpixel_rendering: bool,
}

impl Picture {
    fn new(params: &RenderGlyphParams, glyph_id: GlyphId) -> Self {
        Self {
            font: SizedFont::new(params.font_id, params.font_size, params.is_emoji),
            glyph_id,
            scale_factor: params.scale_factor.to_bits(),
            subpixel_variant: (params.subpixel_variant.x, params.subpixel_variant.y),
            subpixel_rendering: params.subpixel_rendering,
        }
    }
}

/// A bit for each glyph that a font can have, as text and as an emoji.
struct GlyphSet(Box<[u64; 2048]>);

impl Default for GlyphSet {
    fn default() -> Self {
        Self(Box::new([0; 2048]))
    }
}

impl GlyphSet {
    /// Returns whether the glyph is new.
    #[inline(always)]
    fn insert(&mut self, GlyphId(glyph_id): GlyphId, is_emoji: bool) -> bool {
        let index = (glyph_id >> 6) as usize % 1024 + usize::from(is_emoji) * 1024;
        let bit = 1 << (glyph_id % 64);
        let is_new = self.0[index] & bit == 0;
        if is_new {
            self.0[index] |= bit;
        }
        is_new
    }
}

impl GlyphBatches {
    /// Remembers the new glyphs of a line that was just laid out.
    // This runs for every line with new text, but most of its glyphs have come up before.
    pub(super) fn add_line(&mut self, line: &LineLayout) {
        for run in &line.runs {
            let font = (run.font_id, line.font_size.as_f32().to_bits());
            if self.seen.len() >= MAX_FONT_SIZES && !self.seen.contains_key(&font) {
                self.seen.clear();
            }
            let seen = self.seen.entry(font).or_default();
            for glyph in &run.glyphs {
                if seen.insert(glyph.id, glyph.is_emoji) {
                    if self.waiting.len() >= MAX_WAITING_GLYPHS {
                        self.waiting.pop_front();
                    }
                    let font = SizedFont::new(run.font_id, line.font_size, glyph.is_emoji);
                    self.waiting.push_back((font, glyph.id));
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn waiting_len(&self) -> usize {
        self.waiting.len()
    }

    #[cfg(test)]
    pub(super) fn seen_len(&self) -> usize {
        self.seen.len()
    }

    /// Drops queued glyphs and per-font bitsets while keeping the known rasterized set warm.
    pub(super) fn trim_idle(&mut self) {
        self.waiting = VecDeque::new();
        self.seen = FxHashMap::default();
    }

    /// Returns the glyph of `params` and the new glyphs that follow it, or nothing if DirectWrite
    /// was already asked for its picture.
    pub(super) fn take(&mut self, params: &RenderGlyphParams) -> Vec<GlyphId> {
        if self.known.len() >= MAX_KNOWN_PICTURES {
            self.known.clear();
        }
        let first = Picture::new(params, params.glyph_id);
        if !self.known.insert(first) {
            return Vec::new();
        }
        let em_size = params.font_size.as_f32() * params.scale_factor;
        let layers = if params.is_emoji { EMOJI_LAYERS } else { 1.0 };
        let max_len = (MAX_BATCH_PIXELS / (em_size * em_size * layers)) as usize;
        let max_len = max_len.min(MAX_BATCH_GLYPHS);
        let mut batch = vec![params.glyph_id];
        let place = (first.font, params.glyph_id);
        let following = self.waiting.iter().skip_while(|glyph| **glyph != place);
        for (_, glyph_id) in following.filter(|(font, _)| *font == first.font) {
            if batch.len() >= max_len {
                break;
            }
            if self.known.insert(Picture::new(params, *glyph_id)) {
                batch.push(*glyph_id);
            }
        }
        batch
    }
}

#[cfg(test)]
mod tests {
    use gpui::{ShapedGlyph, ShapedRun, point, px};

    use super::*;

    fn line(font_size: f32, runs: &[(usize, &[u32], bool)]) -> LineLayout {
        LineLayout {
            font_size: px(font_size),
            runs: runs
                .iter()
                .map(|(font_id, glyphs, is_emoji)| ShapedRun {
                    font_id: FontId(*font_id),
                    glyphs: glyphs
                        .iter()
                        .map(|id| ShapedGlyph {
                            id: GlyphId(*id),
                            position: Default::default(),
                            index: 0,
                            is_emoji: *is_emoji,
                        })
                        .collect(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn params(font_size: f32, font_id: usize, glyph_id: u32) -> RenderGlyphParams {
        RenderGlyphParams {
            font_id: FontId(font_id),
            glyph_id: GlyphId(glyph_id),
            font_size: px(font_size),
            subpixel_variant: point(0, 0),
            scale_factor: 1.0,
            is_emoji: false,
            subpixel_rendering: false,
            dilation: 0,
        }
    }

    fn take(batches: &mut GlyphBatches, params: &RenderGlyphParams) -> Vec<u32> {
        batches.take(params).iter().map(|glyph| glyph.0).collect()
    }

    #[test]
    fn a_batch_has_the_new_glyphs_from_the_asked_one_on() {
        let mut batches = GlyphBatches::default();
        batches.add_line(&line(14.0, &[(1, &[5, 6, 5, 7], false)]));
        batches.add_line(&line(14.0, &[(1, &[7, 8], false)]));
        assert_eq!(take(&mut batches, &params(14.0, 1, 6)), [6, 7, 8]);
        // Windows has the pictures of the whole batch.
        for glyph in [6, 7, 8] {
            assert!(take(&mut batches, &params(14.0, 1, glyph)).is_empty());
        }
        assert_eq!(take(&mut batches, &params(14.0, 1, 5)), [5]);
        batches.add_line(&line(14.0, &[(1, &[6, 9, 5, 4], false)]));
        assert_eq!(take(&mut batches, &params(14.0, 1, 9)), [9, 4]);
    }

    #[test]
    fn a_glyph_that_was_not_laid_out_is_alone() {
        let mut batches = GlyphBatches::default();
        assert_eq!(take(&mut batches, &params(14.0, 1, 3)), [3]);
        batches.add_line(&line(14.0, &[(1, &[5, 6], false)]));
        assert_eq!(take(&mut batches, &params(14.0, 1, 4)), [4]);
        assert_eq!(take(&mut batches, &params(14.0, 1, 5)), [5, 6]);
    }

    #[test]
    fn pictures_that_differ_are_not_mixed() {
        let mut batches = GlyphBatches::default();
        batches.add_line(&line(
            14.0,
            &[(1, &[5, 6], false), (2, &[5, 7], false), (1, &[5, 8], true)],
        ));
        batches.add_line(&line(15.0, &[(1, &[5, 9], false)]));
        let first = params(14.0, 1, 5);
        let mut emoji = first.clone();
        emoji.is_emoji = true;
        assert_eq!(take(&mut batches, &first), [5, 6]);
        assert_eq!(take(&mut batches, &params(14.0, 2, 5)), [5, 7]);
        assert_eq!(take(&mut batches, &params(15.0, 1, 5)), [5, 9]);
        assert_eq!(take(&mut batches, &emoji), [5, 8]);
        let mut moved = first.clone();
        moved.subpixel_variant.x = 1;
        let mut scaled = first.clone();
        scaled.scale_factor = 1.5;
        let mut subpixel = first.clone();
        subpixel.subpixel_rendering = true;
        for other in [moved, scaled, subpixel] {
            assert_eq!(take(&mut batches, &other), [5, 6]);
            assert!(take(&mut batches, &other).is_empty());
        }
        assert!(take(&mut batches, &first).is_empty());
    }

    #[test]
    fn a_batch_is_smaller_for_large_glyphs() {
        let glyphs: Vec<u32> = (0..100).collect();
        let len = |font_size: f32, scale_factor, is_emoji| {
            let mut batches = GlyphBatches::default();
            batches.add_line(&line(font_size, &[(1, &glyphs, is_emoji)]));
            let mut params = params(font_size, 1, 0);
            params.scale_factor = scale_factor;
            params.is_emoji = is_emoji;
            batches.take(&params).len()
        };
        assert_eq!(len(14.0, 1.0, false), 32);
        assert_eq!(len(128.0, 1.0, false), 32);
        assert_eq!(len(128.0, 2.0, false), 16);
        assert_eq!(len(128.0, 1.0, true), 8);
        assert_eq!(len(4000.0, 1.0, false), 1);
        for font_size in [0.0, -14.0, f32::NAN, f32::INFINITY] {
            assert!((1..=32).contains(&len(font_size, 1.0, true)));
        }
    }

    #[test]
    fn the_memory_is_bounded() {
        let mut batches = GlyphBatches::default();
        for font_size in 1..200 {
            let glyphs: Vec<u32> = (0..700).map(|glyph| glyph * 93).collect();
            batches.add_line(&line(font_size as f32, &[(1, &glyphs, false)]));
            for glyph in &glyphs {
                batches.take(&params(font_size as f32, 1, *glyph));
            }
            assert!(batches.waiting.len() <= MAX_WAITING_GLYPHS);
            assert!(batches.seen.len() <= MAX_FONT_SIZES);
            assert!(batches.known.len() < MAX_KNOWN_PICTURES + MAX_BATCH_GLYPHS);
        }
        // The newest glyphs are kept.
        batches.known.clear();
        assert_eq!(
            take(&mut batches, &params(199.0, 1, 698 * 93)),
            [698 * 93, 699 * 93]
        );
    }

    #[test]
    fn every_glyph_has_its_own_bit() {
        let mut set = GlyphSet::default();
        for expected in [true, false] {
            for is_emoji in [false, true] {
                for glyph in 0..=u32::from(u16::MAX) {
                    assert_eq!(set.insert(GlyphId(glyph), is_emoji), expected, "{glyph}");
                }
            }
        }
        set.insert(GlyphId(u32::MAX), true);
    }
}
