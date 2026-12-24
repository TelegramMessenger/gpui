//! Glyphs and other sprites that only have a coverage and are drawn in one color.

use std::{ops::Range, rc::Rc};

use crate::DamageRegion;
use gpui::{
    Bounds, ContentMask, GlyphCorrection, Hsla, MonochromeSprite, ScaledPixels, SubpixelSprite,
    TransformationMatrix,
};

use crate::{
    Canvas,
    atlas::Tiles,
    blend::{self, Channels, Color},
    cache::Cache,
    renderer::covered,
    sample::{BLOCK, Position, Scaler, Texel, Tile},
};

/// Draws glyphs, and remembers how to correct them for the latest colors.
pub(crate) struct Glyphs {
    correction: GlyphCorrection,
    pub(crate) is_bgr: bool,
    inks: Cache<Ink, 5, 64>,
    /// Memory for sprites that don't show their tile as it is.
    coverage: Vec<u8>,
    subpixel_coverage: Vec<u32>,
}

/// A text color with the weight that every coverage gives it, for each channel of a pixel.
struct Ink {
    opaque_pixel: u32,
    channels: [Channels; 4],
    weights: InkWeights,
}

enum InkWeights {
    Monochrome([u16; 256]),
    Subpixel([[u16; 256]; 3]),
}

impl Default for Glyphs {
    fn default() -> Self {
        Self {
            correction: GlyphCorrection::from_env(),
            is_bgr: false,
            inks: Cache::default(),
            coverage: Vec::new(),
            subpixel_coverage: Vec::new(),
        }
    }
}

impl Glyphs {
    pub(crate) fn draw_monochrome(
        &mut self,
        sprite: &MonochromeSprite,
        tiles: &Tiles<'_>,
        canvas: &mut Canvas<'_>,
        region: DamageRegion,
    ) {
        let Some(tile) = tiles.monochrome(&sprite.tile) else {
            return;
        };
        let mut buffer = std::mem::take(&mut self.coverage);
        if let Some((area, tile)) = place(
            tile,
            &sprite.bounds,
            &sprite.content_mask,
            &sprite.transformation,
            region,
            &mut buffer,
        ) {
            let ink = self.ink(sprite.color, false);
            let stride = canvas.stride();
            let pixels = canvas.pixels_from(area.left, area.top);
            with_whole_blocks(pixels, stride, &tile, |pixels| {
                ink.blend_monochrome(pixels, stride, tile);
            });
        }
        self.coverage = buffer;
    }

    pub(crate) fn draw_subpixel(
        &mut self,
        sprite: &SubpixelSprite,
        tiles: &Tiles<'_>,
        canvas: &mut Canvas<'_>,
        region: DamageRegion,
    ) {
        let Some(tile) = tiles.subpixel(&sprite.tile) else {
            return;
        };
        let mut buffer = std::mem::take(&mut self.subpixel_coverage);
        if let Some((area, tile)) = place(
            tile,
            &sprite.bounds,
            &sprite.content_mask,
            &sprite.transformation,
            region,
            &mut buffer,
        ) {
            let is_bgr = self.is_bgr;
            let ink = self.ink(sprite.color, true);
            let stride = canvas.stride();
            let pixels = canvas.pixels_from(area.left, area.top);
            with_whole_blocks(pixels, stride, &tile, |pixels| {
                ink.blend_subpixel(pixels, stride, tile, is_bgr);
            });
        }
        self.subpixel_coverage = buffer;
    }

    fn ink(&mut self, color: Hsla, is_subpixel: bool) -> Rc<Ink> {
        let Hsla { h, s, l, a } = color;
        let [h, s, l, a] = [h, s, l, a].map(f32::to_bits);
        self.inks.get([u32::from(is_subpixel), h, s, l, a], || {
            Ink::new(blend::color(color), is_subpixel, &self.correction)
        })
    }
}

impl Ink {
    /// Follows `apply_contrast_and_gamma_correction` in the shaders of `gpui_renderer_wgpu`.
    fn new(color: Color, is_subpixel: bool, correction: &GlyphCorrection) -> Self {
        let [b, g, r, alpha] = color;
        let brightness = 0.30 * r + 0.59 * g + 0.11 * b;
        let contrast = if is_subpixel {
            correction.subpixel_enhanced_contrast
        } else {
            correction.grayscale_enhanced_contrast
        } * (4.0 * (0.75 - brightness)).clamp(0.0, 1.0);
        let weights = |brightness: f32| {
            let [x, y, z, w] = correction.gamma_ratios;
            std::array::from_fn(|coverage| {
                let coverage = coverage as f32 / 255.0;
                let contrasted = coverage * (contrast + 1.0) / (coverage * contrast + 1.0);
                let gamma = (x * brightness + y) * contrasted + (z * brightness + w);
                let corrected = contrasted + contrasted * (1.0 - contrasted) * gamma;
                blend::weight(corrected.clamp(0.0, 1.0) * alpha)
            })
        };
        Self {
            opaque_pixel: blend::opaque_pixel(color),
            channels: [blend::channels(color); 4],
            weights: if is_subpixel {
                InkWeights::Subpixel([weights(b), weights(g), weights(r)])
            } else {
                InkWeights::Monochrome(weights(brightness))
            },
        }
    }

    #[inline(never)]
    fn blend_monochrome(&self, pixels: &mut [u32], stride: usize, tile: Tile<'_, u8>) {
        let InkWeights::Monochrome(weights) = &self.weights else {
            return;
        };
        let opaque = [self.opaque_pixel; 4];
        let colors = self.channels;
        for_each_block(pixels, stride, tile, |pixels, coverage| {
            if *coverage == [0; BLOCK] {
                return;
            }
            let block_weights = coverage.map(|coverage| weights[usize::from(coverage)]);
            if block_weights == [blend::FULL; BLOCK] {
                *pixels = opaque;
                return;
            }
            let expanded = blend::each_channel(block_weights);
            let mut bytes = pixels.map(u32::to_le_bytes);
            for ((byte, color), weight) in bytes
                .as_flattened_mut()
                .iter_mut()
                .zip(colors.as_flattened())
                .zip(expanded.as_flattened())
            {
                *byte = blend::mix(*color, *weight, *byte);
            }
            *pixels = bytes.map(u32::from_le_bytes);
        });
    }

    #[inline(never)]
    fn blend_subpixel(&self, pixels: &mut [u32], stride: usize, tile: Tile<'_, u32>, is_bgr: bool) {
        let InkWeights::Subpixel([blue, green, red]) = &self.weights else {
            return;
        };
        let colors = self.channels;
        if is_bgr {
            for_each_block(pixels, stride, tile, |pixels, coverage| {
                let [a, b, c, d] = *coverage;
                if (a | b | c | d) & 0x00ff_ffff == 0 {
                    return;
                }
                let block_weights = coverage.map(|coverage| {
                    let [r, g, b, _] = coverage.to_le_bytes().map(usize::from);
                    // The window stays as transparent as it is.
                    [blue[b], green[g], red[r], 0]
                });
                let mut bytes = pixels.map(u32::to_le_bytes);
                for ((byte, color), weight) in bytes
                    .as_flattened_mut()
                    .iter_mut()
                    .zip(colors.as_flattened())
                    .zip(block_weights.as_flattened())
                {
                    *byte = blend::mix(*color, *weight, *byte);
                }
                *pixels = bytes.map(u32::from_le_bytes);
            });
        } else {
            for_each_block(pixels, stride, tile, |pixels, coverage| {
                let [a, b, c, d] = *coverage;
                if (a | b | c | d) & 0x00ff_ffff == 0 {
                    return;
                }
                let block_weights = coverage.map(|coverage| {
                    let [b, g, r, _] = coverage.to_le_bytes().map(usize::from);
                    // The window stays as transparent as it is.
                    [blue[b], green[g], red[r], 0]
                });
                let mut bytes = pixels.map(u32::to_le_bytes);
                for ((byte, color), weight) in bytes
                    .as_flattened_mut()
                    .iter_mut()
                    .zip(colors.as_flattened())
                    .zip(block_weights.as_flattened())
                {
                    *byte = blend::mix(*color, *weight, *byte);
                }
                *pixels = bytes.map(u32::from_le_bytes);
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
    blend: impl Fn(&mut [u32; BLOCK], &[T; BLOCK]),
) {
    debug_assert!(tile.is_padded);
    let width = tile.width.next_multiple_of(BLOCK);
    let mut texels = tile.texels;
    for _ in 0..tile.height {
        let blocks = texels[..width].as_chunks().0;
        for (pixels, texels) in pixels[..width].as_chunks_mut().0.iter_mut().zip(blocks) {
            blend(pixels, texels);
        }
        texels = texels.get(tile.stride..).unwrap_or_default();
        pixels = pixels.get_mut(stride..).unwrap_or_default();
    }
}

/// Calls `blend` with pixels that go on long enough for a tile in whole blocks. In the bottom
/// right corner of the canvas, that takes a copy.
fn with_whole_blocks<T>(
    pixels: &mut [u32],
    stride: usize,
    tile: &Tile<'_, T>,
    blend: impl FnOnce(&mut [u32]),
) {
    let length = (tile.height - 1) * stride + tile.width.next_multiple_of(BLOCK);
    if length <= pixels.len() {
        return blend(pixels);
    }
    let mut copy = pixels.to_vec();
    copy.resize(length, 0);
    blend(&mut copy);
    pixels.copy_from_slice(&copy[..pixels.len()]);
}

/// Finds out which pixels a sprite covers, and makes a tile with their coverage.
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
    let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
    if xy != 0.0 || yx != 0.0 {
        let tile = rotate(tile, bounds, transformation, area, buffer)?;
        return Some((area, tile));
    }
    let origin = transformed.origin.map(|position| position.as_f32());
    let size = transformed.size.map(|length| length.as_f32());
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
    let from = |start: f32, range: &Range<i32>| {
        (range.start - start as i32) as usize..(range.end - start as i32) as usize
    };
    if shrinks_by(1) {
        let part = tile.part(from(origin.x, &columns), from(origin.y, &rows), buffer);
        return Some((area, part));
    }
    // GPUI rasterizes icons at twice their size.
    if shrinks_by(2) {
        let (columns, rows) = (from(origin.x, &columns), from(origin.y, &rows));
        let part = Tile::build(buffer, columns.len(), rows.len(), |y, row| {
            tile.halve_row(columns.clone(), rows.start + y, row);
        });
        return Some((area, part));
    }
    // A mirrored sprite starts at its right or bottom edge.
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
    let columns = Position::along(columns, left, width, tile.width);
    let mut scaler = Scaler::new(columns, tile.width);
    let rows = Position::along(rows, top, height, tile.height).collect::<Vec<_>>();
    let scaled = Tile::build(buffer, across, down, |y, row| {
        scaler.sample_row(&tile, rows[y], row);
    });
    Some((area, scaled))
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
    if determinant == 0.0 || !determinant.is_finite() {
        return None;
    }
    let [left, top] = [bounds.origin.x, bounds.origin.y].map(|position| position.as_f32());
    let [width, height] = [bounds.size.width, bounds.size.height].map(|length| length.as_f32());
    let corners = [
        (left, top),
        (left + width, top),
        (left + width, top + height),
        (left, top + height),
    ]
    .map(|(x, y)| {
        // Graphics hardware also rounds corners to 1/256 of a pixel.
        [xx * x + xy * y + translate_x, yx * x + yy * y + translate_y]
            .map(|position| (position * 256.0).round() as i64)
    });
    let columns = (area.right - area.left) as usize;
    let rows = (area.bottom - area.top) as usize;
    Some(Tile::build(buffer, columns, rows, |row, texels| {
        let y = area.top + row as i32;
        let columns = columns_inside(&corners, y);
        let from_top = y as f32 + 0.5 - translate_y;
        for x in columns.start.max(area.left)..columns.end.min(area.right) {
            let from_left = x as f32 + 0.5 - translate_x;
            let across = (yy * from_left - xy * from_top) / determinant;
            let down = (xx * from_top - yx * from_left) / determinant;
            texels[(x - area.left) as usize] = tile.sample(
                Position::new((across - left) / width, tile.width),
                Position::new((down - top) / height, tile.height),
            );
        }
    }))
}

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

fn transformed_bounds(
    matrix: &TransformationMatrix,
    bounds: Bounds<ScaledPixels>,
) -> Bounds<ScaledPixels> {
    if *matrix == TransformationMatrix::unit() {
        return bounds;
    }
    let [[xx, xy], [yx, yy]] = matrix.rotation_scale;
    let [tx, ty] = matrix.translation;
    let [first, rest @ ..] = [
        bounds.origin,
        bounds.top_right(),
        bounds.bottom_left(),
        bounds.bottom_right(),
    ]
    .map(|p| {
        gpui::point(
            ScaledPixels(xx * p.x.0 + xy * p.y.0 + tx),
            ScaledPixels(yx * p.x.0 + yy * p.y.0 + ty),
        )
    });
    Bounds::from_corners(
        rest.iter().fold(first, |min, p| min.min(p)),
        rest.iter().fold(first, |max, p| max.max(p)),
    )
}
