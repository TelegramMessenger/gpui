//! Glyphs and other sprites that only have a coverage and are drawn in one color.

use std::ops::Range;

use crate::DamageRegion;
#[cfg(test)]
use gpui::ContentMask;
use gpui::{
    Bounds, GlyphCorrection, Hsla, MonochromeSprite, ScaledPixels, SubpixelSprite,
    TransformationMatrix,
};

use crate::{
    Canvas,
    atlas::Tiles,
    blend::{self, Channels, Color},
    cache::Cache,
    renderer::{countable, covered},
    sample::{BLOCK, Columns, PackedTile64, Position, Scaler, Texel, Tile, mix_columns_u8},
};

#[derive(Default)]
struct MonoScaleScratch {
    rows: [Vec<u8>; 2],
    first: Vec<u32>,
    second: Vec<u32>,
    weights: Vec<u16>,
}

/// Draws glyphs, and remembers how to correct them for the latest colors.
pub(crate) struct Glyphs {
    correction: GlyphCorrection,
    inks: Cache<Ink, 5, 128>,
    /// Memory for sprites that don't show their tile as it is.
    coverage: Vec<u8>,
    subpixel_coverage: Vec<u32>,
    mono_scratch: MonoScaleScratch,
    subpixel_row_scratch: [Vec<u32>; 2],
}

enum Ink {
    Monochrome(Box<MonochromeInk>),
    Subpixel(Box<SubpixelInk>),
}

struct MonochromeInk {
    opaque: Option<u32>,
    layers: [[Channels; 2]; 256],
}

struct SubpixelInk {
    channels: [Channels; 4],
    opaque_rgb: Option<u32>,
    weights: [[Channels; 256]; 3],
}

impl Default for Glyphs {
    fn default() -> Self {
        Self {
            correction: GlyphCorrection::from_env(),
            inks: Cache::default(),
            coverage: Vec::new(),
            subpixel_coverage: Vec::new(),
            mono_scratch: MonoScaleScratch::default(),
            subpixel_row_scratch: [Vec::new(), Vec::new()],
        }
    }
}

impl Glyphs {
    #[inline(never)]
    pub(crate) fn draw_monochrome_batch(
        &mut self,
        sprites: &[MonochromeSprite],
        tiles: Tiles<'_>,
        canvas: &mut Canvas<'_>,
        region: DamageRegion,
        hidden: &[DamageRegion],
    ) {
        let mut last_color: Option<[u32; 4]> = None;
        let mut last_slot = 0;
        let stride = canvas.stride();
        let mut buffer = std::mem::take(&mut self.coverage);
        let mut scratch = std::mem::take(&mut self.mono_scratch);
        for sprite in sprites {
            if sprite.color.a.is_nan() || sprite.color.a <= 0.0 {
                continue;
            }
            let transformed = transformed_bounds(&sprite.transformation, sprite.bounds);
            if !bounds_reaches(&transformed, region) {
                continue;
            }
            let area = covered(&transformed, &sprite.content_mask, region);
            if area.is_empty()
                || (!hidden.is_empty() && hidden.iter().any(|cover| cover.intersect(area) == area))
            {
                continue;
            }
            let Some(tile) = tiles.monochrome(&sprite.tile) else {
                continue;
            };
            let placed = if let Some(tile) = place_aligned(
                tile,
                &transformed,
                &sprite.transformation,
                area,
                &mut buffer,
            ) {
                Some(tile)
            } else {
                place_monochrome_area(
                    tile,
                    &sprite.bounds,
                    &transformed,
                    &sprite.transformation,
                    area,
                    &mut buffer,
                    &mut scratch,
                )
            };
            if let Some(tile) = placed {
                let color_bits = color_key(sprite.color);
                let slot = if last_color == Some(color_bits) {
                    last_slot
                } else {
                    let slot = ink_slot(&mut self.inks, sprite.color, false, &self.correction);
                    last_color = Some(color_bits);
                    last_slot = slot;
                    slot
                };
                let ink = self.inks.slot(slot);
                let pixels = canvas.pixels_from(area.left, area.top);
                with_whole_blocks(pixels, stride, &tile, |pixels, stride| {
                    ink.blend_monochrome(pixels, stride, tile);
                });
            }
        }
        self.coverage = buffer;
        self.mono_scratch = scratch;
    }

    #[inline(never)]
    pub(crate) fn draw_subpixel_batch(
        &mut self,
        sprites: &[SubpixelSprite],
        is_bgr: bool,
        tiles: Tiles<'_>,
        canvas: &mut Canvas<'_>,
        region: DamageRegion,
        hidden: &[DamageRegion],
    ) {
        let mut last_color: Option<[u32; 4]> = None;
        let mut last_slot = 0;
        let stride = canvas.stride();
        let mut buffer = std::mem::take(&mut self.subpixel_coverage);
        let mut scratch = std::mem::take(&mut self.subpixel_row_scratch);
        for sprite in sprites {
            if sprite.color.a.is_nan() || sprite.color.a <= 0.0 {
                continue;
            }
            let transformed = transformed_bounds(&sprite.transformation, sprite.bounds);
            if !bounds_reaches(&transformed, region) {
                continue;
            }
            let area = covered(&transformed, &sprite.content_mask, region);
            if area.is_empty()
                || (!hidden.is_empty() && hidden.iter().any(|cover| cover.intersect(area) == area))
            {
                continue;
            }
            let Some(tile) = tiles.subpixel(&sprite.tile) else {
                continue;
            };
            let placed = if let Some(tile) = place_aligned(
                tile,
                &transformed,
                &sprite.transformation,
                area,
                &mut buffer,
            ) {
                Some(tile)
            } else {
                place_area_with_scratch(
                    tile,
                    &sprite.bounds,
                    &transformed,
                    &sprite.transformation,
                    area,
                    &mut buffer,
                    Some(&mut scratch),
                )
            };
            if let Some(tile) = placed {
                let color_bits = color_key(sprite.color);
                let slot = if last_color == Some(color_bits) {
                    last_slot
                } else {
                    let slot = ink_slot(&mut self.inks, sprite.color, true, &self.correction);
                    last_color = Some(color_bits);
                    last_slot = slot;
                    slot
                };
                let ink = self.inks.slot(slot);
                let pixels = canvas.pixels_from(area.left, area.top);
                with_whole_blocks(pixels, stride, &tile, |pixels, stride| {
                    ink.blend_subpixel(pixels, stride, tile, is_bgr);
                });
            }
        }
        self.subpixel_coverage = buffer;
        self.subpixel_row_scratch = scratch;
    }
}

#[inline(always)]
fn color_key(color: Hsla) -> [u32; 4] {
    let Hsla { h, s, l, a } = color;
    [h, s, l, a].map(f32::to_bits)
}

fn ink_slot(
    inks: &mut Cache<Ink, 5, 128>,
    color: Hsla,
    is_subpixel: bool,
    correction: &GlyphCorrection,
) -> usize {
    let [h, s, l, a] = color_key(color);
    inks.get_slot([u32::from(is_subpixel), h, s, l, a], || {
        Ink::new(blend::color(color), is_subpixel, correction)
    })
}

impl Ink {
    fn new(color: Color, is_subpixel: bool, correction: &GlyphCorrection) -> Self {
        let [b, g, r, alpha] = color;
        let brightness = 0.30 * r + 0.59 * g + 0.11 * b;
        let contrast = if is_subpixel {
            correction.subpixel_enhanced_contrast
        } else {
            correction.grayscale_enhanced_contrast
        } * (4.0 * (0.75 - brightness)).clamp(0.0, 1.0);
        let [x, y, z, w] = correction.gamma_ratios;
        let contrast_plus_one = contrast + 1.0;
        let channels = blend::channels(color);
        if is_subpixel {
            let mut blue = [[0u16; 4]; 256];
            let mut green = [[0u16; 4]; 256];
            let mut red = [[0u16; 4]; 256];
            if b == g && g == r {
                let slope = x * b + y;
                let bias = z * b + w;
                for coverage in 0..256 {
                    let cov = coverage as f32 / 255.0;
                    let contrasted = cov * contrast_plus_one / (cov * contrast + 1.0);
                    let gamma = slope * contrasted + bias;
                    let corrected = contrasted + contrasted * (1.0 - contrasted) * gamma;
                    let weight = blend::weight(corrected.clamp(0.0, 1.0) * alpha);
                    blue[coverage][0] = weight;
                    green[coverage][1] = weight;
                    red[coverage][2] = weight;
                }
            } else {
                let (b_slope, b_bias) = (x * b + y, z * b + w);
                let (g_slope, g_bias) = (x * g + y, z * g + w);
                let (r_slope, r_bias) = (x * r + y, z * r + w);
                for coverage in 0..256 {
                    let cov = coverage as f32 / 255.0;
                    let contrasted = cov * contrast_plus_one / (cov * contrast + 1.0);
                    let curve = contrasted * (1.0 - contrasted);
                    let b_corrected = contrasted + curve * (b_slope * contrasted + b_bias);
                    let g_corrected = contrasted + curve * (g_slope * contrasted + g_bias);
                    let r_corrected = contrasted + curve * (r_slope * contrasted + r_bias);
                    blue[coverage][0] = blend::weight(b_corrected.clamp(0.0, 1.0) * alpha);
                    green[coverage][1] = blend::weight(g_corrected.clamp(0.0, 1.0) * alpha);
                    red[coverage][2] = blend::weight(r_corrected.clamp(0.0, 1.0) * alpha);
                }
            }
            let opaque_rgb = (blue[255][0] == blend::FULL
                && green[255][1] == blend::FULL
                && red[255][2] == blend::FULL)
                .then(|| {
                    u32::from_le_bytes([
                        blend::mix(channels[0], blend::FULL, 0),
                        blend::mix(channels[1], blend::FULL, 0),
                        blend::mix(channels[2], blend::FULL, 0),
                        0,
                    ])
                });
            Self::Subpixel(Box::new(SubpixelInk {
                channels: [channels; 4],
                opaque_rgb,
                weights: [blue, green, red],
            }))
        } else {
            let slope = x * brightness + y;
            let bias = z * brightness + w;
            let weights: [u16; 256] = std::array::from_fn(|coverage| {
                let cov = coverage as f32 / 255.0;
                let contrasted = cov * contrast_plus_one / (cov * contrast + 1.0);
                let gamma = slope * contrasted + bias;
                let corrected = contrasted + contrasted * (1.0 - contrasted) * gamma;
                blend::weight(corrected.clamp(0.0, 1.0) * alpha)
            });
            let opaque = (weights[255] == blend::FULL).then(|| {
                u32::from_le_bytes(channels.map(|channel| blend::mix(channel, blend::FULL, 0)))
            });
            let layers = std::array::from_fn(|coverage| {
                let (src, keep) = blend::Layer::weighted(channels, weights[coverage]).parts();
                [src, keep]
            });
            Self::Monochrome(Box::new(MonochromeInk { opaque, layers }))
        }
    }

    #[inline(never)]
    fn blend_monochrome(&self, pixels: &mut [u32], stride: usize, tile: Tile<'_, u8>) {
        let Self::Monochrome(ink) = self else {
            return;
        };
        let layers = &ink.layers;
        if let Some(opaque) = ink.opaque {
            for_each_block(pixels, stride, tile, |pixels, coverage| {
                if *coverage == [0; BLOCK] {
                    return;
                }
                if *coverage == [u8::MAX; BLOCK] {
                    *pixels = [opaque; BLOCK];
                    return;
                }
                let [c0, c1, c2, c3] = coverage.map(usize::from);
                let e0 = &layers[c0];
                let e1 = &layers[c1];
                let e2 = &layers[c2];
                let e3 = &layers[c3];
                let src = [
                    [e0[0][0], e0[0][1], e0[0][2], e0[0][3]],
                    [e1[0][0], e1[0][1], e1[0][2], e1[0][3]],
                    [e2[0][0], e2[0][1], e2[0][2], e2[0][3]],
                    [e3[0][0], e3[0][1], e3[0][2], e3[0][3]],
                ];
                let keep = [
                    [e0[1][0], e0[1][1], e0[1][2], e0[1][3]],
                    [e1[1][0], e1[1][1], e1[1][2], e1[1][3]],
                    [e2[1][0], e2[1][1], e2[1][2], e2[1][3]],
                    [e3[1][0], e3[1][1], e3[1][2], e3[1][3]],
                ];
                blend::blend_four_layers(pixels, &src, &keep);
            });
        } else {
            for_each_block(pixels, stride, tile, |pixels, coverage| {
                if *coverage == [0; BLOCK] {
                    return;
                }
                let [c0, c1, c2, c3] = coverage.map(usize::from);
                let e0 = &layers[c0];
                let e1 = &layers[c1];
                let e2 = &layers[c2];
                let e3 = &layers[c3];
                let src = [
                    [e0[0][0], e0[0][1], e0[0][2], e0[0][3]],
                    [e1[0][0], e1[0][1], e1[0][2], e1[0][3]],
                    [e2[0][0], e2[0][1], e2[0][2], e2[0][3]],
                    [e3[0][0], e3[0][1], e3[0][2], e3[0][3]],
                ];
                let keep = [
                    [e0[1][0], e0[1][1], e0[1][2], e0[1][3]],
                    [e1[1][0], e1[1][1], e1[1][2], e1[1][3]],
                    [e2[1][0], e2[1][1], e2[1][2], e2[1][3]],
                    [e3[1][0], e3[1][1], e3[1][2], e3[1][3]],
                ];
                blend::blend_four_layers(pixels, &src, &keep);
            });
        }
    }

    #[inline(never)]
    fn blend_subpixel(&self, pixels: &mut [u32], stride: usize, tile: Tile<'_, u32>, is_bgr: bool) {
        let Self::Subpixel(ink) = self else {
            return;
        };
        let [blue, green, red] = &ink.weights;
        let [first, last] = if is_bgr { [red, blue] } else { [blue, red] };
        let channels = ink.channels;
        if let Some(rgb) = ink.opaque_rgb {
            for_each_block(pixels, stride, tile, |pixels, coverage| {
                let [a, b, c, d] = *coverage;
                if (a | b | c | d) & 0x00ff_ffff == 0 {
                    return;
                }
                if (a & 0x00ff_ffff) == 0x00ff_ffff && (b & c & d) & 0x00ff_ffff == 0x00ff_ffff {
                    for pixel in pixels.iter_mut() {
                        *pixel = (*pixel & 0xff00_0000) | rgb;
                    }
                    return;
                }
                let weights = coverage.map(|coverage| {
                    let [one, two, three, _] = coverage.to_le_bytes().map(usize::from);
                    let [one, two, three] = [first[one], green[two], last[three]];
                    std::array::from_fn(|channel| one[channel] | two[channel] | three[channel])
                });
                blend::blend_looked_up(pixels, &channels, &weights);
            });
        } else {
            let full = [std::array::from_fn(|channel| {
                first[255][channel] | green[255][channel] | last[255][channel]
            }); BLOCK];
            for_each_block(pixels, stride, tile, |pixels, coverage| {
                let [a, b, c, d] = *coverage;
                if (a | b | c | d) & 0x00ff_ffff == 0 {
                    return;
                }
                if (a & 0x00ff_ffff) == 0x00ff_ffff && (b & c & d) & 0x00ff_ffff == 0x00ff_ffff {
                    blend::blend_looked_up(pixels, &channels, &full);
                    return;
                }
                let weights = coverage.map(|coverage| {
                    let [one, two, three, _] = coverage.to_le_bytes().map(usize::from);
                    let [one, two, three] = [first[one], green[two], last[three]];
                    std::array::from_fn(|channel| one[channel] | two[channel] | three[channel])
                });
                blend::blend_looked_up(pixels, &channels, &weights);
            });
        }
    }
}

/// Calls `blend` for every block of a tile and the pixels under it. The tile starts at the first
/// of `pixels`, whose rows are `stride` apart.
#[inline(always)]
fn for_each_block<T: Texel>(
    mut pixels: &mut [u32],
    stride: usize,
    tile: Tile<'_, T>,
    mut blend: impl FnMut(&mut [u32; BLOCK], &[T; BLOCK]),
) {
    debug_assert!(tile.is_padded);
    let width = tile.width.next_multiple_of(BLOCK);
    let mut texels = tile.texels;
    for _ in 0..tile.height {
        let blocks = texels[..width].as_chunks().0;
        for (dst, src) in pixels[..width].as_chunks_mut().0.iter_mut().zip(blocks) {
            blend(dst, src);
        }
        texels = texels.get(tile.stride..).unwrap_or_default();
        pixels = pixels.get_mut(stride..).unwrap_or_default();
    }
}

/// Calls `blend` with pixels that go on long enough for a tile in whole blocks, with a row stride
/// of at least one block-aligned tile width. Near the bottom-right corner of the canvas (or on a
/// canvas narrower than one block), that takes a temporary copy.
fn with_whole_blocks<T>(
    pixels: &mut [u32],
    stride: usize,
    tile: &Tile<'_, T>,
    blend: impl FnOnce(&mut [u32], usize),
) {
    let width = tile.width.next_multiple_of(BLOCK);
    let length = (tile.height - 1) * stride + width;
    if stride >= width && length <= pixels.len() {
        return blend(pixels, stride);
    }
    if stride >= width {
        let mut copy = pixels.to_vec();
        copy.resize(length, 0);
        blend(&mut copy, stride);
        pixels.copy_from_slice(&copy[..pixels.len()]);
        return;
    }
    let mut copy = vec![0; tile.height * width];
    for row in 0..tile.height {
        let src_start = row * stride;
        let available = pixels.len().saturating_sub(src_start).min(tile.width);
        copy[row * width..row * width + available]
            .copy_from_slice(&pixels[src_start..src_start + available]);
    }
    blend(&mut copy, width);
    for row in 0..tile.height {
        let dst_start = row * stride;
        let available = pixels.len().saturating_sub(dst_start).min(tile.width);
        pixels[dst_start..dst_start + available]
            .copy_from_slice(&copy[row * width..row * width + available]);
    }
}

/// Transforms `bounds` by `transformation`, bypassing matrix math for the common unit transform.
#[inline(always)]
pub(crate) fn transformed_bounds(
    transformation: &TransformationMatrix,
    bounds: Bounds<ScaledPixels>,
) -> Bounds<ScaledPixels> {
    let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
    let [x, y] = transformation.translation;
    // All six at once, which takes less than a comparison and a jump for each.
    const ONE: u32 = 1.0f32.to_bits();
    let differs = (xx.to_bits() ^ ONE) | (yy.to_bits() ^ ONE);
    if differs | xy.to_bits() | yx.to_bits() | x.to_bits() | y.to_bits() == 0 {
        bounds
    } else {
        transformation.transform_bounds(bounds)
    }
}

/// Whether transformed `bounds` can cover a pixel of `region`.
#[inline(always)]
fn bounds_reaches(bounds: &Bounds<ScaledPixels>, region: DamageRegion) -> bool {
    let Bounds { origin, size } = *bounds;
    let [left, top] = [origin.x.as_f32(), origin.y.as_f32()];
    left <= region.right as f32
        && top <= region.bottom as f32
        && left + size.width.as_f32() >= region.left as f32
        && top + size.height.as_f32() >= region.top as f32
}

/// Finds out which pixels a sprite covers, and makes a tile with their coverage.
#[cfg(test)]
fn place<'a, T: Texel>(
    tile: Tile<'a, T>,
    bounds: &Bounds<ScaledPixels>,
    mask: &ContentMask<ScaledPixels>,
    transformation: &TransformationMatrix,
    region: DamageRegion,
    buffer: &'a mut Vec<T>,
) -> Option<(DamageRegion, Tile<'a, T>)> {
    let transformed = transformed_bounds(transformation, *bounds);
    let area = covered(&transformed, mask, region);
    if area.is_empty() {
        return None;
    }
    let placed = place_area(tile, bounds, &transformed, transformation, area, buffer)?;
    Some((area, placed))
}

/// Makes a tile covering the non-empty `area` for a sprite with already-transformed bounds.
#[cfg(test)]
fn place_area<'a, T: Texel>(
    tile: Tile<'a, T>,
    bounds: &Bounds<ScaledPixels>,
    transformed: &Bounds<ScaledPixels>,
    transformation: &TransformationMatrix,
    area: DamageRegion,
    buffer: &'a mut Vec<T>,
) -> Option<Tile<'a, T>> {
    place_area_with_scratch(
        tile,
        bounds,
        transformed,
        transformation,
        area,
        buffer,
        None,
    )
}

#[inline(always)]
fn place_aligned<'a, T: Texel>(
    tile: Tile<'a, T>,
    transformed: &Bounds<ScaledPixels>,
    transformation: &TransformationMatrix,
    area: DamageRegion,
    buffer: &'a mut Vec<T>,
) -> Option<Tile<'a, T>> {
    let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
    if xy != 0.0 || yx != 0.0 || xx <= 0.0 || yy <= 0.0 {
        return None;
    }
    let origin = transformed.origin.map(|position| position.as_f32());
    let size = transformed.size.map(|length| length.as_f32());
    let is_whole = |position: f32| position as i32 as f32 == position;
    if !is_whole(origin.x)
        || !is_whole(origin.y)
        || size.width != tile.width as f32
        || size.height != tile.height as f32
    {
        return None;
    }
    let origin_x = origin.x as i32;
    let origin_y = origin.y as i32;
    let col_start = usize::try_from(area.left.checked_sub(origin_x)?).ok()?;
    let col_end = usize::try_from(area.right.checked_sub(origin_x)?).ok()?;
    let row_start = usize::try_from(area.top.checked_sub(origin_y)?).ok()?;
    let row_end = usize::try_from(area.bottom.checked_sub(origin_y)?).ok()?;
    if col_end > tile.width || row_end > tile.height {
        return None;
    }
    Some(tile.part(col_start..col_end, row_start..row_end, buffer))
}

fn place_monochrome_area<'a>(
    tile: Tile<'a, u8>,
    bounds: &Bounds<ScaledPixels>,
    transformed: &Bounds<ScaledPixels>,
    transformation: &TransformationMatrix,
    area: DamageRegion,
    buffer: &'a mut Vec<u8>,
    scratch: &mut MonoScaleScratch,
) -> Option<Tile<'a, u8>> {
    let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
    if !xx.is_finite() || !xy.is_finite() || !yx.is_finite() || !yy.is_finite() {
        return None;
    }
    if xy != 0.0 || yx != 0.0 {
        return rotate(tile, bounds, transformation, area, buffer);
    }
    let finite_transformed = if transformed.size.width.as_f32().is_finite()
        && transformed.size.height.as_f32().is_finite()
    {
        *transformed
    } else {
        countable(transformed)
    };
    let origin = finite_transformed.origin.map(|position| position.as_f32());
    let size = finite_transformed.size.map(|length| length.as_f32());
    if !origin.x.is_finite()
        || !origin.y.is_finite()
        || !size.width.is_finite()
        || !size.height.is_finite()
        || size.width <= 0.0
        || size.height <= 0.0
    {
        return None;
    }
    let columns = area.left..area.right;
    let rows = area.top..area.bottom;
    let is_whole = |position: f32| position as i32 as f32 == position;
    let shrinks_by = |factor: usize| {
        xx > 0.0
            && yy > 0.0
            && is_whole(origin.x)
            && is_whole(origin.y)
            && size.width * factor as f32 == tile.width as f32
            && size.height * factor as f32 == tile.height as f32
    };
    let checked_from = |start: f32, range: &Range<i32>, limit: usize| -> Option<Range<usize>> {
        let origin = start as i32;
        let begin = usize::try_from(range.start.checked_sub(origin)?).ok()?;
        let end = usize::try_from(range.end.checked_sub(origin)?).ok()?;
        (end <= limit).then_some(begin..end)
    };
    if shrinks_by(1)
        && let Some(cols) = checked_from(origin.x, &columns, tile.width)
        && let Some(rows) = checked_from(origin.y, &rows, tile.height)
    {
        return Some(tile.part(cols, rows, buffer));
    }
    if shrinks_by(2)
        && let Some(cols) = checked_from(origin.x, &columns, tile.width / 2)
        && let Some(rows) = checked_from(origin.y, &rows, tile.height / 2)
    {
        return Some(Tile::build_overwrite(
            buffer,
            cols.len(),
            rows.len(),
            |y, row| {
                tile.halve_row(cols.clone(), rows.start + y, row);
            },
        ));
    }
    let along = |scale: f32, start: f32, length: f32| {
        if scale < 0.0 {
            (start + length, -length)
        } else {
            (start, length)
        }
    };
    let (left, width) = along(xx, origin.x, size.width);
    let (top, height) = along(yy, origin.y, size.height);
    let (across, down) = (columns.len(), rows.len());
    if let Some(start) = consecutive_texels(columns.clone(), left, width, tile.width) {
        let scaled = Tile::build_overwrite(buffer, across, down, |offset, row| {
            let pixel = area.top + offset as i32;
            let y = Position::new((pixel as f32 + 0.5 - top) / height, tile.height);
            let part = |index: u32| &tile.row(index as usize)[start..start + across];
            if y.weight == 0 || y.first == y.second {
                row.copy_from_slice(part(y.first));
            } else {
                u8::mix_rows(row, part(y.first), part(y.second), y.weight);
            }
        });
        return Some(scaled);
    }
    if let Some(uniform) = UniformColumns::new(columns.clone(), left, width, tile.width) {
        return Some(place_uniform_columns(
            tile,
            &uniform,
            area,
            top,
            height,
            buffer,
            &mut scratch.rows,
        ));
    }
    scratch.first.clear();
    scratch.second.clear();
    scratch.weights.clear();
    let mut max_index = 0usize;
    for pos in Position::along(columns, left, width, tile.width) {
        max_index = max_index.max(pos.first as usize).max(pos.second as usize);
        scratch.first.push(pos.first);
        scratch.second.push(pos.second);
        scratch.weights.push(pos.weight);
    }
    let first = &scratch.first;
    let second = &scratch.second;
    let weights = &scratch.weights;
    if let Some(start) = consecutive_texels(rows.clone(), top, height, tile.height) {
        let scaled = Tile::build_overwrite(buffer, across, down, |y, row| {
            mix_columns_u8(row, tile.row(start + y), first, second, weights, max_index);
        });
        return Some(scaled);
    }
    let [above, below] = &mut scratch.rows;
    if above.len() < across {
        above.resize(across, 0);
    }
    if below.len() < across {
        below.resize(across, 0);
    }
    let (slice, stride) = Tile::prepare_overwrite(buffer, across, down);
    if stride > 0 {
        let mut cached = [None::<u32>; 2];
        let mut rows_iter = Position::along(rows, top, height, tile.height);
        for out_full in slice.chunks_exact_mut(stride) {
            let row = &mut out_full[..across];
            let y = rows_iter.next().unwrap_or_default();
            if y.weight == 0 || y.first == y.second {
                if cached[0] == Some(y.first) {
                    row.copy_from_slice(&above[..across]);
                } else if cached[1] == Some(y.first) {
                    std::mem::swap(above, below);
                    cached.swap(0, 1);
                    row.copy_from_slice(&above[..across]);
                } else if cached[0].is_some_and(|n| y.first > n + 1) {
                    mix_columns_u8(
                        row,
                        tile.row(y.first as usize),
                        first,
                        second,
                        weights,
                        max_index,
                    );
                } else {
                    cached[0] = Some(y.first);
                    mix_columns_u8(
                        &mut above[..across],
                        tile.row(y.first as usize),
                        first,
                        second,
                        weights,
                        max_index,
                    );
                    row.copy_from_slice(&above[..across]);
                }
            } else {
                if cached[1] == Some(y.first) {
                    std::mem::swap(above, below);
                    cached.swap(0, 1);
                }
                if cached[0] != Some(y.first) {
                    cached[0] = Some(y.first);
                    mix_columns_u8(
                        &mut above[..across],
                        tile.row(y.first as usize),
                        first,
                        second,
                        weights,
                        max_index,
                    );
                }
                if cached[1] != Some(y.second) {
                    cached[1] = Some(y.second);
                    mix_columns_u8(
                        &mut below[..across],
                        tile.row(y.second as usize),
                        first,
                        second,
                        weights,
                        max_index,
                    );
                }
                u8::mix_rows(row, &above[..across], &below[..across], y.weight);
            }
            if stride > across {
                out_full[across..].fill(0);
            }
        }
    }
    Some(Tile {
        texels: slice,
        stride,
        width: across,
        height: down,
        is_padded: true,
    })
}

fn place_uniform_columns<'a, T: Texel>(
    tile: Tile<'_, T>,
    uniform: &UniformColumns,
    area: DamageRegion,
    top: f32,
    height: f32,
    buffer: &'a mut Vec<T>,
    scratch: &mut [Vec<T>; 2],
) -> Tile<'a, T> {
    let rows = area.top..area.bottom;
    let across = (area.left..area.right).len();
    let down = rows.len();
    let [above, below] = scratch;
    if above.len() < across {
        above.resize(across, T::default());
    }
    if below.len() < across {
        below.resize(across, T::default());
    }
    let (slice, stride) = Tile::prepare_overwrite(buffer, across, down);
    if stride == 0 || down == 0 {
        return Tile {
            texels: slice,
            stride,
            width: across,
            height: down,
            is_padded: true,
        };
    }
    if let Some(uniform_y) = UniformColumns::new(rows.clone(), top, height, tile.height) {
        let mut out_rows = slice.chunks_exact_mut(stride);
        let first_out = out_rows.next().unwrap();
        let y0 = uniform_y.first;
        let mut cur_src;
        if y0.weight == 0 || y0.first == y0.second {
            uniform.mix_row(&mut above[..across], tile.row(y0.first as usize));
            cur_src = y0.first;
            first_out[..across].copy_from_slice(&above[..across]);
        } else {
            uniform.mix_row(&mut above[..across], tile.row(y0.first as usize));
            uniform.mix_row(&mut below[..across], tile.row(y0.second as usize));
            cur_src = y0.second;
            T::mix_rows(
                &mut first_out[..across],
                &above[..across],
                &below[..across],
                y0.weight,
            );
            std::mem::swap(above, below);
        }
        if stride > across {
            first_out[across..].fill(T::default());
        }

        let mid_count = down - 2;
        if mid_count > 0 {
            let mid_weight = uniform_y.middle.weight;
            let mut src0 = uniform_y.middle.first;
            if cur_src != src0 {
                uniform.mix_row(&mut above[..across], tile.row(src0 as usize));
            }
            for out_full in out_rows.by_ref().take(mid_count) {
                let src1 = src0 + 1;
                uniform.mix_row(&mut below[..across], tile.row(src1 as usize));
                T::mix_rows(
                    &mut out_full[..across],
                    &above[..across],
                    &below[..across],
                    mid_weight,
                );
                if stride > across {
                    out_full[across..].fill(T::default());
                }
                std::mem::swap(above, below);
                src0 = src1;
            }
            cur_src = src0;
        }

        if let Some(last_out) = out_rows.next() {
            let yl = uniform_y.last;
            if yl.weight == 0 || yl.first == yl.second {
                if cur_src == yl.first {
                    last_out[..across].copy_from_slice(&above[..across]);
                } else {
                    uniform.mix_row(&mut last_out[..across], tile.row(yl.first as usize));
                }
            } else {
                if cur_src != yl.first {
                    uniform.mix_row(&mut above[..across], tile.row(yl.first as usize));
                }
                uniform.mix_row(&mut below[..across], tile.row(yl.second as usize));
                T::mix_rows(
                    &mut last_out[..across],
                    &above[..across],
                    &below[..across],
                    yl.weight,
                );
            }
            if stride > across {
                last_out[across..].fill(T::default());
            }
        }
        return Tile {
            texels: slice,
            stride,
            width: across,
            height: down,
            is_padded: true,
        };
    }

    let mut cached = [None::<u32>; 2];
    let mut rows_iter = Position::along(rows, top, height, tile.height);
    for out_full in slice.chunks_exact_mut(stride) {
        let row = &mut out_full[..across];
        let y = rows_iter.next().unwrap_or_default();
        if y.weight == 0 || y.first == y.second {
            if cached[0] == Some(y.first) {
                row.copy_from_slice(&above[..across]);
            } else if cached[1] == Some(y.first) {
                row.copy_from_slice(&below[..across]);
            } else {
                uniform.mix_row(row, tile.row(y.first as usize));
            }
        } else {
            if cached[1] == Some(y.first) {
                std::mem::swap(above, below);
                cached.swap(0, 1);
            }
            if cached[0] != Some(y.first) {
                cached[0] = Some(y.first);
                uniform.mix_row(&mut above[..across], tile.row(y.first as usize));
            }
            if cached[1] != Some(y.second) {
                cached[1] = Some(y.second);
                uniform.mix_row(&mut below[..across], tile.row(y.second as usize));
            }
            T::mix_rows(row, &above[..across], &below[..across], y.weight);
        }
        if stride > across {
            out_full[across..].fill(T::default());
        }
    }
    Tile {
        texels: slice,
        stride,
        width: across,
        height: down,
        is_padded: true,
    }
}

fn place_area_with_scratch<'a, T: Texel>(
    tile: Tile<'a, T>,
    bounds: &Bounds<ScaledPixels>,
    transformed: &Bounds<ScaledPixels>,
    transformation: &TransformationMatrix,
    area: DamageRegion,
    buffer: &'a mut Vec<T>,
    scratch: Option<&mut [Vec<T>; 2]>,
) -> Option<Tile<'a, T>> {
    let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
    if !xx.is_finite() || !xy.is_finite() || !yx.is_finite() || !yy.is_finite() {
        return None;
    }
    if xy != 0.0 || yx != 0.0 {
        return rotate(tile, bounds, transformation, area, buffer);
    }
    let finite_transformed = if transformed.size.width.as_f32().is_finite()
        && transformed.size.height.as_f32().is_finite()
    {
        *transformed
    } else {
        countable(transformed)
    };
    let origin = finite_transformed.origin.map(|position| position.as_f32());
    let size = finite_transformed.size.map(|length| length.as_f32());
    if !origin.x.is_finite()
        || !origin.y.is_finite()
        || !size.width.is_finite()
        || !size.height.is_finite()
        || size.width <= 0.0
        || size.height <= 0.0
    {
        return None;
    }
    let columns = area.left..area.right;
    let rows = area.top..area.bottom;
    let is_whole = |position: f32| position as i32 as f32 == position;
    let shrinks_by = |factor: usize| {
        xx > 0.0
            && yy > 0.0
            && is_whole(origin.x)
            && is_whole(origin.y)
            && size.width * factor as f32 == tile.width as f32
            && size.height * factor as f32 == tile.height as f32
    };
    let checked_from = |start: f32, range: &Range<i32>, limit: usize| -> Option<Range<usize>> {
        let origin = start as i32;
        let begin = usize::try_from(range.start.checked_sub(origin)?).ok()?;
        let end = usize::try_from(range.end.checked_sub(origin)?).ok()?;
        (end <= limit).then_some(begin..end)
    };
    if shrinks_by(1)
        && let Some(cols) = checked_from(origin.x, &columns, tile.width)
        && let Some(rows) = checked_from(origin.y, &rows, tile.height)
    {
        return Some(tile.part(cols, rows, buffer));
    }
    if shrinks_by(2)
        && let Some(cols) = checked_from(origin.x, &columns, tile.width / 2)
        && let Some(rows) = checked_from(origin.y, &rows, tile.height / 2)
    {
        return Some(Tile::build_overwrite(
            buffer,
            cols.len(),
            rows.len(),
            |y, row| {
                tile.halve_row(cols.clone(), rows.start + y, row);
            },
        ));
    }
    let along = |scale: f32, start: f32, length: f32| {
        if scale < 0.0 {
            (start + length, -length)
        } else {
            (start, length)
        }
    };
    let (left, width) = along(xx, origin.x, size.width);
    let (top, height) = along(yy, origin.y, size.height);
    let (across, down) = (columns.len(), rows.len());
    if let Some(start) = consecutive_texels(columns.clone(), left, width, tile.width) {
        let scaled = Tile::build_overwrite(buffer, across, down, |offset, row| {
            let pixel = area.top + offset as i32;
            let y = Position::new((pixel as f32 + 0.5 - top) / height, tile.height);
            let part = |index: u32| &tile.row(index as usize)[start..start + across];
            if y.weight == 0 || y.first == y.second {
                row.copy_from_slice(part(y.first));
            } else {
                T::mix_rows(row, part(y.first), part(y.second), y.weight);
            }
        });
        return Some(scaled);
    }
    if let Some(uniform) = UniformColumns::new(columns.clone(), left, width, tile.width) {
        let mut local = [Vec::new(), Vec::new()];
        let scratch = scratch.unwrap_or(&mut local);
        return Some(place_uniform_columns(
            tile, &uniform, area, top, height, buffer, scratch,
        ));
    }
    if let Some(start) = consecutive_texels(rows.clone(), top, height, tile.height) {
        let columns = Columns::new(
            Position::along(columns, left, width, tile.width),
            tile.width,
        );
        let scaled = Tile::build_overwrite(buffer, across, down, |y, row| {
            T::mix_columns(row, tile.row(start + y), &columns);
        });
        return Some(scaled);
    }
    let columns = Position::along(columns, left, width, tile.width);
    let mut scaler = Scaler::new(columns, tile.width);
    let mut rows = Position::along(rows, top, height, tile.height);
    let scaled = Tile::build_overwrite(buffer, across, down, |_, row| {
        scaler.sample_row(&tile, rows.next().unwrap_or_default(), row);
    });
    Some(scaled)
}

/// A horizontally shifted glyph with uniform sampling weights except at the edges.
struct UniformColumns {
    first: Position,
    middle: Position,
    last: Position,
    first_in_middle: bool,
    last_in_middle: bool,
}

impl UniformColumns {
    fn new(pixels: Range<i32>, origin: f32, length: f32, texels: usize) -> Option<Self> {
        let count = pixels.len();
        if count < 3 || length != texels as f32 {
            return None;
        }
        let mut positions = Position::along(pixels, origin, length, texels);
        let first = positions.next()?;
        let middle = positions.next()?;
        if middle.second != middle.first + 1 {
            return None;
        }
        let mut previous = middle;
        for position in positions.by_ref().take(count - 3) {
            if position.first != previous.first + 1
                || position.second != position.first + 1
                || position.weight != middle.weight
            {
                return None;
            }
            previous = position;
        }
        let last = positions.next()?;
        let first_in_middle = first.first + 1 == middle.first
            && first.second == middle.first
            && first.weight == middle.weight;
        let last_in_middle = last.first == previous.first + 1
            && last.second == last.first + 1
            && last.weight == middle.weight;
        Some(Self {
            first,
            middle,
            last,
            first_in_middle,
            last_in_middle,
        })
    }

    #[inline(always)]
    fn mix_row<T: Texel>(&self, row: &mut [T], texels: &[T]) {
        let mix = |position: Position| {
            texels[position.first as usize].mix(texels[position.second as usize], position.weight)
        };
        let last = row.len() - 1;
        let (dst_start, src_start) = if self.first_in_middle {
            (0, self.first.first as usize)
        } else {
            row[0] = mix(self.first);
            (1, self.middle.first as usize)
        };
        let dst_end = if self.last_in_middle {
            row.len()
        } else {
            row[last] = mix(self.last);
            last
        };
        T::mix_rows(
            &mut row[dst_start..dst_end],
            &texels[src_start..],
            &texels[src_start + 1..],
            self.middle.weight,
        );
    }
}

fn consecutive_texels(
    pixels: Range<i32>,
    origin: f32,
    length: f32,
    texels: usize,
) -> Option<usize> {
    if length != texels as f32 || origin.fract() != 0.0 {
        return None;
    }
    let start = usize::try_from(pixels.start.checked_sub(origin as i32)?).ok()?;
    Position::along(pixels, origin, length, texels)
        .enumerate()
        .all(|(i, p)| p.weight == 0 && p.first as usize == start + i)
        .then_some(start)
}

#[inline(always)]
fn is_exact_pow2(value: f32) -> bool {
    let bits = value.to_bits();
    let exp = (bits >> 23) & 0xff;
    exp > 0 && exp < 254 && (bits & 0x007f_ffff) == 0
}

#[derive(Clone, Copy)]
struct RotateAffine {
    xx: f32,
    xy: f32,
    yx: f32,
    yy: f32,
    translate_x: f32,
    translate_y: f32,
    determinant: f32,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
}

#[inline(never)]
fn rotate_rows_packed_pow2<T: Texel>(
    packed: &PackedTile64<T>,
    corners: &[[i64; 2]; 4],
    area: DamageRegion,
    affine: RotateAffine,
    slice: &mut [T],
    stride: usize,
) {
    let inv_w = 1.0 / affine.width;
    let inv_h = 1.0 / affine.height;
    let det_is_one = affine.determinant == 1.0;

    for (row_idx, row_full) in slice.chunks_exact_mut(stride).enumerate() {
        let y = area.top + row_idx as i32;
        let columns = columns_inside(corners, y);
        let (start, end) = (columns.start.max(area.left), columns.end.min(area.right));
        if start >= end {
            continue;
        }
        let from_top = y as f32 + 0.5 - affine.translate_y;
        let xy_from_top = affine.xy * from_top;
        let xx_from_top = affine.xx * from_top;
        let texels = &mut row_full[(start - area.left) as usize..(end - area.left) as usize];
        if det_is_one {
            packed.sample_across(texels, |index| {
                let from_left = (start + index as i32) as f32 + 0.5 - affine.translate_x;
                let across = affine.yy * from_left - xy_from_top;
                let down = xx_from_top - affine.yx * from_left;
                [(across - affine.left) * inv_w, (down - affine.top) * inv_h]
            });
        } else {
            packed.sample_across(texels, |index| {
                let from_left = (start + index as i32) as f32 + 0.5 - affine.translate_x;
                let across = (affine.yy * from_left - xy_from_top) / affine.determinant;
                let down = (xx_from_top - affine.yx * from_left) / affine.determinant;
                [(across - affine.left) * inv_w, (down - affine.top) * inv_h]
            });
        }
    }
}

#[inline(never)]
fn rotate_rows_packed_general<T: Texel>(
    packed: &PackedTile64<T>,
    corners: &[[i64; 2]; 4],
    area: DamageRegion,
    affine: RotateAffine,
    slice: &mut [T],
    stride: usize,
) {
    for (row_idx, row_full) in slice.chunks_exact_mut(stride).enumerate() {
        let y = area.top + row_idx as i32;
        let columns = columns_inside(corners, y);
        let (start, end) = (columns.start.max(area.left), columns.end.min(area.right));
        if start >= end {
            continue;
        }
        let from_top = y as f32 + 0.5 - affine.translate_y;
        let xy_from_top = affine.xy * from_top;
        let xx_from_top = affine.xx * from_top;
        let texels = &mut row_full[(start - area.left) as usize..(end - area.left) as usize];
        packed.sample_across(texels, |index| {
            let from_left = (start + index as i32) as f32 + 0.5 - affine.translate_x;
            let across = (affine.yy * from_left - xy_from_top) / affine.determinant;
            let down = (xx_from_top - affine.yx * from_left) / affine.determinant;
            [
                (across - affine.left) / affine.width,
                (down - affine.top) / affine.height,
            ]
        });
    }
}

#[inline(never)]
fn rotate_rows_general<T: Texel>(
    tile: Tile<'_, T>,
    corners: &[[i64; 2]; 4],
    area: DamageRegion,
    affine: RotateAffine,
    slice: &mut [T],
    stride: usize,
) {
    for (row_idx, row_full) in slice.chunks_exact_mut(stride).enumerate() {
        let y = area.top + row_idx as i32;
        let columns = columns_inside(corners, y);
        let (start, end) = (columns.start.max(area.left), columns.end.min(area.right));
        if start >= end {
            continue;
        }
        let from_top = y as f32 + 0.5 - affine.translate_y;
        let xy_from_top = affine.xy * from_top;
        let xx_from_top = affine.xx * from_top;
        let texels = &mut row_full[(start - area.left) as usize..(end - area.left) as usize];
        tile.sample_across(texels, |index| {
            let from_left = (start + index as i32) as f32 + 0.5 - affine.translate_x;
            let across = (affine.yy * from_left - xy_from_top) / affine.determinant;
            let down = (xx_from_top - affine.yx * from_left) / affine.determinant;
            [
                (across - affine.left) / affine.width,
                (down - affine.top) / affine.height,
            ]
        });
    }
}

fn rotate<'a, T: Texel>(
    tile: Tile<'_, T>,
    bounds: &Bounds<ScaledPixels>,
    transformation: &TransformationMatrix,
    area: DamageRegion,
    buffer: &'a mut Vec<T>,
) -> Option<Tile<'a, T>> {
    let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
    let [translate_x, translate_y] = transformation.translation;
    let determinant = xx * yy - xy * yx;
    if determinant == 0.0
        || !determinant.is_finite()
        || !translate_x.is_finite()
        || !translate_y.is_finite()
    {
        return None;
    }
    let [left, top] = [bounds.origin.x, bounds.origin.y].map(|position| position.as_f32());
    let [width, height] = [bounds.size.width, bounds.size.height].map(|length| length.as_f32());
    if !left.is_finite()
        || !top.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
    {
        return None;
    }
    let mut corners = [[0i64; 2]; 4];
    for (slot, (x, y)) in corners.iter_mut().zip([
        (left, top),
        (left + width, top),
        (left + width, top + height),
        (left, top + height),
    ]) {
        let px = (xx * x + xy * y + translate_x) * 256.0;
        let py = (yx * x + yy * y + translate_y) * 256.0;
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        // Graphics hardware also rounds corners to 1/256 of a pixel.
        *slot = [px, py].map(|position| (position.round() as i64).clamp(-FARTHEST, FARTHEST));
    }
    let columns = (area.right - area.left) as usize;
    let rows = (area.bottom - area.top) as usize;
    let stride = columns.next_multiple_of(BLOCK);
    buffer.clear();
    buffer.resize(stride * rows, T::default());
    if stride > 0 && rows > 0 {
        let affine = RotateAffine {
            xx,
            xy,
            yx,
            yy,
            translate_x,
            translate_y,
            determinant,
            left,
            top,
            width,
            height,
        };
        if let Some(packed) = PackedTile64::new(&tile) {
            if is_exact_pow2(width) && is_exact_pow2(height) {
                rotate_rows_packed_pow2(&packed, &corners, area, affine, buffer, stride);
            } else {
                rotate_rows_packed_general(&packed, &corners, area, affine, buffer, stride);
            }
        } else {
            rotate_rows_general(tile, &corners, area, affine, buffer, stride);
        }
    }
    Some(Tile {
        texels: buffer,
        stride,
        width: columns,
        height: rows,
        is_padded: true,
    })
}

/// Corners of rotated sprites are brought this near, in 1/256 of a pixel, so that products of two
/// distances fit into 64 bits.
const FARTHEST: i64 = 1 << 30;

/// The pixels of row `y` whose centers are inside a convex shape. Its corners are given in 1/256
/// of a pixel. A center on the left or upper edge is inside, one on the others isn't.
fn columns_inside(corners: &[[i64; 2]; 4], y: i32) -> Range<i32> {
    let center = i64::from(y) * 256 + 128;
    let (mut start, mut end) = (i32::MAX, i32::MIN);
    for (index, from) in corners.iter().enumerate() {
        let to = corners[(index + 1) % corners.len()];
        let (upper, lower) = if from[1] < to[1] {
            (*from, to)
        } else {
            (to, *from)
        };
        if !(upper[1]..lower[1]).contains(&center) {
            continue;
        }
        // The first pixel whose center isn't to the left of where the edge crosses the row.
        let height = lower[1] - upper[1];
        let crossing = upper[0] * height + (lower[0] - upper[0]) * (center - upper[1]);
        let column = -(128 * height - crossing).div_euclid(256 * height);
        let column = column.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        start = start.min(column);
        end = end.max(column);
    }
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    #[test]
    fn horizontally_shifted_columns_match_independent_samples() {
        let mut compared = 0;
        for width in (1usize..=128).chain([255, 256, 257, 511, 512, 1920, 3840]) {
            let mono: Vec<u8> = (0..width).map(|x| ((x * 37 + x / 7) % 256) as u8).collect();
            let subpixel: Vec<u32> = (0..width)
                .map(|x| (x as u32).wrapping_mul(0x2916_fa83))
                .collect();
            for offset in [
                -1.25f32, -0.5, -0.125, 0.0, 0.125, 0.33, 0.5, 0.875, 1.75, 65536.25,
            ] {
                let origin = offset.floor() as i32;
                let length = width as f32;
                for clip in [0, width / 3, width.saturating_sub(3)] {
                    for end_clip in [0, width / 4] {
                        let range = origin + clip as i32..origin + (width - end_clip) as i32;
                        let Some(columns) =
                            UniformColumns::new(range.clone(), offset, length, width)
                        else {
                            continue;
                        };
                        compared += range.len();
                        let positions = Position::along(range.clone(), offset, length, width);
                        let expected_mono: Vec<_> = positions
                            .map(|p| mono[p.first as usize].mix(mono[p.second as usize], p.weight))
                            .collect();
                        let positions = Position::along(range.clone(), offset, length, width);
                        let expected_subpixel: Vec<_> = positions
                            .map(|p| {
                                subpixel[p.first as usize]
                                    .mix(subpixel[p.second as usize], p.weight)
                            })
                            .collect();
                        let mut output_mono = vec![0; range.len()];
                        let mut output_subpixel = vec![0; range.len()];
                        columns.mix_row(&mut output_mono, &mono);
                        columns.mix_row(&mut output_subpixel, &subpixel);
                        assert_eq!(output_mono, expected_mono, "{width}, {offset}, {range:?}");
                        assert_eq!(
                            output_subpixel, expected_subpixel,
                            "{width}, {offset}, {range:?}"
                        );
                    }
                }
            }
        }
        assert!(compared > 100_000);
        assert!(UniformColumns::new(0..10, 0.25, 10.0, 10).is_some());
        assert!(UniformColumns::new(0..10, 0.25, 12.5, 10).is_none());
        assert!(UniformColumns::new(0..10, 10.25, -10.0, 10).is_none());
        assert!(UniformColumns::new(0..2, 0.25, 10.0, 10).is_none());
        assert!(UniformColumns::new(33_554_432..33_554_440, 33_554_432.0, 8.0, 8).is_none());
    }

    #[test]
    fn scrolling_clipped_glyphs_matches_sampling_both_axes() {
        assert_eq!(consecutive_texels(4..9, 2., 8., 8), Some(2));
        assert_eq!(consecutive_texels(0..11, 0., 11., 11), None);
        for side in [8, 11, 24] {
            let mut source = Vec::new();
            let tile = Tile::build(&mut source, side, side, |y, row| {
                for (x, pixel) in row.iter_mut().enumerate() {
                    *pixel = ((x * 53 + y * 137) % 256) as u8;
                }
            });
            let length = side as f32;
            for (left, top, width, height) in [
                (-1., 0.25, length, length),
                (0.25, -1., length, length),
                (0., -0.75, length, length * 1.5),
                (-0.75, 0., length * 1.5, length),
            ] {
                let bounds = Bounds {
                    origin: point(ScaledPixels(left), ScaledPixels(top)),
                    size: size(ScaledPixels(width), ScaledPixels(height)),
                };
                let region = DamageRegion {
                    left: 1,
                    top: 1,
                    right: side as i32 - 1,
                    bottom: side as i32 - 1,
                };
                let mut buffer = Vec::new();
                let (area, result) = place(
                    tile,
                    &bounds,
                    &ContentMask { bounds },
                    &TransformationMatrix::unit(),
                    region,
                    &mut buffer,
                )
                .expect("glyph intersects the clip");
                assert_eq!(area, region);
                let rows = Position::along(area.top..area.bottom, top, height, side);
                for (i, y) in rows.enumerate() {
                    let columns = Position::along(area.left..area.right, left, width, side);
                    for (j, x) in columns.enumerate() {
                        assert_eq!(result.row(i)[j], tile.sample(x, y));
                    }
                }
            }
        }
    }

    const COLORS: [Color; 4] = [
        [0.0, 0.0, 0.0, 1.0],
        [1.0, 1.0, 1.0, 1.0],
        [0.13, 0.47, 0.89, 1.0],
        [0.9, 0.3, 0.2, 0.55],
    ];

    #[test]
    fn a_rotated_tile_is_sampled_where_each_pixel_comes_from() -> anyhow::Result<()> {
        use anyhow::Context as _;
        let (width, height) = (24, 17);
        let texels = (0..width * height)
            .map(|index| (index * 37 % 251 + 1) as u8)
            .collect::<Vec<_>>();
        let tile = Tile {
            texels: &texels,
            stride: width,
            width,
            height,
            is_padded: false,
        };
        let bounds = Bounds {
            origin: point(ScaledPixels(20.25), ScaledPixels(30.5)),
            size: size(ScaledPixels(36.0), ScaledPixels(29.0)),
        };
        let area = DamageRegion {
            left: 9,
            top: 22,
            right: 57,
            bottom: 68,
        };
        let mut buffer = Vec::new();
        for step in 0..60 {
            let center = bounds.center();
            let transformation = TransformationMatrix::unit()
                .translate(center)
                .rotate(gpui::Radians(step as f32 * 0.21))
                .translate(point(-center.x, -center.y));
            let rotated = rotate(tile, &bounds, &transformation, area, &mut buffer);
            let rotated = rotated.context("the matrix can be inverted")?;
            let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
            let [translate_x, translate_y] = transformation.translation;
            let determinant = xx * yy - xy * yx;
            let mut inside = 0;
            for y in area.top..area.bottom {
                for x in area.left..area.right {
                    let from_left = x as f32 + 0.5 - translate_x;
                    let from_top = y as f32 + 0.5 - translate_y;
                    let across = (yy * from_left - xy * from_top) / determinant;
                    let down = (xx * from_top - yx * from_left) / determinant;
                    let across = (across - bounds.origin.x.0) / bounds.size.width.0;
                    let down = (down - bounds.origin.y.0) / bounds.size.height.0;
                    let shown = rotated.row((y - area.top) as usize)[(x - area.left) as usize];
                    // Every texel of this tile covers something, so what is zero is outside.
                    let is_near = |fraction: f32| (-0.01..1.01).contains(&fraction);
                    if shown == 0 {
                        let is_far = |fraction: f32| !(0.01..0.99).contains(&fraction);
                        assert!(is_far(across) || is_far(down), "step {step}: {x}, {y}");
                        continue;
                    }
                    assert!(is_near(across) && is_near(down), "step {step}: {x}, {y}");
                    let expected =
                        tile.sample(Position::new(across, width), Position::new(down, height));
                    assert_eq!(shown, expected, "step {step}: {x}, {y}");
                    inside += 1;
                }
            }
            assert!(inside > 900, "step {step}: only {inside} pixels");
        }
        Ok(())
    }

    fn weights(ink: &Ink, channel: usize) -> [u16; 256] {
        match ink {
            Ink::Monochrome(ink) => ink.layers.map(|[_, keep]| blend::FULL - keep[channel]),
            Ink::Subpixel(ink) => ink.weights[channel % 3].map(|weights| weights[channel]),
        }
    }

    #[test]
    fn a_table_of_a_subpixel_only_has_weights_in_its_channel() {
        for color in COLORS {
            let ink = Ink::new(color, true, &GlyphCorrection::from_env());
            let Ink::Subpixel(ink) = ink else {
                panic!("expected subpixel ink");
            };
            for (subpixel, table) in ink.weights.iter().enumerate() {
                assert!(table[1..].iter().all(|weights| weights[subpixel] > 0));
                for channel in (0..4).filter(|channel| *channel != subpixel) {
                    assert!(table.iter().all(|weights| weights[channel] == 0));
                }
            }
        }
    }

    #[test]
    fn a_glyph_blends_each_channel_by_its_own_coverage() {
        let noise = |index: usize| (index as u32 + 1).wrapping_mul(0x9e37_79b9);
        let (stride, height) = (16, 5);
        let below = std::array::from_fn::<_, 80, _>(|index| noise(index).rotate_left(11));
        for (color, width) in COLORS.into_iter().zip([1, 4, 7, 13]) {
            let channels = blend::channels(color);
            for is_bgr in [false, true] {
                let ink = Ink::new(color, true, &GlyphCorrection::from_env());
                let mut texels = Vec::new();
                let tile = Tile::build(&mut texels, width, height, |y, row| {
                    for (x, texel) in row.iter_mut().enumerate() {
                        // Some blocks are empty, and the upper byte says nothing.
                        *texel = if y == 2 { 0 } else { noise(y * width + x) };
                    }
                });
                let mut pixels = below;
                ink.blend_subpixel(&mut pixels, stride, tile, is_bgr);
                for (index, (after, before)) in pixels.into_iter().zip(below).enumerate() {
                    let (x, y) = (index % stride, index / stride);
                    let coverage = if x < width { tile.row(y)[x] } else { 0 };
                    let mut expected = before.to_le_bytes();
                    let coverage = coverage.to_le_bytes();
                    for channel in 0..3 {
                        let subpixel = if is_bgr { 2 - channel } else { channel };
                        let weight = weights(&ink, channel)[usize::from(coverage[subpixel])];
                        let byte = &mut expected[channel];
                        *byte = blend::mix(channels[channel], weight, *byte);
                    }
                    let bytes = after.to_le_bytes();
                    assert_eq!(bytes[..3], expected[..3], "pixel {x}, {y} of {width}");
                    assert_eq!(bytes[3], before.to_le_bytes()[3], "pixel {x}, {y}");
                }
            }
        }
    }

    #[test]
    fn glyph_batches_handle_color_changes_hidden_covers_and_narrow_canvas() {
        use crate::CpuAtlas;
        use gpui::{
            AtlasKey, DevicePixels, FontId, GlyphId, PlatformAtlas as _, RenderGlyphParams,
        };
        use std::borrow::Cow;

        let atlas = CpuAtlas::default();
        let mono_tile = atlas
            .get_or_insert_with(
                AtlasKey::Glyph(RenderGlyphParams {
                    font_id: FontId(1),
                    glyph_id: GlyphId(1),
                    font_size: gpui::px(14.0),
                    subpixel_variant: gpui::Point::default(),
                    scale_factor: 1.0,
                    is_emoji: false,
                    subpixel_rendering: false,
                    dilation: 0,
                }),
                &mut || {
                    Ok(Some((
                        size(DevicePixels(6), DevicePixels(6)),
                        Cow::Owned(
                            (0..36u8)
                                .map(|i| i.wrapping_mul(7).wrapping_add(15))
                                .collect(),
                        ),
                    )))
                },
            )
            .unwrap()
            .unwrap();

        let region = DamageRegion {
            left: 0,
            top: 0,
            right: 40,
            bottom: 20,
        };
        let mask = ContentMask {
            bounds: Bounds::new(
                point(ScaledPixels(0.0), ScaledPixels(0.0)),
                size(ScaledPixels(40.0), ScaledPixels(20.0)),
            ),
        };
        let color_a: Hsla = gpui::rgba(0xe0e8_f0ff).into();
        let color_b: Hsla = gpui::rgba(0x6ab2_f2ff).into();
        let transparent: Hsla = gpui::rgba(0xffff_ff00).into();
        let sprites = vec![
            MonochromeSprite {
                order: 0,
                animation: Default::default(),
                tile: mono_tile,
                bounds: Bounds::new(
                    point(ScaledPixels(2.0), ScaledPixels(2.0)),
                    size(ScaledPixels(6.0), ScaledPixels(6.0)),
                ),
                content_mask: mask,
                color: color_a,
                transformation: TransformationMatrix::unit(),
            },
            MonochromeSprite {
                order: 1,
                animation: Default::default(),
                tile: mono_tile,
                bounds: Bounds::new(
                    point(ScaledPixels(12.0), ScaledPixels(2.0)),
                    size(ScaledPixels(6.0), ScaledPixels(6.0)),
                ),
                content_mask: mask,
                color: color_a,
                transformation: TransformationMatrix::unit(),
            },
            MonochromeSprite {
                order: 2,
                animation: Default::default(),
                tile: mono_tile,
                bounds: Bounds::new(
                    point(ScaledPixels(20.0), ScaledPixels(2.5)),
                    size(ScaledPixels(6.0), ScaledPixels(6.0)),
                ),
                content_mask: mask,
                color: color_b,
                transformation: TransformationMatrix::unit(),
            },
            MonochromeSprite {
                order: 3,
                animation: Default::default(),
                tile: mono_tile,
                bounds: Bounds::new(
                    point(ScaledPixels(28.0), ScaledPixels(2.0)),
                    size(ScaledPixels(6.0), ScaledPixels(6.0)),
                ),
                content_mask: mask,
                color: transparent,
                transformation: TransformationMatrix::unit(),
            },
        ];

        // Batch rendering matches single-sprite rendering bit-for-bit across color changes.
        let mut batched = vec![0xff10_2030u32; 40 * 20];
        let mut single = batched.clone();
        atlas.with_tiles(40 * 20, |tiles| {
            let mut glyphs = Glyphs::default();
            glyphs.draw_monochrome_batch(
                &sprites,
                tiles,
                &mut Canvas::new(&mut batched, 40, 20),
                region,
                &[],
            );
            let mut glyphs_single = Glyphs::default();
            for sprite in &sprites {
                glyphs_single.draw_monochrome_batch(
                    std::slice::from_ref(sprite),
                    tiles,
                    &mut Canvas::new(&mut single, 40, 20),
                    region,
                    &[],
                );
            }
        });
        assert_eq!(batched, single);

        // Hidden cover skips completely covered glyph while keeping partially covered ones intact.
        let hidden_cover = DamageRegion {
            left: 10,
            top: 0,
            right: 22,
            bottom: 12,
        };
        let mut culled = vec![0xff10_2030u32; 40 * 20];
        atlas.with_tiles(40 * 20, |tiles| {
            let mut glyphs = Glyphs::default();
            glyphs.draw_monochrome_batch(
                &sprites,
                tiles,
                &mut Canvas::new(&mut culled, 40, 20),
                region,
                &[hidden_cover],
            );
        });
        // Glyph 0 (2..8) is visible and identical to unculled.
        for y in 2..8 {
            for x in 2..8 {
                assert_eq!(culled[y * 40 + x], batched[y * 40 + x]);
            }
        }
        // Glyph 1 (12..18) lies completely inside `hidden_cover` and was skipped.
        for y in 2..8 {
            for x in 12..18 {
                assert_eq!(culled[y * 40 + x], 0xff10_2030u32);
            }
        }
        // Glyph 2 (20..26) only partially overlaps `hidden_cover` and is still drawn.
        for y in 2..8 {
            for x in 22..26 {
                assert_eq!(culled[y * 40 + x], batched[y * 40 + x]);
            }
        }

        // Narrow canvas (width 2 < BLOCK = 4) renders safely without panicking and matches cropped
        // wide canvas bit-for-bit.
        let mut narrow = vec![0xff10_2030u32; 2 * 10];
        let narrow_region = DamageRegion {
            left: 0,
            top: 0,
            right: 2,
            bottom: 10,
        };
        let narrow_sprite = MonochromeSprite {
            bounds: Bounds::new(
                point(ScaledPixels(0.0), ScaledPixels(1.0)),
                size(ScaledPixels(6.0), ScaledPixels(6.0)),
            ),
            content_mask: ContentMask {
                bounds: Bounds::new(
                    point(ScaledPixels(0.0), ScaledPixels(0.0)),
                    size(ScaledPixels(2.0), ScaledPixels(10.0)),
                ),
            },
            ..sprites[0]
        };
        let mut wide = vec![0xff10_2030u32; 16 * 10];
        atlas.with_tiles(16 * 10, |tiles| {
            let mut glyphs = Glyphs::default();
            glyphs.draw_monochrome_batch(
                std::slice::from_ref(&narrow_sprite),
                tiles,
                &mut Canvas::new(&mut narrow, 2, 10),
                narrow_region,
                &[],
            );
            glyphs.draw_monochrome_batch(
                std::slice::from_ref(&narrow_sprite),
                tiles,
                &mut Canvas::new(&mut wide, 16, 10),
                narrow_region,
                &[],
            );
        });
        for y in 0..10 {
            assert_eq!(&narrow[y * 2..y * 2 + 2], &wide[y * 16..y * 16 + 2]);
        }

        // Unit vs non-unit `transformed_bounds` matches `TransformationMatrix::transform_bounds`.
        let sample_bounds = sprites[0].bounds;
        assert_eq!(
            transformed_bounds(&TransformationMatrix::unit(), sample_bounds),
            TransformationMatrix::unit().transform_bounds(sample_bounds)
        );
        let shifted =
            TransformationMatrix::unit().translate(point(ScaledPixels(3.5), ScaledPixels(-1.25)));
        assert_eq!(
            transformed_bounds(&shifted, sample_bounds),
            shifted.transform_bounds(sample_bounds)
        );
    }

    #[test]
    fn shifted_2d_uniform_columns_and_opaque_mono_blocks_match_reference() {
        let correction = GlyphCorrection::from_env();
        let below: Vec<u32> = (0..64 * 40)
            .map(|i| 0xff00_0000 | ((i as u32).wrapping_mul(0x27d4_eb2d) & 0x00ff_ffff))
            .collect();

        // Heights 22 and 28 exercise 1-ULP vertical weights alongside fractional x and y shifts.
        for (w, h) in [(14usize, 22usize), (11, 28), (18, 16)] {
            let mut src_buf = Vec::new();
            let tile = Tile::build(&mut src_buf, w, h, |y, row| {
                for (x, texel) in row.iter_mut().enumerate() {
                    *texel = if x >= 2 && x <= 7 && y >= 2 && y + 2 < h {
                        255
                    } else if x == 1 || y == 1 {
                        ((x * 37 + y * 19) & 0xff) as u8
                    } else {
                        0
                    };
                }
            });
            let mut scratch = [Vec::new(), Vec::new()];
            for (ox, oy) in [(3.35f32, 4.0f32), (3.65, 4.4), (0.0, 2.0)] {
                let bounds = Bounds::new(
                    point(ScaledPixels(ox), ScaledPixels(oy)),
                    size(ScaledPixels(w as f32), ScaledPixels(h as f32)),
                );
                let region = DamageRegion {
                    left: 0,
                    top: 0,
                    right: 64,
                    bottom: 40,
                };
                let area = covered(&bounds, &ContentMask { bounds }, region);
                let mut fast_buf = Vec::new();
                let fast = place_area_with_scratch(
                    tile,
                    &bounds,
                    &bounds,
                    &TransformationMatrix::unit(),
                    area,
                    &mut fast_buf,
                    Some(&mut scratch),
                )
                .unwrap();

                let cols = Position::along(area.left..area.right, ox, w as f32, w);
                let mut scaler = Scaler::new(cols, w);
                let mut rows = Position::along(area.top..area.bottom, oy, h as f32, h);
                let mut ref_buf = Vec::new();
                let expected = Tile::build(&mut ref_buf, fast.width, fast.height, |_, row| {
                    scaler.sample_row(&tile, rows.next().unwrap_or_default(), row);
                });
                for y in 0..fast.height {
                    assert_eq!(
                        fast.row(y),
                        expected.row(y),
                        "tile {w}x{h} at ({ox}, {oy}) row {y}"
                    );
                }

                for color in COLORS {
                    let ink = Ink::new(color, false, &correction);
                    let mut got = below.clone();
                    let pixels = &mut got[area.top as usize * 64 + area.left as usize..];
                    with_whole_blocks(pixels, 64, &fast, |pixels, stride| {
                        ink.blend_monochrome(pixels, stride, fast);
                    });
                    let mut want = below.clone();
                    let channels = blend::channels(color);
                    let table = weights(&ink, 0);
                    for y in 0..fast.height {
                        for x in 0..fast.width {
                            let cov = fast.row(y)[x];
                            if cov == 0 {
                                continue;
                            }
                            let idx = (area.top as usize + y) * 64 + area.left as usize + x;
                            let mut bytes = want[idx].to_le_bytes();
                            let w = table[usize::from(cov)];
                            for c in 0..4 {
                                bytes[c] = blend::mix(channels[c], w, bytes[c]);
                            }
                            want[idx] = u32::from_le_bytes(bytes);
                        }
                    }
                    assert_eq!(got, want, "mono blend {w}x{h} ({ox},{oy}) {color:?}");
                }
            }
        }
    }

    #[test]
    fn shifted_subpixel_uniform_columns_match_scaler_reference() {
        let mut scratch = [Vec::new(), Vec::new()];
        for (w, h) in [(5usize, 7usize), (16, 20), (23, 19)] {
            let mut src_buf = Vec::new();
            let tile = Tile::build(&mut src_buf, w, h, |y, row: &mut [u32]| {
                for (x, texel) in row.iter_mut().enumerate() {
                    let b = ((x * 29 + y * 13 + 7) & 0xff) as u8;
                    let g = ((x * 17 + y * 41 + 3) & 0xff) as u8;
                    let r = ((x * 53 + y * 11 + 19) & 0xff) as u8;
                    let a = if x == 0 || y == 0 { 0 } else { 255 };
                    *texel = u32::from_le_bytes([b, g, r, a]);
                }
            });
            for (ox, oy) in [
                (0.0f32, 0.0f32),
                (3.25, 4.0),
                (3.65, 4.37),
                (-1.25, 2.75),
                (5.5, -0.5),
            ] {
                let bounds = Bounds::new(
                    point(ScaledPixels(ox), ScaledPixels(oy)),
                    size(ScaledPixels(w as f32), ScaledPixels(h as f32)),
                );
                let region = DamageRegion {
                    left: 0,
                    top: 0,
                    right: 48,
                    bottom: 40,
                };
                let area = covered(&bounds, &ContentMask { bounds }, region);
                let mut aligned_buf = Vec::new();
                let aligned = place_aligned(
                    tile,
                    &bounds,
                    &TransformationMatrix::unit(),
                    area,
                    &mut aligned_buf,
                );
                let mut fast_buf = Vec::new();
                let fast = place_area_with_scratch(
                    tile,
                    &bounds,
                    &bounds,
                    &TransformationMatrix::unit(),
                    area,
                    &mut fast_buf,
                    Some(&mut scratch),
                )
                .unwrap();
                if ox == 0.0 && oy == 0.0 {
                    let aligned = aligned.expect("aligned tile should hit place_aligned");
                    for y in 0..fast.height {
                        assert_eq!(aligned.row(y), tile.row(y));
                        assert_eq!(fast.row(y), tile.row(y));
                    }
                    continue;
                }
                assert!(aligned.is_none());

                let cols = Position::along(area.left..area.right, ox, w as f32, w);
                let mut scaler = Scaler::new(cols, w);
                let mut rows = Position::along(area.top..area.bottom, oy, h as f32, h);
                let mut ref_buf = Vec::new();
                let expected = Tile::build(&mut ref_buf, fast.width, fast.height, |_, row| {
                    scaler.sample_row(&tile, rows.next().unwrap_or_default(), row);
                });
                for y in 0..fast.height {
                    assert_eq!(
                        fast.row(y),
                        expected.row(y),
                        "subpixel {w}x{h} at ({ox}, {oy}) row {y}"
                    );
                }
            }
        }
    }

    #[test]
    fn huge_rotated_or_non_finite_glyphs_do_not_overflow_or_panic() {
        let mut src_buf = Vec::new();
        let tile = Tile::build(&mut src_buf, 4, 4, |_, row: &mut [u8]| row.fill(200));
        let area = DamageRegion {
            left: 0,
            top: 0,
            right: 8,
            bottom: 8,
        };
        let mut out_buf = Vec::new();

        // Huge rotated coordinates previously overflowed i64 inside `columns_inside`.
        let rot = TransformationMatrix {
            rotation_scale: [[0.7, -0.7], [0.7, 0.7]],
            translation: [0.0, 0.0],
        };
        let huge = Bounds::new(
            point(ScaledPixels(-1e8), ScaledPixels(-1e8)),
            size(ScaledPixels(2e8), ScaledPixels(2e8)),
        );
        let placed = place_area(tile, &huge, &huge, &rot, area, &mut out_buf);
        assert!(placed.is_some());

        // Extreme or non-finite origins/sizes/transforms must never underflow or panic.
        let extreme_aligned = Bounds::new(
            point(ScaledPixels(i32::MIN as f32), ScaledPixels(0.0)),
            size(ScaledPixels(4.0), ScaledPixels(4.0)),
        );
        assert!(
            place_aligned(
                tile,
                &extreme_aligned,
                &TransformationMatrix::unit(),
                area,
                &mut out_buf,
            )
            .is_none()
        );
        for bad in [
            Bounds::new(
                point(ScaledPixels(f32::NAN), ScaledPixels(0.0)),
                size(ScaledPixels(4.0), ScaledPixels(4.0)),
            ),
            Bounds::new(
                point(ScaledPixels(0.0), ScaledPixels(0.0)),
                size(ScaledPixels(f32::INFINITY), ScaledPixels(f32::INFINITY)),
            ),
            Bounds::new(
                point(ScaledPixels(0.0), ScaledPixels(0.0)),
                size(ScaledPixels(0.0), ScaledPixels(4.0)),
            ),
        ] {
            let _ = place_area(
                tile,
                &bad,
                &bad,
                &TransformationMatrix::unit(),
                area,
                &mut out_buf,
            );
            let _ = place_area(tile, &bad, &bad, &rot, area, &mut out_buf);
        }
        let non_finite_transform = TransformationMatrix {
            rotation_scale: [[f32::INFINITY, 0.0], [0.0, 1.0]],
            translation: [f32::NAN, 0.0],
        };
        let normal = Bounds::new(
            point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size(ScaledPixels(4.0), ScaledPixels(4.0)),
        );
        assert!(
            place_area(
                tile,
                &normal,
                &normal,
                &non_finite_transform,
                area,
                &mut out_buf
            )
            .is_none()
        );
    }

    #[test]
    fn monochrome_packed_lut_and_scaled_area_match_reference() {
        let correction = GlyphCorrection::from_env();
        for color in [
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
            [0.2, 0.55, 0.9, 0.63],
            [1.0, 1.0, 1.0, 1.0],
        ] {
            let ink = Ink::new(color, false, &correction);
            let ch = blend::channels(color);
            for width in [1usize, 3, 4, 7, 16, 17, 33, 64] {
                let height = 4;
                let stride = width + 5;
                let below: Vec<u32> = (0..stride * height)
                    .map(|i| (i as u32).wrapping_mul(0x9e37_79b9))
                    .collect();
                let mut cov_buf = Vec::new();
                let tile = Tile::build(&mut cov_buf, width, height, |y, row| {
                    for (x, slot) in row.iter_mut().enumerate() {
                        *slot = match (y, x % 4) {
                            (0, _) => 0,
                            (1, _) => 255,
                            _ => ((y * 73 + x * 19 + 1) & 0xff) as u8,
                        };
                    }
                });
                let mut got = below.clone();
                ink.blend_monochrome(&mut got, stride, tile);
                let mut expected = below;
                for y in 0..height {
                    for x in 0..width {
                        let cov = tile.row(y)[x];
                        let w = weights(&ink, 0)[usize::from(cov)];
                        let px = &mut expected[y * stride + x];
                        let mut bytes = px.to_le_bytes();
                        for (b, &c) in bytes.iter_mut().zip(&ch) {
                            *b = blend::mix(c, w, *b);
                        }
                        *px = u32::from_le_bytes(bytes);
                    }
                }
                assert_eq!(got, expected, "color={color:?} width={width}");
            }
        }

        let mut scratch = MonoScaleScratch::default();
        let mut buffer = Vec::new();
        for (src_w, src_h, dst_w, dst_h, ox, oy) in [
            (18usize, 22usize, 27.0f32, 31.0f32, 1.3f32, 2.7f32),
            (10, 12, 10.0, 12.0, 0.25, 0.6),
            (40, 28, 19.5, 13.25, -0.4, 1.1),
            (9, 11, 9.0, 15.0, 2.0, 0.35),
            (11, 9, 17.0, 9.0, 0.45, 3.0),
        ] {
            let src: Vec<u8> = (0..src_w * src_h)
                .map(|i| ((i * 53 + 11) & 0xff) as u8)
                .collect();
            let tile = Tile {
                texels: &src,
                stride: src_w,
                width: src_w,
                height: src_h,
                is_padded: false,
            };
            let bounds = Bounds::new(
                point(ScaledPixels(ox), ScaledPixels(oy)),
                size(ScaledPixels(dst_w), ScaledPixels(dst_h)),
            );
            let area = DamageRegion {
                left: 0,
                top: 0,
                right: dst_w.ceil() as i32 + 2,
                bottom: dst_h.ceil() as i32 + 2,
            };
            let placed = place_monochrome_area(
                tile,
                &bounds,
                &bounds,
                &TransformationMatrix::unit(),
                area,
                &mut buffer,
                &mut scratch,
            )
            .expect("valid placement");
            for (dy, y) in Position::along(area.top..area.bottom, oy, dst_h, src_h).enumerate() {
                for (dx, x) in Position::along(area.left..area.right, ox, dst_w, src_w).enumerate()
                {
                    assert_eq!(
                        placed.row(dy)[dx],
                        tile.sample(x, y),
                        "{src_w}x{src_h}->{dst_w}x{dst_h} at ({dx},{dy})"
                    );
                }
            }
        }
    }

    #[test]
    fn rotate_pow2_and_non_pow2_packed_and_unpacked_match_tile_sample() {
        assert!(!is_exact_pow2(0.0));
        assert!(!is_exact_pow2(-0.0));
        assert!(!is_exact_pow2(f32::NAN));
        assert!(!is_exact_pow2(f32::INFINITY));
        assert!(!is_exact_pow2(f32::from_bits(1)));
        assert!(!is_exact_pow2(f32::from_bits(254 << 23)));
        assert!(is_exact_pow2(f32::MIN_POSITIVE));
        assert!(is_exact_pow2(0.5));
        assert!(is_exact_pow2(1.0));
        assert!(is_exact_pow2(32.0));
        assert!(is_exact_pow2(64.0));
        assert!(!is_exact_pow2(3.0));
        assert!(!is_exact_pow2(32.5));

        let cases = [
            (24usize, 24usize, 32.0f32, 32.0f32),
            (24, 19, 30.0, 25.0),
            (66, 65, 64.0, 64.0),
        ];
        let mut buffer = Vec::new();
        for (width, height, bw, bh) in cases {
            let texels: Vec<u8> = (0..width * height)
                .map(|i| ((i * 37 % 251) + 1) as u8)
                .collect();
            let tile = Tile {
                texels: &texels,
                stride: width,
                width,
                height,
                is_padded: false,
            };
            let bounds = Bounds::new(
                point(ScaledPixels(12.25), ScaledPixels(10.5)),
                size(ScaledPixels(bw), ScaledPixels(bh)),
            );
            let area = DamageRegion {
                left: 0,
                top: 0,
                right: 90,
                bottom: 90,
            };
            let center = bounds.center();
            for (angle, scale) in [(0.37f32, 1.0f32), (1.15, 1.25)] {
                let transformation = TransformationMatrix::unit()
                    .translate(center)
                    .rotate(gpui::Radians(angle))
                    .scale(size(scale, scale))
                    .translate(point(-center.x, -center.y));
                let rotated =
                    rotate(tile, &bounds, &transformation, area, &mut buffer).expect("invertible");
                let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
                let [tx, ty] = transformation.translation;
                let det = xx * yy - xy * yx;
                for y in area.top..area.bottom {
                    for x in area.left..area.right {
                        let shown = rotated.row((y - area.top) as usize)[(x - area.left) as usize];
                        let fl = x as f32 + 0.5 - tx;
                        let ft = y as f32 + 0.5 - ty;
                        let across = ((yy * fl - xy * ft) / det - bounds.origin.x.0) / bw;
                        let down = ((xx * ft - yx * fl) / det - bounds.origin.y.0) / bh;
                        let inside = |fraction| (0.01..0.99).contains(&fraction);
                        if shown == 0 {
                            assert!(!inside(across) || !inside(down), "missing pixel ({x},{y})");
                            continue;
                        }
                        let expected =
                            tile.sample(Position::new(across, width), Position::new(down, height));
                        assert_eq!(
                            shown, expected,
                            "case {width}x{height} ({bw}x{bh}) angle={angle} scale={scale} at ({x},{y})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ink_monochrome_and_subpixel_match_reference_exhaustively() {
        let correction = GlyphCorrection::from_env();
        assert!(std::mem::size_of::<Ink>() <= 16);

        let reference_weight =
            |color: Color, is_subpixel: bool, channel_brightness: f32, cov: u8| {
                let [b, g, r, alpha] = color;
                let brightness = 0.30 * r + 0.59 * g + 0.11 * b;
                let contrast = if is_subpixel {
                    correction.subpixel_enhanced_contrast
                } else {
                    correction.grayscale_enhanced_contrast
                } * (4.0 * (0.75 - brightness)).clamp(0.0, 1.0);
                let [x, y, z, w] = correction.gamma_ratios;
                let coverage = f32::from(cov) / 255.0;
                let contrasted = coverage * (contrast + 1.0) / (coverage * contrast + 1.0);
                let gamma =
                    (x * channel_brightness + y) * contrasted + (z * channel_brightness + w);
                let corrected = contrasted + contrasted * (1.0 - contrasted) * gamma;
                blend::weight(corrected.clamp(0.0, 1.0) * alpha)
            };

        let rgb_samples: [[f32; 3]; 5] = [
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [0.5, 0.5, 0.5],
            [0.13, 0.47, 0.89],
            [0.91, 0.27, 0.19],
        ];
        let alphas = [0.0f32, 0.25, 0.5, 0.75, 1.0];
        let dst_seed: Vec<u32> = (0..256u32)
            .map(|i| {
                let b = i as u8;
                u32::from_le_bytes([
                    b,
                    b.wrapping_mul(7).wrapping_add(13),
                    !b,
                    b.wrapping_mul(11).wrapping_add(37),
                ])
            })
            .collect();

        for [b, g, r] in rgb_samples {
            for alpha in alphas {
                let color = [b, g, r, alpha];
                let ch = blend::channels(color);
                let brightness = 0.30 * r + 0.59 * g + 0.11 * b;

                let mono_ink = Ink::new(color, false, &correction);
                let mut mono_buf = Vec::new();
                let mono_tile = Tile::build(&mut mono_buf, 256, 3, |y, row| {
                    for (x, slot) in row.iter_mut().enumerate() {
                        *slot = match y {
                            0 => x as u8,
                            1 => {
                                if (x / 4) % 3 == 0 {
                                    0
                                } else if (x / 4) % 3 == 1 {
                                    255
                                } else {
                                    ((x * 37 + 11) & 0xff) as u8
                                }
                            }
                            _ => 255,
                        };
                    }
                });
                let stride = 260;
                let below: Vec<u32> = (0..stride * 3)
                    .map(|i| dst_seed[(i * 19 + i / stride * 7) & 0xff])
                    .collect();
                let mut got = below.clone();
                mono_ink.blend_monochrome(&mut got, stride, mono_tile);
                let mut expected = below.clone();
                for y in 0..3 {
                    for x in 0..256 {
                        let cov = mono_tile.row(y)[x];
                        let w = reference_weight(color, false, brightness, cov);
                        let px = &mut expected[y * stride + x];
                        let mut bytes = px.to_le_bytes();
                        for c in 0..4 {
                            bytes[c] = blend::mix(ch[c], w, bytes[c]);
                        }
                        *px = u32::from_le_bytes(bytes);
                    }
                }
                assert_eq!(got, expected, "mono exhaustive color={color:?}");

                let sub_ink = Ink::new(color, true, &correction);
                let mut sub_buf = Vec::new();
                let sub_tile = Tile::build(&mut sub_buf, 256, 3, |y, row| {
                    for (x, slot) in row.iter_mut().enumerate() {
                        let high = ((x * 53 + y * 17) & 0xff) as u8;
                        *slot = match y {
                            0 => u32::from_le_bytes([
                                x as u8,
                                (x.wrapping_mul(3) & 0xff) as u8,
                                (255 - x) as u8,
                                high,
                            ]),
                            1 => {
                                if (x / 4) % 3 == 0 {
                                    u32::from_le_bytes([0, 0, 0, high])
                                } else if (x / 4) % 3 == 1 {
                                    u32::from_le_bytes([255, 255, 255, high])
                                } else {
                                    u32::from_le_bytes([
                                        255,
                                        ((x * 29) & 0xff) as u8,
                                        ((x * 43 + 7) & 0xff) as u8,
                                        high,
                                    ])
                                }
                            }
                            _ => u32::from_le_bytes([255, 255, 255, high]),
                        };
                    }
                });
                for is_bgr in [false, true] {
                    let mut got = below.clone();
                    sub_ink.blend_subpixel(&mut got, stride, sub_tile, is_bgr);
                    let mut expected = below.clone();
                    for y in 0..3 {
                        for x in 0..256 {
                            let cov = sub_tile.row(y)[x].to_le_bytes();
                            let px = &mut expected[y * stride + x];
                            let mut bytes = px.to_le_bytes();
                            let ch_bright = [b, g, r];
                            for c in 0..3 {
                                let sub = if is_bgr { 2 - c } else { c };
                                let w = reference_weight(color, true, ch_bright[c], cov[sub]);
                                bytes[c] = blend::mix(ch[c], w, bytes[c]);
                            }
                            *px = u32::from_le_bytes(bytes);
                        }
                    }
                    assert_eq!(
                        got, expected,
                        "subpixel exhaustive color={color:?} is_bgr={is_bgr}"
                    );
                }
            }
        }

        for width in 1..=15usize {
            let stride = width + 7;
            let below: Vec<u32> = (0..stride * 2)
                .map(|i| dst_seed[(i * 23 + 5) & 0xff])
                .collect();
            for color in [[0.13, 0.47, 0.89, 1.0], [0.91, 0.27, 0.19, 0.5]] {
                let ch = blend::channels(color);
                let brightness = 0.30 * color[2] + 0.59 * color[1] + 0.11 * color[0];
                let mono_ink = Ink::new(color, false, &correction);
                let mut mono_buf = Vec::new();
                let mono_tile = Tile::build(&mut mono_buf, width, 2, |y, row| {
                    for (x, slot) in row.iter_mut().enumerate() {
                        *slot = if y == 0 {
                            255
                        } else {
                            ((x * 47 + 19) & 0xff) as u8
                        };
                    }
                });
                let mut got = below.clone();
                with_whole_blocks(&mut got, stride, &mono_tile, |pixels, stride| {
                    mono_ink.blend_monochrome(pixels, stride, mono_tile);
                });
                let mut expected = below.clone();
                for y in 0..2 {
                    for x in 0..width {
                        let w = reference_weight(color, false, brightness, mono_tile.row(y)[x]);
                        let px = &mut expected[y * stride + x];
                        let mut bytes = px.to_le_bytes();
                        for c in 0..4 {
                            bytes[c] = blend::mix(ch[c], w, bytes[c]);
                        }
                        *px = u32::from_le_bytes(bytes);
                    }
                }
                assert_eq!(got, expected, "mono tail width={width} color={color:?}");

                let sub_ink = Ink::new(color, true, &correction);
                let mut sub_buf = Vec::new();
                let sub_tile = Tile::build(&mut sub_buf, width, 2, |y, row| {
                    for (x, slot) in row.iter_mut().enumerate() {
                        *slot = if y == 0 {
                            0xaa_ff_ffff
                        } else {
                            u32::from_le_bytes([
                                ((x * 31 + 5) & 0xff) as u8,
                                ((x * 61 + 11) & 0xff) as u8,
                                ((x * 89 + 17) & 0xff) as u8,
                                0x55,
                            ])
                        };
                    }
                });
                for is_bgr in [false, true] {
                    let mut got = below.clone();
                    with_whole_blocks(&mut got, stride, &sub_tile, |pixels, stride| {
                        sub_ink.blend_subpixel(pixels, stride, sub_tile, is_bgr);
                    });
                    let mut expected = below.clone();
                    for y in 0..2 {
                        for x in 0..width {
                            let cov = sub_tile.row(y)[x].to_le_bytes();
                            let px = &mut expected[y * stride + x];
                            let mut bytes = px.to_le_bytes();
                            for c in 0..3 {
                                let sub = if is_bgr { 2 - c } else { c };
                                let w = reference_weight(color, true, color[c], cov[sub]);
                                bytes[c] = blend::mix(ch[c], w, bytes[c]);
                            }
                            *px = u32::from_le_bytes(bytes);
                        }
                    }
                    assert_eq!(
                        got, expected,
                        "subpixel tail width={width} color={color:?} is_bgr={is_bgr}"
                    );
                }
            }
        }
    }
}
