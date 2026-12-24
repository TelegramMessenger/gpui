//! Scales the color bitmaps of a font to the size of the text.
//!
//! A font like Noto Color Emoji has one large picture for each glyph. Swash can scale it too, but
//! it reads and converts a pixel again for every weight it is multiplied with, which takes millions
//! of instructions for a single emoji. This module does the same sums over pixels that are
//! converted once, so the bytes are the same.

use std::ops::Range;

use swash::{
    FontRef, GlyphId,
    scale::{
        ScaleContext, Source, StrikeWith,
        image::{Content, Image},
    },
    zeno::Placement,
};

/// How many source pixels the filter reaches in each direction before it is stretched.
const FILTER_REACH: f32 = 2.;

/// The most source pixels in a row or column that swash blends into one pixel.
const MAX_WEIGHTS: usize = 64;

/// Draws color bitmaps, keeping its buffers for the next one.
pub(crate) struct ColorBitmaps {
    /// The bitmap in the size of its strike.
    bitmap: Image,
    /// The bitmap in its final width, but still in the height of its strike.
    narrowed: Vec<[u8; 4]>,
    /// A row or column to scale.
    line: Vec<Pixel>,
    filter: Filter,
}

impl ColorBitmaps {
    pub(crate) fn new() -> Self {
        Self {
            bitmap: Image::new(),
            narrowed: Vec::new(),
            line: Vec::new(),
            filter: Filter::default(),
        }
    }

    /// Draws the color bitmap of a glyph into `image`. Returns `false` if the glyph has none, or if
    /// it also has colored outlines, which come first.
    pub(crate) fn render_into(
        &mut self,
        context: &mut ScaleContext,
        font: FontRef<'_>,
        glyph_id: GlyphId,
        pixels_per_em: f32,
        image: &mut Image,
    ) -> bool {
        image.clear();
        if pixels_per_em <= 0. {
            return false;
        }
        let Some((strike, strike_size)) = nearest_strike(&font, glyph_id, pixels_per_em as u16)
        else {
            return false;
        };
        // Swash doesn't scale a bitmap that has the right size already.
        let mut scaler = context.builder(font).size(strike_size.into()).build();
        let strike = StrikeWith::Index(strike);
        if scaler.scale_color_outline(glyph_id).is_some()
            || !scaler.scale_color_bitmap_into(glyph_id, strike, &mut self.bitmap)
            || self.bitmap.content != Content::Color
        {
            return false;
        }

        let scale = pixels_per_em / f32::from(strike_size);
        if scale == 1. {
            std::mem::swap(image, &mut self.bitmap);
            return true;
        }
        let Placement {
            left,
            top,
            width,
            height,
        } = self.bitmap.placement;
        image.source = Source::ColorBitmap(StrikeWith::BestFit);
        image.content = Content::Color;
        image.placement = Placement {
            left: (left as f32 * scale) as i32,
            top: (top as f32 * scale) as i32,
            width: (width as f32 * scale) as u32,
            height: (height as f32 * scale) as u32,
        };
        self.resize([width, height].map(|length| length as usize), image);
        true
    }

    /// Scales the bitmap to the size of `image`, first its rows and then its columns.
    fn resize(&mut self, [width, height]: [usize; 2], image: &mut Image) {
        let new_width = image.placement.width as usize;
        let new_height = image.placement.height as usize;
        if new_width == 0 || new_height == 0 {
            return;
        }

        self.narrowed.clear();
        self.narrowed.resize(new_width * height, [0; 4]);
        self.filter.fit(width, new_width);
        let (pixels, _) = self.bitmap.data.as_chunks::<4>();
        let rows = pixels.chunks_exact(width);
        for (row, target) in rows.zip(self.narrowed.chunks_exact_mut(new_width)) {
            self.line.clear();
            self.line.extend(row.iter().map(Pixel::new));
            self.filter.scale(&self.line, target.iter_mut());
        }

        image.data.resize(new_width * new_height * 4, 0);
        self.filter.fit(height, new_height);
        let (target, _) = image.data.as_chunks_mut::<4>();
        for x in 0..new_width {
            let column = self.narrowed[x..].iter().step_by(new_width);
            self.line.clear();
            self.line.extend(column.map(Pixel::new));
            let target = target[x..].iter_mut().step_by(new_width);
            self.filter.scale(&self.line, target);
        }
    }
}

/// The index and size of the strike that swash takes for [`StrikeWith::BestFit`].
fn nearest_strike(font: &FontRef<'_>, glyph_id: GlyphId, size: u16) -> Option<(u32, u16)> {
    let mut nearest = None;
    for (index, strike) in (0..).zip(font.color_strikes()) {
        if strike.contains(glyph_id) {
            nearest = Some((index, strike.ppem()));
            if strike.ppem() >= size {
                break;
            }
        }
    }
    nearest
}

/// A pixel with channels between 0 and 1, aligned for vector instructions.
#[derive(Clone, Copy)]
#[repr(align(16))]
struct Pixel {
    channels: [f32; 4],
    /// The alpha for the colors, and 1 for the alpha itself.
    factors: [f32; 4],
}

impl Pixel {
    fn new(bytes: &[u8; 4]) -> Self {
        let channels = bytes.map(|byte| f32::from(byte) * (1. / 255.));
        let alpha = channels[3];
        Self {
            channels,
            factors: [alpha, alpha, alpha, 1.],
        }
    }
}

/// What the pixels of a line are made of when its length changes.
#[derive(Default)]
struct Filter {
    spans: Vec<Span>,
    weights: Vec<f32>,
}

/// The source pixels of one pixel.
struct Span {
    start: usize,
    weights: Range<usize>,
    /// What brings the sum of the weights to 1.
    normalizer: f32,
}

impl Filter {
    fn fit(&mut self, length: usize, new_length: usize) {
        self.spans.clear();
        self.weights.clear();
        let ratio = length as f32 / new_length as f32;
        let stretch = ratio.max(1.);
        let reach = FILTER_REACH * stretch;
        let inverse_stretch = 1. / stretch;
        for position in 0..new_length {
            let center = (position as f32 + 0.5) * ratio;
            let mut start = ((center - reach).floor() as usize).min(length - 1);
            let mut end = ((center + reach).ceil() as usize).clamp(start + 1, length);
            while end - start > MAX_WEIGHTS {
                start += 1;
                end -= 1;
            }
            let center = center - 0.5;
            let first_weight = self.weights.len();
            let distances = (start..end).map(|index| (index as f32 - center) * inverse_stretch);
            self.weights.extend(distances.map(mitchell));
            let weights = first_weight..self.weights.len();
            let sum = self.weights[weights.clone()].iter().sum::<f32>();
            self.spans.push(Span {
                start,
                weights,
                normalizer: 1. / sum,
            });
        }
    }

    fn scale<'a>(&self, line: &[Pixel], target: impl Iterator<Item = &'a mut [u8; 4]>) {
        for (span, target) in self.spans.iter().zip(target) {
            let mut sums = [0.; 4];
            let weights = &self.weights[span.weights.clone()];
            for (&Pixel { channels, factors }, weight) in line[span.start..].iter().zip(weights) {
                for channel in 0..4 {
                    sums[channel] += channels[channel] * weight * factors[channel];
                }
            }
            if sums[3] != 0. {
                let inverse_alpha = 1. / sums[3];
                let factors = [inverse_alpha, inverse_alpha, inverse_alpha, span.normalizer];
                for channel in 0..4 {
                    sums[channel] *= factors[channel];
                }
            }
            *target = sums.map(|channel: f32| (channel * 255.) as u8);
        }
    }
}

/// The Mitchell-Netravali filter, which swash uses for bitmaps.
fn mitchell(distance: f32) -> f32 {
    let x = distance.abs();
    if x < 1. {
        ((16. + x * x * (21. * x - 36.)) / 18.).abs()
    } else if x < 2. {
        ((32. + x * (-60. + x * (36. - 7. * x))) / 18.).abs()
    } else {
        0.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CosmicTextSystem;
    use gpui::{GlyphId as TextGlyphId, PlatformTextSystem, RenderGlyphParams, font, px};
    use swash::scale::Render;

    /// Has a round picture with soft edges at 32 and 109 pixels per em for "A", and one that fades
    /// from side to side at 109 pixels per em for "B".
    const FONT: &[u8] = include_bytes!("../../gpui/test_fonts/GpuiTestBitmap.ttf");

    /// Sizes below, at, between and above those of the pictures.
    const SIZES: [f32; 30] = [
        0., 0.5, 1., 2.5, 5., 7.3, 11., 12.5, 15., 16., 17.6, 20., 24., 29.9, 31.5, 32., 32.5, 33.,
        40., 52.5, 64., 80., 96., 108.9, 109., 109.5, 120., 150., 218., 300.,
    ];

    fn swash_image(
        context: &mut ScaleContext,
        font: FontRef<'_>,
        glyph_id: GlyphId,
        size: f32,
    ) -> Option<Image> {
        let mut scaler = context.builder(font).size(size).build();
        let source = Source::ColorBitmap(StrikeWith::BestFit);
        Render::new(&[source]).render(&mut scaler, glyph_id)
    }

    fn bounds(image: &Image) -> (i32, i32, u32, u32) {
        let placement = image.placement;
        (
            placement.left,
            placement.top,
            placement.width,
            placement.height,
        )
    }

    #[test]
    fn bitmaps_are_the_same_as_those_of_swash() {
        let font = FontRef::from_index(FONT, 0).unwrap();
        let mut context = ScaleContext::new();
        let mut bitmaps = ColorBitmaps::new();
        for character in ['A', 'B', ' '] {
            let glyph_id = font.charmap().map(character);
            for size in SIZES {
                let expected = swash_image(&mut context, font, glyph_id, size);
                let mut image = Image::new();
                let is_drawn = bitmaps.render_into(&mut context, font, glyph_id, size, &mut image);
                assert_eq!(is_drawn, expected.is_some(), "{character:?} at {size}");
                let Some(expected) = expected else { continue };
                assert_eq!(bounds(&image), bounds(&expected), "{character:?} at {size}");
                assert_eq!(image.content, expected.content);
                assert!(image.data == expected.data, "{character:?} at {size}");
            }
        }
    }

    #[test]
    fn emoji_are_rasterized_from_color_bitmaps() {
        let system = CosmicTextSystem::new_without_system_fonts("GpuiTestBitmap");
        system.add_fonts(vec![FONT.into()]).unwrap();
        let glyph_id = FontRef::from_index(FONT, 0).unwrap().charmap().map('B');
        for size in [15., 40., 109.] {
            let params = RenderGlyphParams {
                font_id: system.font_id(&font("GpuiTestBitmap")).unwrap(),
                glyph_id: TextGlyphId(glyph_id.into()),
                font_size: px(size),
                subpixel_variant: Default::default(),
                scale_factor: 1.,
                is_emoji: true,
                subpixel_rendering: false,
                dilation: 0,
            };
            let raster_bounds = system.glyph_raster_bounds(&params).unwrap();
            let (raster_size, pixels) = system.rasterize_glyph(&params, raster_bounds).unwrap();

            let font = FontRef::from_index(FONT, 0).unwrap();
            let expected = swash_image(&mut ScaleContext::new(), font, glyph_id, size).unwrap();
            let (left, top, width, height) = bounds(&expected);
            assert_eq!(
                (raster_bounds.origin.x.0, raster_bounds.origin.y.0),
                (left, -top)
            );
            assert_eq!(
                (raster_size.width.0 as u32, raster_size.height.0 as u32),
                (width, height)
            );
            let (expected, _) = expected.data.as_chunks::<4>();
            let expected = expected.iter().flat_map(|&[r, g, b, a]| [b, g, r, a]);
            assert!(pixels.into_iter().eq(expected), "at {size}");
        }
    }
}
