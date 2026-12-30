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

use crate::svg_glyph::MAX_BITMAP_GLYPH_DIM;

/// How many source pixels the filter reaches in each direction before it is stretched.
const FILTER_REACH: f32 = 2.;

/// Result of attempting to render a glyph's color bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorBitmapOutcome {
    /// The glyph's PNG color bitmap was rendered into the destination image.
    Drawn,
    /// No PNG color bitmap applies (or COLRv0 outlines come first); callers may try swash.
    Fallback,
    /// A color bitmap exists or the requested size is invalid, and it is malformed or exceeds
    /// size limits; callers must skip swash's color bitmap scaler so it does not overflow or OOM.
    Refused,
}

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

    pub(crate) fn clear(&mut self) {
        *self = Self::new();
    }

    #[cfg(test)]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let Self {
            bitmap,
            palette,
            narrowed,
            line,
            filters,
        } = self;
        bitmap.capacity() * size_of::<u8>()
            + palette.capacity() * size_of::<[u8; 4]>()
            + narrowed.capacity() * size_of::<[u8; 4]>()
            + line.capacity() * size_of::<Pixel>()
            + filters
                .iter()
                .map(|filter| {
                    filter.spans.capacity() * size_of::<Span>()
                        + filter.weights.capacity() * size_of::<[Weight; GROUP]>()
                })
                .sum::<usize>()
    }

    /// Draws the color bitmap of a glyph into `image`.
    ///
    /// Returns [`ColorBitmapOutcome::Fallback`] if the glyph has no PNG color bitmap or also has
    /// `COLR` v0 outlines (which come first), and [`ColorBitmapOutcome::Refused`] if a color bitmap
    /// is malformed or would exceed bitmap size limits so callers do not hand the same bitmap to
    /// swash's unbounded resizer.
    #[cfg(test)]
    pub(crate) fn render_into(
        &mut self,
        font_data: &[u8],
        face_index: u32,
        glyph_id: u16,
        pixels_per_em: f32,
        image: &mut Image,
    ) -> ColorBitmapOutcome {
        self.render_into_with_colr_hint(font_data, face_index, glyph_id, pixels_per_em, true, image)
    }

    pub(crate) fn render_into_with_colr_hint(
        &mut self,
        font_data: &[u8],
        face_index: u32,
        glyph_id: u16,
        pixels_per_em: f32,
        has_colr: bool,
        image: &mut Image,
    ) -> ColorBitmapOutcome {
        image.clear();
        if !pixels_per_em.is_finite() || pixels_per_em <= 0. {
            return ColorBitmapOutcome::Refused;
        }
        let glyph_id = GlyphId::from(glyph_id);
        let Ok(font) = FontRef::from_index(font_data, face_index) else {
            return ColorBitmapOutcome::Fallback;
        };
        if has_colr {
            let outlines = font.color_glyphs();
            if outlines
                .get_with_format(glyph_id, ColorGlyphFormat::ColrV0)
                .is_some()
            {
                return ColorBitmapOutcome::Fallback;
            }
        }
        let Some(glyph) = nearest_bitmap(&font, glyph_id, pixels_per_em) else {
            return ColorBitmapOutcome::Fallback;
        };
        let png = match glyph.data {
            BitmapData::Png(png) => png,
            BitmapData::Bgra(_) => {
                // Validate raw BGRA bitmaps before letting swash allocate and scale them.
                let Some(scale) = checked_scale(pixels_per_em, glyph.ppem_y) else {
                    return ColorBitmapOutcome::Refused;
                };
                return if scaled_dimensions_fit(glyph.width, glyph.height, scale) {
                    ColorBitmapOutcome::Fallback
                } else {
                    ColorBitmapOutcome::Refused
                };
            }
            BitmapData::Mask(_) => return ColorBitmapOutcome::Fallback,
        };
        // Only a broken font has bitmaps for no pixels per em, or a non-finite scale.
        let Some(scale) = checked_scale(pixels_per_em, glyph.ppem_y) else {
            return ColorBitmapOutcome::Refused;
        };
        let Some([width, height]) = self.decode(png, scale) else {
            return ColorBitmapOutcome::Refused;
        };
        let top = match glyph.placement_origin {
            Origin::TopLeft => glyph.inner_bearing_y,
            Origin::BottomLeft => {
                let Some(bottom_y) = bottom(&font, &glyph) else {
                    return ColorBitmapOutcome::Refused;
                };
                bottom_y + height as f32
            }
        };
        let new_width = (width as f32 * scale) as u32;
        let new_height = (height as f32 * scale) as u32;
        let Some((left, top)) = checked_placement_origin(
            glyph.inner_bearing_x * scale,
            top * scale,
            new_width,
            new_height,
        ) else {
            return ColorBitmapOutcome::Refused;
        };
        image.source = Source::ColorBitmap(StrikeWith::BestFit);
        image.content = Content::Color;
        image.placement = Placement {
            left,
            top,
            width: new_width,
            height: new_height,
        };
        if scale != 1. {
            self.resize([width, height], image);
        } else if self.palette.is_empty() {
            std::mem::swap(&mut image.data, &mut self.bitmap);
        } else {
            let color = |&index: &u8| self.palette[usize::from(index)];
            image.data.extend(self.bitmap.iter().flat_map(color));
        }
        ColorBitmapOutcome::Drawn
    }

    /// Decodes a picture into `bitmap` and returns its size, rejecting pictures whose decoded or
    /// scaled dimensions exceed [`MAX_BITMAP_GLYPH_DIM`].
    fn decode(&mut self, png: &[u8], scale: f32) -> Option<[usize; 2]> {
        let mut options = DecodeOptions::default();
        // Swash doesn't check them either.
        options.set_ignore_checksums(true);
        let mut decoder = Decoder::new_with_options(Cursor::new(png), options);
        if decoder.read_header_info().ok()?.color_type != ColorType::Indexed {
            decoder.set_transformations(Transformations::ALPHA | Transformations::STRIP_16);
        }
        let mut reader = decoder.read_info().ok()?;
        let (width_u32, height_u32) = reader.info().size();
        if width_u32 == 0 || height_u32 == 0 || !scaled_dimensions_fit(width_u32, height_u32, scale)
        {
            return None;
        }
        let [width, height] = [width_u32 as usize, height_u32 as usize];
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

/// Computes a finite positive scale factor from `pixels_per_em` and a strike's `ppem_y`.
fn checked_scale(pixels_per_em: f32, ppem_y: f32) -> Option<f32> {
    if !pixels_per_em.is_finite() || pixels_per_em <= 0. || !ppem_y.is_finite() || ppem_y <= 0. {
        return None;
    }
    let scale = pixels_per_em / ppem_y;
    (scale.is_finite() && scale > 0.).then_some(scale)
}

/// Returns whether a bitmap of `width` by `height` and its scaled size fit within
/// [`MAX_BITMAP_GLYPH_DIM`] on each axis (bounding filter tables, intermediate buffers, and output
/// pixels).
fn scaled_dimensions_fit(width: u32, height: u32, scale: f32) -> bool {
    if width > MAX_BITMAP_GLYPH_DIM || height > MAX_BITMAP_GLYPH_DIM {
        return false;
    }
    let scaled_width = width as f32 * scale;
    let scaled_height = height as f32 * scale;
    let max_dim = (MAX_BITMAP_GLYPH_DIM + 1) as f32;
    scaled_width.is_finite()
        && scaled_height.is_finite()
        && scaled_width >= 0.
        && scaled_height >= 0.
        && scaled_width < max_dim
        && scaled_height < max_dim
}

/// Converts scaled placement coordinates to `i32` only when they are finite, fit in `i32` without
/// saturating, `-top` does not overflow, and `origin + size` stays in `i32` range.
fn checked_placement_origin(left: f32, top: f32, width: u32, height: u32) -> Option<(i32, i32)> {
    if !left.is_finite()
        || !top.is_finite()
        || left <= i32::MIN as f32
        || left >= i32::MAX as f32
        || top <= i32::MIN as f32
        || top >= i32::MAX as f32
    {
        return None;
    }
    let left = left as i32;
    let top = top as i32;
    let neg_top = top.checked_neg()?;
    let width = i32::try_from(width).ok()?;
    let height = i32::try_from(height).ok()?;
    left.checked_add(width)?;
    neg_top.checked_add(height)?;
    Some((left, top))
}

/// How far the lower edge of a bitmap lies above the baseline.
fn bottom(font: &FontRef<'_>, glyph: &BitmapGlyph<'_>) -> Option<f32> {
    // Swash knows that the font of Apple doesn't tell it.
    let mut families = font.localized_strings(StringId::FAMILY_NAME);
    if glyph.inner_bearing_y == 0.
        && families
            .next()
            .is_some_and(|family| family.chars().eq("Apple Color Emoji".chars()))
    {
        let units_per_em = font.head().map_or(800, |head| head.units_per_em());
        if units_per_em == 0 {
            return None;
        }
        Some((-100. * (glyph.ppem_y / f32::from(units_per_em))).round())
    } else {
        Some(glyph.inner_bearing_y)
    }
}

/// A pixel with channels between 0 and 1, aligned for 4-wide vector instructions.
#[derive(Clone, Copy)]
#[repr(align(16))]
struct Pixel {
    channels: [f32; 4],
    /// The alpha for the colors, and 1 for the alpha itself.
    factors: [f32; 4],
}

impl Pixel {
    const ZERO: Self = Self {
        channels: [0.0; 4],
        factors: [0.0, 0.0, 0.0, 1.0],
    };

    #[inline(always)]
    fn new(bytes: &[u8; 4]) -> Self {
        let channels = bytes.map(|byte| f32::from(byte) * (1. / 255.));
        let alpha = channels[3];
        Self {
            channels,
            factors: [alpha, alpha, alpha, 1.],
        }
    }
}

/// A weight broadcast across all 4 channels, aligned like a [`Pixel`].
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
        let count = self.groups * GROUP;
        let stride = self.length + count;
        let rows = source.chunks_exact(self.length);
        let columns = rows.len();
        if columns == 0 || self.spans.is_empty() {
            return;
        }
        // Keep 4 row scratch buffers with zero-filled sentinel tails so inner loops never re-zero.
        let total = stride * 4;
        if line.len() < total {
            line.resize(total, Pixel::ZERO);
        }
        for k in 0..4 {
            line[k * stride + self.length..(k + 1) * stride].fill(Pixel::ZERO);
        }

        let is_visible = |p: &Pixel| p.channels[3] > 0.0;
        let mut col = 0;
        while col + 4 <= columns {
            let base = col * self.length;
            let mut min_first = self.length;
            let mut max_last = 0usize;
            let mut any_visible = false;
            let mut all_opaque = true;
            for k in 0..4 {
                let src_row = &source[base + k * self.length..base + (k + 1) * self.length];
                let dst_row = &mut line[k * stride..k * stride + self.length];
                for (dst, src) in dst_row.iter_mut().zip(src_row) {
                    *dst = pixel(src);
                }
                if let Some(first) = dst_row.iter().position(is_visible) {
                    let last = dst_row.iter().rposition(is_visible).unwrap_or(first);
                    any_visible = true;
                    min_first = min_first.min(first);
                    max_last = max_last.max(last);
                    if all_opaque {
                        all_opaque = first == 0
                            && last + 1 == self.length
                            && dst_row.iter().all(|p| p.channels[3] == 1.0);
                    }
                } else {
                    all_opaque = false;
                }
            }
            if !any_visible {
                col += 4;
                continue;
            }
            let first_span = self.spans.partition_point(|span| span.end <= min_first);
            let end_span = self.spans.partition_point(|span| span.start <= max_last);
            let r0 = &line[0..stride];
            let r1 = &line[stride..stride * 2];
            let r2 = &line[stride * 2..stride * 3];
            let r3 = &line[stride * 3..stride * 4];
            let weights = self.weights[first_span * self.groups..end_span * self.groups]
                .chunks_exact(self.groups);
            if all_opaque {
                for ((span, weights), out_row) in self.spans[first_span..end_span]
                    .iter()
                    .zip(weights)
                    .zip(target[first_span * columns..end_span * columns].chunks_exact_mut(columns))
                {
                    let s = span.start;
                    let mut s0 = [0.0f32; 4];
                    let mut s1 = [0.0f32; 4];
                    let mut s2 = [0.0f32; 4];
                    let mut s3 = [0.0f32; 4];
                    let (p0, _) = r0[s..s + count].as_chunks::<GROUP>();
                    let (p1, _) = r1[s..s + count].as_chunks::<GROUP>();
                    let (p2, _) = r2[s..s + count].as_chunks::<GROUP>();
                    let (p3, _) = r3[s..s + count].as_chunks::<GROUP>();
                    for (((g0, g1), (g2, g3)), w_grp) in
                        p0.iter().zip(p1).zip(p2.iter().zip(p3)).zip(weights)
                    {
                        for tap in 0..GROUP {
                            let w = w_grp[tap].0;
                            let c0 = g0[tap].channels;
                            for c in 0..4 {
                                s0[c] += c0[c] * w[c];
                            }
                            let c1 = g1[tap].channels;
                            for c in 0..4 {
                                s1[c] += c1[c] * w[c];
                            }
                            let c2 = g2[tap].channels;
                            for c in 0..4 {
                                s2[c] += c2[c] * w[c];
                            }
                            let c3 = g3[tap].channels;
                            for c in 0..4 {
                                s3[c] += c3[c] * w[c];
                            }
                        }
                    }
                    let out = &mut out_row[col..col + 4];
                    write_pixel(&mut out[0], s0, span.normalizer);
                    write_pixel(&mut out[1], s1, span.normalizer);
                    write_pixel(&mut out[2], s2, span.normalizer);
                    write_pixel(&mut out[3], s3, span.normalizer);
                }
            } else {
                for ((span, weights), out_row) in self.spans[first_span..end_span]
                    .iter()
                    .zip(weights)
                    .zip(target[first_span * columns..end_span * columns].chunks_exact_mut(columns))
                {
                    let s = span.start;
                    let mut s0 = [0.0f32; 4];
                    let mut s1 = [0.0f32; 4];
                    let mut s2 = [0.0f32; 4];
                    let mut s3 = [0.0f32; 4];
                    let (p0, _) = r0[s..s + count].as_chunks::<GROUP>();
                    let (p1, _) = r1[s..s + count].as_chunks::<GROUP>();
                    let (p2, _) = r2[s..s + count].as_chunks::<GROUP>();
                    let (p3, _) = r3[s..s + count].as_chunks::<GROUP>();
                    for (((g0, g1), (g2, g3)), w_grp) in
                        p0.iter().zip(p1).zip(p2.iter().zip(p3)).zip(weights)
                    {
                        for tap in 0..GROUP {
                            let w = w_grp[tap].0;
                            let (c0, f0) = (g0[tap].channels, g0[tap].factors);
                            for c in 0..4 {
                                s0[c] += c0[c] * w[c] * f0[c];
                            }
                            let (c1, f1) = (g1[tap].channels, g1[tap].factors);
                            for c in 0..4 {
                                s1[c] += c1[c] * w[c] * f1[c];
                            }
                            let (c2, f2) = (g2[tap].channels, g2[tap].factors);
                            for c in 0..4 {
                                s2[c] += c2[c] * w[c] * f2[c];
                            }
                            let (c3, f3) = (g3[tap].channels, g3[tap].factors);
                            for c in 0..4 {
                                s3[c] += c3[c] * w[c] * f3[c];
                            }
                        }
                    }
                    let out = &mut out_row[col..col + 4];
                    write_pixel(&mut out[0], s0, span.normalizer);
                    write_pixel(&mut out[1], s1, span.normalizer);
                    write_pixel(&mut out[2], s2, span.normalizer);
                    write_pixel(&mut out[3], s3, span.normalizer);
                }
            }
            col += 4;
        }

        while col < columns {
            let src_row = &source[col * self.length..(col + 1) * self.length];
            let dst_row = &mut line[..self.length];
            for (dst, src) in dst_row.iter_mut().zip(src_row) {
                *dst = pixel(src);
            }
            let Some(first) = dst_row.iter().position(is_visible) else {
                col += 1;
                continue;
            };
            let last = dst_row.iter().rposition(is_visible).unwrap_or(first);
            let first_span = self.spans.partition_point(|span| span.end <= first);
            let end_span = self.spans.partition_point(|span| span.start <= last);
            let row = &line[..stride];
            let weights = self.weights[first_span * self.groups..end_span * self.groups]
                .chunks_exact(self.groups);
            for ((span, weights), out_row) in self.spans[first_span..end_span]
                .iter()
                .zip(weights)
                .zip(target[first_span * columns..end_span * columns].chunks_exact_mut(columns))
            {
                let mut sums = [0.0f32; 4];
                let (pixels, _) = row[span.start..span.start + count].as_chunks::<GROUP>();
                for (pixels, weights) in pixels.iter().zip(weights) {
                    for (&Pixel { channels, factors }, &Weight(weight)) in
                        pixels.iter().zip(weights)
                    {
                        for channel in 0..4 {
                            sums[channel] += channels[channel] * weight[channel] * factors[channel];
                        }
                    }
                }
                write_pixel(&mut out_row[col], sums, span.normalizer);
            }
            col += 1;
        }
    }
}

#[inline(always)]
fn write_pixel(out: &mut [u8; 4], sums: [f32; 4], normalizer: f32) {
    if sums[3] > 0.0 {
        let inverse_alpha = 1.0 / sums[3];
        let factors = [inverse_alpha, inverse_alpha, inverse_alpha, normalizer];
        for channel in 0..4 {
            out[channel] = to_byte(sums[channel] * factors[channel] * 255.0);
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
    use gpui::{
        GlyphId as TextGlyphId, IsZero as _, PlatformTextSystem, RenderGlyphParams, font, px,
    };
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
                let is_drawn = bitmaps.render_into(data, 0, glyph_id, size, &mut image)
                    == ColorBitmapOutcome::Drawn;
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
                assert_eq!(
                    bitmaps.render_into(FONT, 0, glyph_id, size, &mut image),
                    ColorBitmapOutcome::Drawn
                );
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
        assert_eq!(
            ColorBitmaps::new().render_into(FONT, 0, glyph_id, 32., &mut Image::new()),
            ColorBitmapOutcome::Fallback
        );
    }

    #[test]
    fn broken_bitmaps_are_not_drawn() {
        let glyph_id = FontRef::from_index(FONT, 0).unwrap().charmap().map('C');
        let mut bitmaps = ColorBitmaps::new();
        let mut draw = |font: &[u8]| {
            let mut image = Image::new();
            let outcome = bitmaps.render_into(font, 0, glyph_id, 40., &mut image);
            (outcome == ColorBitmapOutcome::Drawn).then_some(image.data)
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

    #[test]
    fn invalid_and_oversized_color_bitmaps_are_refused_without_swash_fallback() {
        let charmap = FontRef::from_index(FONT, 0).unwrap().charmap();
        let glyph_a = charmap.map('A');
        let glyph_c = charmap.map('C');
        let mut bitmaps = ColorBitmaps::new();

        // Non-finite, non-positive, and oversized pixel sizes are refused immediately without
        // looping or allocating in `Filter::fit` / `resize`.
        for size in [
            0.,
            -16.,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            (MAX_BITMAP_GLYPH_DIM + 1) as f32,
        ] {
            let mut image = Image::new();
            assert_eq!(
                bitmaps.render_into(FONT, 0, glyph_a, size, &mut image),
                ColorBitmapOutcome::Refused,
                "size {size}"
            );
            assert!(image.data.is_empty(), "size {size}");
        }

        // A strike claiming `ppem_y = 1` at a normal 40px font size scales a 109x109 PNG to
        // 4360x4360 (> MAX_BITMAP_GLYPH_DIM) and must be refused both directly and through
        // `CosmicTextSystem` (which must not fall through to swash's unbounded bitmap scaler).
        let mut tiny_ppem = FONT.to_vec();
        let strike_header = [0, 109, 0, 72];
        for index in (0..FONT.len()).filter(|&index| FONT[index..].starts_with(&strike_header)) {
            tiny_ppem[index..index + 2].copy_from_slice(&[0, 1]);
        }
        let mut image = Image::new();
        assert_eq!(
            bitmaps.render_into(&tiny_ppem, 0, glyph_c, 40., &mut image),
            ColorBitmapOutcome::Refused
        );
        assert!(image.data.is_empty());

        let system = CosmicTextSystem::new_without_system_fonts("GpuiTestBitmap");
        system.add_fonts(vec![tiny_ppem.into()]).unwrap();
        let tiny_params = RenderGlyphParams {
            font_id: system.font_id(&font("GpuiTestBitmap")).unwrap(),
            glyph_id: TextGlyphId(glyph_c.into()),
            font_size: px(40.),
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        };
        assert!(system.glyph_raster_bounds(&tiny_params).unwrap().is_zero());

        // A broken IHDR claiming 2^20 x 2^20 pixels must be refused instead of falling back to
        // swash's `ColorBitmap` path (which previously panicked with multiplication overflow).
        let huge_ihdr = [0, 16, 0, 0, 0, 16, 0, 0];
        let mut bad_ihdr = FONT.to_vec();
        for index in (0..FONT.len()).filter(|&index| FONT[index..].starts_with(b"IHDR")) {
            bad_ihdr[index + 4..][..huge_ihdr.len()].copy_from_slice(&huge_ihdr);
        }
        let system = CosmicTextSystem::new_without_system_fonts("GpuiTestBitmap");
        system.add_fonts(vec![bad_ihdr.into()]).unwrap();
        let bad_ihdr_params = RenderGlyphParams {
            font_id: system.font_id(&font("GpuiTestBitmap")).unwrap(),
            glyph_id: TextGlyphId(glyph_c.into()),
            font_size: px(40.),
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        };
        assert!(
            system
                .glyph_raster_bounds(&bad_ihdr_params)
                .unwrap()
                .is_zero()
        );

        // An Apple Color Emoji font with `units_per_em = 0` must be refused instead of dividing by
        // zero and producing `top = i32::MIN`.
        let mut apple_zero_upem = APPLE_FONT.to_vec();
        let head = skrifa::FontRef::from_index(APPLE_FONT, 0)
            .unwrap()
            .table_directory
            .table_records()
            .iter()
            .find(|r| r.tag == skrifa::Tag::new(b"head"))
            .unwrap();
        let head_off = head.offset.get() as usize;
        apple_zero_upem[head_off + 18..head_off + 20].copy_from_slice(&0u16.to_be_bytes());
        let apple_glyph = FontRef::from_index(&apple_zero_upem, 0)
            .unwrap()
            .charmap()
            .map('A');
        assert_eq!(
            bitmaps.render_into(&apple_zero_upem, 0, apple_glyph, 32., &mut image),
            ColorBitmapOutcome::Refused
        );
        assert!(image.data.is_empty());

        let apple_system = CosmicTextSystem::new_without_system_fonts("Apple Color Emoji");
        apple_system
            .add_fonts(vec![apple_zero_upem.into()])
            .unwrap();
        let apple_params = RenderGlyphParams {
            font_id: apple_system.font_id(&font("Apple Color Emoji")).unwrap(),
            glyph_id: TextGlyphId(apple_glyph.into()),
            font_size: px(32.),
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        };
        assert!(
            apple_system
                .glyph_raster_bounds(&apple_params)
                .unwrap()
                .is_zero()
        );

        // Helper boundary checks: exact limit fits; one pixel over or invalid origin is rejected.
        assert!(scaled_dimensions_fit(MAX_BITMAP_GLYPH_DIM, 1, 1.));
        assert!(!scaled_dimensions_fit(MAX_BITMAP_GLYPH_DIM + 1, 1, 1.));
        assert!(!scaled_dimensions_fit(1, MAX_BITMAP_GLYPH_DIM + 1, 1.));
        assert!(scaled_dimensions_fit(100, 100, 40.96));
        assert!(!scaled_dimensions_fit(100, 100, 40.97));
        assert!(!scaled_dimensions_fit(100, 100, f32::INFINITY));
        assert!(checked_scale(32., 32.).is_some());
        assert!(checked_scale(32., 0.).is_none());
        assert!(checked_scale(32., f32::NAN).is_none());
        assert!(checked_scale(f32::MAX, f32::MIN_POSITIVE).is_none());
        assert!(checked_placement_origin(0., i32::MIN as f32, 1, 1).is_none());
        assert!(checked_placement_origin(i32::MAX as f32, 0., 1, 1).is_none());
        assert!(checked_placement_origin(f32::NAN, 0., 1, 1).is_none());
        assert!(checked_placement_origin(i32::MAX as f32 - 200., 0., 1024, 1).is_none());
    }

    #[test]
    fn filter_scale_matches_scalar_reference_across_dimensions_and_alpha() {
        fn scale_reference(filter: &Filter, source: &[[u8; 4]], target: &mut [[u8; 4]]) {
            let rows = source.chunks_exact(filter.length);
            let columns = rows.len();
            let count = filter.groups * GROUP;
            target.fill([0; 4]);
            let mut line = Vec::new();
            for (column, row) in rows.enumerate() {
                line.clear();
                line.extend(row.iter().map(Pixel::new));
                let is_visible = |p: &Pixel| p.channels[3] > 0.0;
                let Some(first) = line.iter().position(is_visible) else {
                    continue;
                };
                let last = line.iter().rposition(is_visible).unwrap_or(first);
                let first_span = filter.spans.partition_point(|span| span.end <= first);
                let end_span = filter.spans.partition_point(|span| span.start <= last);
                line.resize(filter.length + count, Pixel::new(&[0; 4]));
                let weights =
                    filter.weights[first_span * filter.groups..].chunks_exact(filter.groups);
                let out_rows = target[first_span * columns..].chunks_exact_mut(columns);
                for ((span, weights), out_row) in filter.spans[first_span..end_span]
                    .iter()
                    .zip(weights)
                    .zip(out_rows)
                {
                    let mut sums = [0.0f32; 4];
                    let (pixels, _) = line[span.start..span.start + count].as_chunks::<GROUP>();
                    for (pixels, weights) in pixels.iter().zip(weights) {
                        for (&Pixel { channels, factors }, &Weight(weight)) in
                            pixels.iter().zip(weights)
                        {
                            for c in 0..4 {
                                sums[c] += channels[c] * weight[c] * factors[c];
                            }
                        }
                    }
                    if sums[3] > 0.0 {
                        let inverse_alpha = 1.0 / sums[3];
                        let factors =
                            [inverse_alpha, inverse_alpha, inverse_alpha, span.normalizer];
                        for (c, byte) in out_row[column].iter_mut().enumerate() {
                            *byte = to_byte(sums[c] * factors[c] * 255.0);
                        }
                    }
                }
            }
        }

        let mut filter = Filter::default();
        let mut scratch = Vec::new();
        // Cover groups == 1 (upscaling), groups > 1 (downscaling), and non-multiple-of-4 columns.
        for &(length, new_length) in &[(4, 9), (16, 40), (33, 7), (136, 15), (128, 160)] {
            filter.fit(length, new_length);
            for &columns in &[1usize, 2, 3, 4, 5, 7, 9, 13] {
                for pattern in 0..4u8 {
                    let mut source = vec![[0u8; 4]; length * columns];
                    for col in 0..columns {
                        for x in 0..length {
                            let seed = (col * 37 + x * 17 + usize::from(pattern) * 53) as u8;
                            source[col * length + x] = match pattern {
                                // Fully opaque rows.
                                0 => [seed, seed.wrapping_mul(3), seed.wrapping_add(91), 255],
                                // All-transparent rows with non-zero RGB payload.
                                1 => [seed, 200, 100, 0],
                                // Mixed opaque, semi-transparent, and transparent edge margins.
                                2 => {
                                    let alpha = if x < length / 4 || x >= length - length / 4 {
                                        0
                                    } else if (col + x) % 3 == 0 {
                                        255
                                    } else {
                                        (seed % 253) + 1
                                    };
                                    [seed, seed.wrapping_add(40), seed.wrapping_mul(5), alpha]
                                }
                                // Alternating fully-opaque and fully-transparent rows in the same 4-row group.
                                _ => {
                                    if col % 2 == 0 {
                                        [seed, 128, 255 - seed, 255]
                                    } else {
                                        [255, 255, 255, 0]
                                    }
                                }
                            };
                        }
                    }
                    let mut actual = vec![[0u8; 4]; new_length * columns];
                    let mut expected = vec![[0u8; 4]; new_length * columns];
                    filter.scale(&mut scratch, &source, Pixel::new, &mut actual);
                    scale_reference(&filter, &source, &mut expected);
                    assert_eq!(
                        actual, expected,
                        "mismatch for length={length} new_length={new_length} columns={columns} pattern={pattern}"
                    );
                }
            }
        }
    }
}
