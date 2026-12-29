//! Finds the sizes in which a font draws the same outlines.
//!
//! Many fonts, such as IBM Plex Sans, ask in their `head` table for hinting in whole pixel sizes.
//! Skrifa rounds the size then, as FreeType does, so text of 13.6 and of 14.4 pixels looks the same.
//! Text goes through many such sizes while it is zoomed.

use cosmic_text::Font;
use gpui_util::collections::FxHashMap;
use skrifa::{
    FontRef, MetadataProvider as _,
    instance::{LocationRef, NormalizedCoord, Size},
    outline::{HintingInstance, OutlineGlyphFormat, SmoothMode, Target},
    raw::types::F26Dot6,
};

/// The target that swash hints outlines for.
const TARGET: Target = Target::Smooth {
    mode: SmoothMode::Lcd,
    symmetric_rendering: true,
    preserve_linear_metrics: true,
};

/// Whether a font hints its outlines, for each whole pixel size that was asked for.
#[derive(Default)]
pub(crate) struct HintedSizes(FxHashMap<F26Dot6, bool>);

impl HintedSizes {
    /// The whole pixel size whose outlines `font` also has in `pixel_size`, if there is one.
    pub(crate) fn whole_size(
        &mut self,
        font: &Font,
        coords: &[swash::NormalizedCoord],
        pixel_size: f32,
    ) -> Option<f32> {
        let size = F26Dot6::from_f64(pixel_size.into()).round();
        let whole_size = size.to_f32();
        if size < F26Dot6::ONE || whole_size == pixel_size {
            return None;
        }
        self.0
            .entry(size)
            .or_insert_with(|| is_hinted_in_whole_sizes(font, coords, whole_size))
            .then_some(whole_size)
    }

    pub(crate) fn clear(&mut self) {
        self.0 = FxHashMap::default();
    }
}

fn is_hinted_in_whole_sizes(font: &Font, coords: &[swash::NormalizedCoord], size: f32) -> bool {
    // A bitmap of exactly this size would replace the outline.
    if font.as_swash().alpha_strikes().next().is_some() {
        return false;
    }
    let Ok(font) = FontRef::from_index(font.data(), font.as_peniko().index) else {
        return false;
    };
    let outlines = font.outline_glyphs();
    // The automatic hinter, for fonts without instructions, uses the exact size.
    if outlines.format() != Some(OutlineGlyphFormat::Glyf)
        || outlines.fractional_size_hinting()
        || !outlines.prefer_interpreter()
    {
        return false;
    }
    let coords = coords
        .iter()
        .map(|&coord| NormalizedCoord::from_bits(coord))
        .collect::<Vec<_>>();
    // A font can turn its hinting off, often in large sizes. Its outlines have the exact size then.
    HintingInstance::new(
        &outlines,
        Size::new(size),
        LocationRef::new(&coords),
        TARGET,
    )
    .is_ok_and(|instance| instance.is_enabled())
}
