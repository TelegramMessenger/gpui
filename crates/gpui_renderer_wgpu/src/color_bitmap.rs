//! Draws the color bitmaps of a font in the size of the text.
//!
//! A font like Noto Color Emoji has one large picture for each glyph. Swash can draw it too, but
//! it reads and converts a pixel again for every weight it is multiplied with, which takes millions
//! of instructions for a single emoji. This module does the same sums over the visible pixels,
//! which are converted once, so the bytes are the same.

use std::{array, io::Cursor};

use png::{ColorType, DecodeOptions, Decoder, Limits, Transformations};
use skrifa::{
    FontRef, GlyphId, MetadataProvider as _,
    bitmap::{BitmapData, BitmapGlyph, BitmapStrikes, Origin},
    color::ColorGlyphFormat,
    raw::TableProvider as _,
    string::StringId,
};
use swash::{
    scale::{
        Source, StrikeWith,
        image::{Content, Image},
    },
    zeno::Placement,
};

/// How many source pixels the filter reaches in each direction before it is stretched.
const FILTER_REACH: f32 = 2.;

/// The most source pixels in a row or column that swash blends into one pixel.
const MAX_WEIGHTS: usize = 64;

/// How many weights are applied without a check in between.
const GROUP: usize = 4;

/// Draws color bitmaps, keeping its buffers for the next one.
pub(crate) struct ColorBitmaps {
    /// The bitmap in the size of its strike. A pixel is an index of `palette`, or has 4 bytes.
    bitmap: Vec<u8>,
    /// 256 colors, or none if a pixel of the bitmap has 4 bytes.
    palette: Vec<[u8; 4]>,
    /// The bitmap in its final width, but still in the height of its strike.
    narrowed: Vec<[u8; 4]>,
    /// A row or column to scale.
    line: Vec<Pixel>,
    /// For the rows and for the columns. The next emoji of the same size needs them again.
    filters: [Filter; 2],
}

impl ColorBitmaps {
    pub(crate) fn new() -> Self {
        Self {
            bitmap: Vec::new(),
            palette: Vec::new(),
            narrowed: Vec::new(),
            line: Vec::new(),
            filters: Default::default(),
        }
    }

    /// Draws the color bitmap of a glyph into `image`. Returns `false` if the glyph has none that can
    /// be decoded, or if it also has colored outlines, which come first.
    pub(crate) fn render_into(
        &mut self,
        font_data: &[u8],
        face_index: u32,
        glyph_id: u16,
        pixels_per_em: f32,
        image: &mut Image,
    ) -> bool {
        image.clear();
        let glyph_id = GlyphId::from(glyph_id);
        let Ok(font) = FontRef::from_index(font_data, face_index) else {
            return false;
        };
        let outlines = font.color_glyphs();
        if pixels_per_em <= 0.
            || outlines
                .get_with_format(glyph_id, ColorGlyphFormat::ColrV0)
                .is_some()
        {
            return false;
        }
        let Some(glyph) = nearest_bitmap(&font, glyph_id, pixels_per_em) else {
            return false;
        };
        let BitmapData::Png(png) = glyph.data else {
            return false;
        };
        // Only a broken font has bitmaps for no pixels per em.
        if glyph.ppem_y <= 0. {
            return false;
        }
        let scale = pixels_per_em / glyph.ppem_y;
        let Some([width, height]) = self.decode(png) else {
            return false;
        };
        let top = match glyph.placement_origin {
            Origin::TopLeft => glyph.inner_bearing_y,
            Origin::BottomLeft => bottom(&font, &glyph) + height as f32,
        };
        image.source = Source::ColorBitmap(StrikeWith::BestFit);
        image.content = Content::Color;
        image.placement = Placement {
            left: (glyph.inner_bearing_x * scale) as i32,
            top: (top * scale) as i32,
            width: (width as f32 * scale) as u32,
            height: (height as f32 * scale) as u32,
        };
        if scale != 1. {
            self.resize([width, height], image);
        } else if self.palette.is_empty() {
            std::mem::swap(&mut image.data, &mut self.bitmap);
        } else {
            let color = |&index: &u8| self.palette[usize::from(index)];
            image.data.extend(self.bitmap.iter().flat_map(color));
        }
        true
    }

    /// Decodes a picture into `bitmap` and returns its size.
    fn decode(&mut self, png: &[u8]) -> Option<[usize; 2]> {
        let mut options = DecodeOptions::default();
        // Swash doesn't check them either.
        options.set_ignore_checksums(true);
        let mut decoder = Decoder::new_with_options(Cursor::new(png), options);
        if decoder.read_header_info().ok()?.color_type != ColorType::Indexed {
            decoder.set_transformations(Transformations::ALPHA | Transformations::STRIP_16);
        }
        let mut reader = decoder.read_info().ok()?;
        let (width, height) = reader.info().size();
        let [width, height] = [width as usize, height as usize];
        // A broken picture can claim any size.
        let is_allowed = |pixels: &usize| *pixels <= Limits::default().bytes / 4;
        width.checked_mul(height).filter(is_allowed)?;
        self.bitmap.resize(reader.output_buffer_size()?, 0);
        self.palette.clear();
        let frame = reader.next_frame(&mut self.bitmap).ok()?;
        match frame.color_type {
            ColorType::Rgba => {}
            ColorType::GrayscaleAlpha => {
                let (pixels, _) = self.bitmap.as_chunks::<2>();
                let pixels = pixels.iter();
                self.bitmap = pixels
                    .flat_map(|&[gray, alpha]| [gray, gray, gray, alpha])
                    .collect();
            }
            ColorType::Indexed => {
                let info = reader.info();
                let (colors, _) = info.palette.as_deref()?.as_chunks::<3>();
                let alphas = info.trns.as_deref().unwrap_or_default();
                self.palette.extend((0..256).map(|index| {
                    let [red, green, blue] = colors.get(index).copied().unwrap_or_default();
                    let alpha = alphas.get(index).copied().unwrap_or(255);
                    [red, green, blue, alpha]
                }));
                let bits = frame.bit_depth as usize;
                if bits < 8 {
                    let index = |row: &[u8], x: usize| {
                        let from_left = x * bits;
                        row[from_left / 8] << (from_left % 8) >> (8 - bits)
                    };
                    let rows = self.bitmap.chunks_exact(frame.line_size);
                    self.bitmap = rows
                        .flat_map(|row| (0..width).map(move |x| index(row, x)))
                        .collect();
                }
            }
            // The decoder adds an alpha channel.
            ColorType::Grayscale | ColorType::Rgb => return None,
        }
        Some([width, height])
    }

    /// Scales the bitmap to the size of `image`, first its rows and then its columns.
    fn resize(&mut self, [width, height]: [usize; 2], image: &mut Image) {
        let new_width = image.placement.width as usize;
        let new_height = image.placement.height as usize;
        if new_width == 0 || new_height == 0 {
            return;
        }
        let line = &mut self.line;
        let [horizontal, vertical] = &mut self.filters;
        horizontal.fit(width, new_width);
        self.narrowed.clear();
        self.narrowed.resize(new_width * height, [0; 4]);
        if let Ok(palette) = <&[[u8; 4]; 256]>::try_from(&*self.palette) {
            let colors = palette.each_ref().map(Pixel::new);
            let color = |&index: &u8| colors[usize::from(index)];
            horizontal.scale(line, &self.bitmap, color, &mut self.narrowed);
        } else {
            let (pixels, _) = self.bitmap.as_chunks::<4>();
            horizontal.scale(line, pixels, Pixel::new, &mut self.narrowed);
        }

        vertical.fit(height, new_height);
        image.data.resize(new_width * new_height * 4, 0);
        let (target, _) = image.data.as_chunks_mut::<4>();
        vertical.scale(line, &self.narrowed, Pixel::new, target);
    }
}

/// The bitmap of a glyph in the strike that swash takes for [`StrikeWith::BestFit`].
fn nearest_bitmap<'a>(
    font: &FontRef<'a>,
    glyph_id: GlyphId,
    pixels_per_em: f32,
) -> Option<BitmapGlyph<'a>> {
    let mut nearest = None;
    for strike in BitmapStrikes::new(font).iter() {
        if let Some(bitmap) = strike.get(glyph_id) {
            nearest = Some(bitmap);
            if strike.ppem() >= pixels_per_em.trunc() {
                break;
            }
        }
    }
    nearest
}

/// How far the lower edge of a bitmap lies above the baseline.
fn bottom(font: &FontRef<'_>, glyph: &BitmapGlyph<'_>) -> f32 {
    // Swash knows that the font of Apple doesn't tell it.
    let mut families = font.localized_strings(StringId::FAMILY_NAME);
    if glyph.inner_bearing_y == 0.
        && families
            .next()
            .is_some_and(|family| family.chars().eq("Apple Color Emoji".chars()))
    {
        let units_per_em = font.head().map_or(800, |head| head.units_per_em());
        (-100. * (glyph.ppem_y / f32::from(units_per_em))).round()
    } else {
        glyph.inner_bearing_y
    }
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

/// A weight for each channel, aligned like a [`Pixel`].
#[derive(Clone, Copy)]
#[repr(align(16))]
struct Weight([f32; 4]);

/// What the pixels of a line are made of when its length changes.
#[derive(Default)]
struct Filter {
    /// The length of the lines to scale.
    length: usize,
    spans: Vec<Span>,
    /// The weights of all spans. Each has the same number of groups, filled up with zeros.
    weights: Vec<[Weight; GROUP]>,
    groups: usize,
}

/// The source pixels of one pixel.
struct Span {
    start: usize,
    end: usize,
    /// Where the weights are highest.
    center: f32,
    /// What brings the sum of the weights to 1.
    normalizer: f32,
}

impl Filter {
    fn fit(&mut self, length: usize, new_length: usize) {
        if self.length == length && self.spans.len() == new_length {
            return;
        }
        self.length = length;
        self.spans.clear();
        self.weights.clear();
        let ratio = length as f32 / new_length as f32;
        let stretch = ratio.max(1.);
        let reach = FILTER_REACH * stretch;
        let inverse_stretch = 1. / stretch;
        let distance = |center: f32, index: usize| (index as f32 - center) * inverse_stretch;
        for position in 0..new_length {
            let center = (position as f32 + 0.5) * ratio;
            let mut start = ((center - reach).floor() as usize).min(length - 1);
            let mut end = ((center + reach).ceil() as usize).clamp(start + 1, length);
            while end - start > MAX_WEIGHTS {
                start += 1;
                end -= 1;
            }
            let center = center - 0.5;
            // The first and the last pixel are often out of reach. A pixel in reach can have a weight
            // of zero too, but the spans are only in order if it stays.
            start += usize::from(distance(center, start) <= -FILTER_REACH);
            end -= usize::from(distance(center, end - 1) >= FILTER_REACH);
            let weights = (start..end).map(|index| mitchell(distance(center, index)));
            let sum = weights.sum::<f32>();
            self.spans.push(Span {
                start,
                end,
                center,
                normalizer: 1. / sum,
            });
        }
        let most = self.spans.iter().map(|span| span.end - span.start).max();
        self.groups = most.unwrap_or(0).div_ceil(GROUP);
        for span in &self.spans {
            let mut distances = (span.start..span.end).map(|index| distance(span.center, index));
            let mut weight = |_| Weight([distances.next().map_or(0., mitchell); 4]);
            let groups = (0..self.groups).map(|_| array::from_fn(&mut weight));
            self.weights.extend(groups);
        }
    }

    /// Scales each row of `source` into a column of `target`, which is transparent before.
    fn scale<T>(
        &self,
        line: &mut Vec<Pixel>,
        source: &[T],
        pixel: impl Fn(&T) -> Pixel,
        target: &mut [[u8; 4]],
    ) {
        let rows = source.chunks_exact(self.length);
        let columns = rows.len();
        let count = self.groups * GROUP;
        for (column, row) in rows.enumerate() {
            line.clear();
            line.extend(row.iter().map(&pixel));
            // Transparent pixels add nothing to the sums, so a span with only such pixels stays
            // transparent.
            let is_visible = |pixel: &Pixel| pixel.channels[3] > 0.;
            let Some(first) = line.iter().position(is_visible) else {
                continue;
            };
            let last = line.iter().rposition(is_visible).unwrap_or(first);
            let first_span = self.spans.partition_point(|span| span.end <= first);
            let end_span = self.spans.partition_point(|span| span.start <= last);
            // The weights for the pixels behind the end are zero.
            line.resize(self.length + count, Pixel::new(&[0; 4]));
            let weights = self.weights[first_span * self.groups..].chunks_exact(self.groups);
            let target = target[first_span * columns..].chunks_exact_mut(columns);
            let spans = self.spans[first_span..end_span].iter();
            for ((span, weights), target) in spans.zip(weights).zip(target) {
                let mut sums = [0.; 4];
                let (pixels, _) = line[span.start..span.start + count].as_chunks::<GROUP>();
                for (pixels, weights) in pixels.iter().zip(weights) {
                    for (&Pixel { channels, factors }, &Weight(weight)) in
                        pixels.iter().zip(weights)
                    {
                        for channel in 0..4 {
                            sums[channel] += channels[channel] * weight[channel] * factors[channel];
                        }
                    }
                }
                if sums[3] > 0. {
                    let inverse_alpha = 1. / sums[3];
                    let factors = [inverse_alpha, inverse_alpha, inverse_alpha, span.normalizer];
                    for (channel, byte) in target[column].iter_mut().enumerate() {
                        *byte = to_byte(sums[channel] * factors[channel] * 255.);
                    }
                }
            }
        }
    }
}

/// The same as `value as u8` for values below 256 that aren't negative, but in steps that the
/// compiler can do for all channels at once.
fn to_byte(value: f32) -> u8 {
    // From here on, all numbers are whole.
    const WHOLE: f32 = (1 << 23) as f32;
    let rounded = value + WHOLE;
    let is_rounded_up = rounded - WHOLE > value;
    (rounded.to_bits() - u32::from(is_rounded_up)) as u8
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
    use swash::{
        FontRef, GlyphId,
        scale::{Render, ScaleContext},
    };

    /// Has a round picture with soft edges at 32 and 109 pixels per em for "A", and one that fades
    /// from side to side at 109 pixels per em for "B". "C" is a ring with a palette at 109 pixels
    /// per em. At 32, "D" has a palette of 16 colors, "E" is gray, and "F" also has an outline. "G"
    /// has no alpha, and "H" is the same picture with 16 bits for each channel.
    const FONT: &[u8] = include_bytes!("../../gpui/test_fonts/GpuiTestBitmap.ttf");

    /// Is called Apple Color Emoji and has a picture without an offset for "A".
    const APPLE_FONT: &[u8] = include_bytes!("../../gpui/test_fonts/GpuiTestAppleBitmap.ttf");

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
        let mut context = ScaleContext::new();
        let mut bitmaps = ColorBitmaps::new();
        for (data, characters) in [(FONT, "ABCDEG "), (APPLE_FONT, "A")] {
            let font = FontRef::from_index(data, 0).unwrap();
            for (size, character) in SIZES
                .into_iter()
                .flat_map(|size| characters.chars().map(move |character| (size, character)))
            {
                let glyph_id = font.charmap().map(character);
                let expected = swash_image(&mut context, font, glyph_id, size);
                let mut image = Image::new();
                let is_drawn = bitmaps.render_into(data, 0, glyph_id, size, &mut image);
                assert_eq!(is_drawn, expected.is_some(), "{character:?} at {size}");
                let Some(expected) = expected else { continue };
                assert_eq!(bounds(&image), bounds(&expected), "{character:?} at {size}");
                assert_eq!(image.content, expected.content);
                assert!(image.data == expected.data, "{character:?} at {size}");
            }
        }
    }

    #[test]
    fn channels_with_16_bits_look_like_those_with_8() {
        let charmap = FontRef::from_index(FONT, 0).unwrap().charmap();
        let mut bitmaps = ColorBitmaps::new();
        for size in [20., 32.] {
            let [expected, image] = ['G', 'H'].map(|character| {
                let mut image = Image::new();
                let glyph_id = charmap.map(character);
                assert!(bitmaps.render_into(FONT, 0, glyph_id, size, &mut image));
                image
            });
            assert_eq!(bounds(&image), bounds(&expected), "at {size}");
            assert!(image.data == expected.data, "at {size}");
        }
    }

    #[test]
    fn spans_are_in_order() {
        let mut filter = Filter::default();
        for length in 1..32 {
            for new_length in 1..64 {
                filter.fit(length, new_length);
                let starts = filter.spans.is_sorted_by_key(|span| span.start);
                let ends = filter.spans.is_sorted_by_key(|span| span.end);
                assert!(starts && ends, "{length} to {new_length}");
            }
        }
    }

    #[test]
    fn colored_outlines_come_before_a_bitmap() {
        let glyph_id = FontRef::from_index(FONT, 0).unwrap().charmap().map('F');
        assert!(!ColorBitmaps::new().render_into(FONT, 0, glyph_id, 32., &mut Image::new()));
    }

    #[test]
    fn broken_bitmaps_are_not_drawn() {
        let glyph_id = FontRef::from_index(FONT, 0).unwrap().charmap().map('C');
        let mut bitmaps = ColorBitmaps::new();
        let mut draw = |font: &[u8]| {
            let mut image = Image::new();
            let is_drawn = bitmaps.render_into(font, 0, glyph_id, 40., &mut image);
            is_drawn.then_some(image.data)
        };
        let whole = draw(FONT);
        assert!(whole.is_some());
        // A wrong checksum doesn't matter, but a size of 2^20, pixels that can't be decoded, and 0
        // pixels per em do.
        let size = [0, 16, 0, 0, 0, 16, 0, 0];
        let pixels_per_em = [0, 109, 0, 72];
        for (name, offset, bytes, expected) in [
            (b"IHDR", 17, &[0; 4][..], &whole),
            (b"IHDR", 4, &size, &None),
            (b"IDAT", 4, &[255; 8], &None),
            (&pixels_per_em, 0, &[0; 2], &None),
        ] {
            let mut font = FONT.to_vec();
            for index in (0..FONT.len()).filter(|&index| FONT[index..].starts_with(name)) {
                font[index + offset..][..bytes.len()].copy_from_slice(bytes);
            }
            assert_eq!(&draw(&font), expected);
            assert_eq!(draw(FONT), whole);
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
