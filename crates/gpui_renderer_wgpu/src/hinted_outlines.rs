//! Keeps the hinted outlines of the glyphs that were drawn last.
//!
//! A glyph is drawn anew for each of its subpixel positions, but its hinted outline is the same
//! for all of them, and hinting it takes several times as long as drawing it.

use std::mem;

use gpui::{FontId, GlyphId};
use gpui_util::collections::FxHashMap;
use swash::scale::outline::Outline;

/// How many outlines are kept before the older half can go.
const HALF: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct OutlineKey {
    font_id: FontId,
    glyph_id: GlyphId,
    pixel_size: u32,
}

impl OutlineKey {
    pub(crate) fn new(font_id: FontId, glyph_id: GlyphId, pixel_size: f32) -> Self {
        Self {
            font_id,
            glyph_id,
            pixel_size: pixel_size.to_bits(),
        }
    }
}

#[derive(Default)]
pub(crate) struct HintedOutlines {
    recent: FxHashMap<OutlineKey, Outline>,
    older: FxHashMap<OutlineKey, Outline>,
}

impl HintedOutlines {
    pub(crate) fn get(&mut self, key: OutlineKey) -> Option<&Outline> {
        if let Some(outline) = self.older.remove(&key) {
            self.insert(key, outline);
        }
        self.recent.get(&key)
    }

    pub(crate) fn insert(&mut self, key: OutlineKey, outline: Outline) {
        if self.recent.len() == HALF {
            self.older = mem::take(&mut self.recent);
        }
        self.recent.insert(key, outline);
    }

    pub(crate) fn clear(&mut self) {
        self.recent = FxHashMap::default();
        self.older = FxHashMap::default();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.recent.len() + self.older.len()
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.recent.capacity() + self.older.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(glyph: usize) -> OutlineKey {
        OutlineKey::new(FontId(0), GlyphId(glyph as u32), 16.)
    }

    #[test]
    fn outlines_in_use_stay_and_the_others_go() {
        let mut outlines = HintedOutlines::default();
        outlines.insert(key(0), Outline::new());
        for glyph in 1..=10 * HALF {
            outlines.insert(key(glyph), Outline::new());
            assert!(outlines.get(key(0)).is_some(), "{glyph}");
            assert!(outlines.len() <= 2 * HALF);
        }
        let kept = |outlines: &mut HintedOutlines, glyph| outlines.get(key(glyph)).is_some();
        assert!((9 * HALF + 2..=10 * HALF).all(|glyph| kept(&mut outlines, glyph)));
        assert!(!(1..8 * HALF).any(|glyph| kept(&mut outlines, glyph)));
    }

    #[test]
    fn another_font_glyph_or_size_has_its_own_outline() {
        let mut outlines = HintedOutlines::default();
        outlines.insert(key(1), Outline::new());
        assert!(outlines.get(key(1)).is_some());
        for (font, glyph, size) in [(1, 1, 16.), (0, 2, 16.), (0, 1, 16.001)] {
            let other = OutlineKey::new(FontId(font), GlyphId(glyph), size);
            assert!(outlines.get(other).is_none(), "{font} {glyph} {size}");
        }
    }
}
