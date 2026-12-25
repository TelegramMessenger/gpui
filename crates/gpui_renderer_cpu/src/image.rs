use crate::DamageRegion;
use gpui::{Corners, PolychromeSprite};

use crate::{
    Canvas,
    atlas::Tiles,
    blend::{self, FULL, four_or_fewer, upper_half, widen},
    corner::StraightEdges,
    paint::Paint,
    renderer::covered,
    sample::{Position, Scaler, Texel, Tile},
    shape::{Shape, Shapes},
};

pub(crate) fn draw(
    sprite: &PolychromeSprite,
    tiles: Tiles<'_>,
    shapes: &mut Shapes,
    canvas: &mut Canvas<'_>,
    region: DamageRegion,
) {
    let area = covered(&sprite.bounds, &sprite.content_mask, region);
    let opacity = sprite.opacity.clamp(0.0, 1.0);
    if area.is_empty() || opacity == 0.0 {
        return;
    }
    let Some((tile, is_opaque)) = tiles.polychrome(&sprite.tile) else {
        return;
    };
    let pixels = tiles.thumbnail(sprite, tile, area);
    let tile = pixels.as_ref().map_or(tile, |texels| {
        let width = sprite.bounds.size.width.as_f32() as usize;
        Tile {
            texels,
            width,
            height: sprite.bounds.size.height.as_f32() as usize,
            stride: width,
            is_padded: false,
        }
    });
    let mut paint = ImagePaint::new(sprite, tile, opacity, is_opaque, area);
    if has_sharp_edges(sprite) {
        for (y, row) in canvas.rows(area) {
            paint.fill(row, area.left, y);
        }
    } else {
        shape(sprite, shapes).fill(&mut paint, canvas, area);
    }
}

/// Whether the image covers each of its pixels completely. The shaders only do that for images in
/// color without round corners.
fn has_sharp_edges(sprite: &PolychromeSprite) -> bool {
    sprite.corner_radii == Corners::default() && !sprite.grayscale.as_bool()
}

fn shape(sprite: &PolychromeSprite, shapes: &mut Shapes) -> Shape {
    shapes.get(
        &sprite.bounds,
        &sprite.corner_radii,
        crate::corner::curve!(sprite),
        StraightEdges::Soft,
        None,
    )
}

/// Whether the rows between the round corners of the image can have this many pixels.
pub(crate) fn is_large(sprite: &PolychromeSprite, pixels: i64) -> bool {
    let [width, height] = [sprite.bounds.size.width, sprite.bounds.size.height];
    let radii = &sprite.corner_radii;
    let above = radii.top_left.max(radii.top_right);
    let below = radii.bottom_left.max(radii.bottom_right);
    width.as_f32() * (height - above - below).as_f32() >= pixels as f32
}

/// The part of `region` where nothing behind the image shows. It ends at the first and last row
/// of round corners, and is empty if a soft edge is in it.
pub(crate) fn opaque_part(
    sprite: &PolychromeSprite,
    tiles: Tiles<'_>,
    shapes: &mut Shapes,
    region: DamageRegion,
) -> Option<DamageRegion> {
    let (_, is_opaque) = tiles.polychrome(&sprite.tile)?;
    if !is_opaque || sprite.opacity < 1.0 {
        return None;
    }
    let area = covered(&sprite.bounds, &sprite.content_mask, region);
    if area.is_empty() || has_sharp_edges(sprite) {
        return Some(area);
    }
    let rows = shape(sprite, shapes).plain_rows(&area);
    Some(DamageRegion {
        top: rows.start,
        bottom: rows.end,
        ..area
    })
}

struct ImagePaint<'a> {
    tile: Tile<'a, u32>,
    opacity: f32,
    is_grayscale: bool,
    is_premultiplied: bool,
    tile_is_opaque: bool,
    area: DamageRegion,
    placement: Placement,
    /// The filtered pixels of a row, for the columns of `area`.
    row: Vec<u32>,
    row_number: Option<i32>,
}

/// Where the image is drawn.
enum Placement {
    /// Every pixel shows the texel that is this far to the left and up.
    Aligned { left: i32, top: i32 },
    /// Columns align 1:1 with texels, only rows are filtered vertically.
    ScaledY { left: i32, top: f32, height: f32 },
    Scaled {
        scaler: Scaler<u32>,
        top: f32,
        height: f32,
    },
}

impl<'a> ImagePaint<'a> {
    fn new(
        sprite: &PolychromeSprite,
        tile: Tile<'a, u32>,
        opacity: f32,
        is_opaque: bool,
        area: DamageRegion,
    ) -> Self {
        let [left, top, right, bottom] =
            (sprite.tile.padding.to_le_bytes()).map(|inset| f32::from(inset) / 128.0);
        let mut origin = sprite.bounds.origin.map(|position| position.as_f32());
        let mut size = sprite.bounds.size.map(|length| length.as_f32());
        // Where the whole tile would be drawn.
        size.width *= tile.width as f32 / (tile.width as f32 - left - right);
        size.height *= tile.height as f32 / (tile.height as f32 - top - bottom);
        origin.x -= left * size.width / tile.width as f32;
        origin.y -= top * size.height / tile.height as f32;
        let x_aligned = origin.x.fract() == 0.0 && size.width == tile.width as f32;
        let y_aligned = origin.y.fract() == 0.0 && size.height == tile.height as f32;
        let placement = if x_aligned && y_aligned {
            Placement::Aligned {
                left: origin.x as i32,
                top: origin.y as i32,
            }
        } else if x_aligned
            && area.left >= origin.x as i32
            && area.right <= origin.x as i32 + tile.width as i32
        {
            Placement::ScaledY {
                left: origin.x as i32,
                top: origin.y,
                height: size.height,
            }
        } else {
            Placement::Scaled {
                scaler: Scaler::new(
                    Position::along(area.left..area.right, origin.x, size.width, tile.width),
                    tile.width,
                ),
                top: origin.y,
                height: size.height,
            }
        };
        Self {
            tile,
            opacity,
            is_grayscale: sprite.grayscale.as_bool(),
            is_premultiplied: sprite.pad != 0,
            tile_is_opaque: is_opaque,
            area,
            placement,
            row: Vec::new(),
            row_number: None,
        }
    }

    /// The pixels of row `y` from column `x` on, before opacity.
    fn pixels(&mut self, x: i32, y: i32) -> &[u32] {
        if let Placement::Aligned { left, top } = self.placement
            && !self.is_grayscale
        {
            return &self.tile.row((y - top) as usize)[(x - left) as usize..];
        }
        if let Placement::ScaledY { left, top, height } = self.placement
            && !self.is_grayscale
        {
            let pos = Position::new((y as f32 + 0.5 - top) / height, self.tile.height);
            if pos.weight == 0 || pos.first == pos.second {
                return &self.tile.row(pos.first as usize)[(x - left) as usize..];
            }
        }
        if self.row_number != Some(y) {
            self.row_number = Some(y);
            match self.placement {
                Placement::Aligned { left, top } => {
                    let columns =
                        (self.area.left - left) as usize..(self.area.right - left) as usize;
                    self.row.clear();
                    self.row
                        .extend_from_slice(&self.tile.row((y - top) as usize)[columns]);
                }
                Placement::ScaledY { left, top, height } => {
                    let pos = Position::new((y as f32 + 0.5 - top) / height, self.tile.height);
                    let columns =
                        (self.area.left - left) as usize..(self.area.right - left) as usize;
                    self.row.resize(columns.len(), 0);
                    let above = &self.tile.row(pos.first as usize)[columns.clone()];
                    let below = &self.tile.row(pos.second as usize)[columns];
                    u32::mix_rows(&mut self.row, above, below, pos.weight);
                }
                Placement::Scaled {
                    ref mut scaler,
                    top,
                    height,
                } => {
                    let y = Position::new((y as f32 + 0.5 - top) / height, self.tile.height);
                    let columns = self.area.right - self.area.left;
                    self.row.resize(columns as usize, 0);
                    scaler.sample_row(&self.tile, y, &mut self.row);
                }
            }
            if self.is_grayscale {
                self.row.iter_mut().for_each(|pixel| *pixel = gray(*pixel));
            }
        }
        &self.row[(x - self.area.left) as usize..]
    }
}

impl Paint for ImagePaint<'_> {
    fn fill(&mut self, row: &mut [u32], x: i32, y: i32) {
        if self.tile_is_opaque
            && self.opacity >= 1.0
            && !self.is_grayscale
            && x == self.area.left
            && row.len() == (self.area.right - self.area.left) as usize
        {
            match &mut self.placement {
                Placement::Aligned { left, top } => {
                    let src = &self.tile.row((y - *top) as usize)[(x - *left) as usize..];
                    row.copy_from_slice(&src[..row.len()]);
                    return;
                }
                Placement::ScaledY { left, top, height } => {
                    let pos = Position::new((y as f32 + 0.5 - *top) / *height, self.tile.height);
                    let start = (x - *left) as usize;
                    let end = start + row.len();
                    if pos.weight == 0 || pos.first == pos.second {
                        row.copy_from_slice(&self.tile.row(pos.first as usize)[start..end]);
                    } else {
                        let above = &self.tile.row(pos.first as usize)[start..end];
                        let below = &self.tile.row(pos.second as usize)[start..end];
                        u32::mix_rows(row, above, below, pos.weight);
                    }
                    return;
                }
                Placement::Scaled {
                    scaler,
                    top,
                    height,
                } => {
                    let pos = Position::new((y as f32 + 0.5 - *top) / *height, self.tile.height);
                    scaler.sample_row(&self.tile, pos, row);
                    return;
                }
            }
        }
        let (opacity, is_opaque, is_premultiplied) =
            (self.opacity, self.tile_is_opaque, self.is_premultiplied);
        let pixels = &self.pixels(x, y)[..row.len()];
        if is_opaque && opacity >= 1.0 {
            row.copy_from_slice(pixels);
        } else if is_opaque {
            fade_opaque(row, pixels, blend::weight(opacity), is_premultiplied);
        } else {
            blend_pixels(row, pixels, blend::weight(opacity), is_premultiplied);
        }
    }

    fn cover(&mut self, pixels: &mut [u32; 4], x: i32, y: i32, coverage: &[f32; 4]) {
        let opacity = coverage.map(|coverage| blend::weight(coverage * self.opacity));
        let is_premultiplied = self.is_premultiplied;
        let source = four_or_fewer(self.pixels(x, y));
        blend_covered(pixels, &source, &opacity, is_premultiplied);
    }

    fn fill_uniform(&mut self, row: &mut [u32], x: i32, y: i32, coverage: f32) {
        let weight = blend::weight(coverage * self.opacity);
        let is_premultiplied = self.is_premultiplied;
        let pixels = &self.pixels(x, y)[..row.len()];
        blend_pixels(row, pixels, weight, is_premultiplied);
    }
}

/// Replaces a color by its luminance.
fn gray(pixel: u32) -> u32 {
    let [b, g, r, alpha] = pixel.to_le_bytes();
    let gray = 0.0722 * f32::from(b) + 0.7152 * f32::from(g) + 0.2126 * f32::from(r);
    let gray = (gray + 0.5) as u8;
    u32::from_le_bytes([gray, gray, gray, alpha])
}

fn fade_opaque(row: &mut [u32], pixels: &[u32], opacity: u16, premultiplied: bool) {
    let alpha = upper_half(widen(255), opacity);
    let source = if premultiplied { opacity } else { alpha };
    let blend = |below: &mut [u32; 4], above: &[u32; 4]| {
        let colors = above.map(u32::to_le_bytes);
        let mut bytes = below.map(u32::to_le_bytes);
        for (byte, color) in bytes
            .as_flattened_mut()
            .iter_mut()
            .zip(colors.as_flattened())
        {
            *byte = blend::add(
                upper_half(widen(*color), source),
                upper_half(widen(*byte), FULL - alpha),
            );
        }
        *below = bytes.map(u32::from_le_bytes);
    };
    blend_blocks(row, pixels, blend);
}

/// Blends pixels over a row, fading them by the weight `opacity`.
fn blend_pixels(row: &mut [u32], pixels: &[u32], opacity: u16, is_premultiplied: bool) {
    let blend = |below: &mut [u32; 4], pixels: &[u32; 4]| {
        const ALPHA: u32 = 0xff00_0000;
        let [a, b, c, d] = *pixels;
        // A premultiplied pixel without alpha can still hold light.
        let visible = if is_premultiplied { !0 } else { ALPHA };
        if (a | b | c | d) & visible == 0 {
            return;
        }
        if a & b & c & d >= ALPHA && opacity == FULL {
            *below = *pixels;
        } else if is_premultiplied {
            blend_premultiplied(below, pixels, opacity);
        } else {
            blend_straight(below, pixels, opacity);
        }
    };
    blend_blocks(row, pixels, blend);
}

fn blend_blocks(row: &mut [u32], pixels: &[u32], blend: impl Fn(&mut [u32; 4], &[u32; 4])) {
    let (blocks, rest) = row.as_chunks_mut();
    let (pixel_blocks, rest_pixels) = pixels.as_chunks();
    for (below, pixels) in blocks.iter_mut().zip(pixel_blocks) {
        blend(below, pixels);
    }
    if !rest.is_empty() {
        let mut below = four_or_fewer(rest);
        blend(&mut below, &four_or_fewer(rest_pixels));
        rest.copy_from_slice(&below[..rest.len()]);
    }
}

// Not inlined for the same reason as `blend::blend_weighted`.

#[inline(never)]
fn blend_straight(below: &mut [u32; 4], pixels: &[u32; 4], opacity: u16) {
    let weights = pixels.map(|pixel| upper_half(widen((pixel >> 24) as u8), opacity));
    let weights: [u16; 16] = std::array::from_fn(|channel| weights[channel / 4]);
    let colors = pixels.map(|pixel| (pixel | 0xff00_0000).to_le_bytes());
    let mut bytes = below.map(u32::to_le_bytes);
    for ((byte, color), weight) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(colors.as_flattened())
        .zip(weights)
    {
        *byte = blend::mix(widen(*color), weight, *byte);
    }
    *below = bytes.map(u32::from_le_bytes);
}

#[inline(never)]
fn blend_premultiplied(below: &mut [u32; 4], pixels: &[u32; 4], opacity: u16) {
    let alphas = pixels.map(|pixel| (pixel >> 24) as u8);
    let alphas: [u8; 16] = std::array::from_fn(|channel| alphas[channel / 4]);
    let colors = pixels.map(u32::to_le_bytes);
    let mut bytes = below.map(u32::to_le_bytes);
    for ((byte, color), alpha) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(colors.as_flattened())
        .zip(alphas)
    {
        let weight = upper_half(widen(alpha), opacity);
        *byte = blend::add(
            upper_half(widen(*color), opacity),
            upper_half(widen(*byte), FULL - weight),
        );
    }
    *below = bytes.map(u32::from_le_bytes);
}

/// Blends four pixels, each with an opacity of its own.
#[inline(never)]
fn blend_covered(
    below: &mut [u32; 4],
    pixels: &[u32; 4],
    opacity: &[u16; 4],
    is_premultiplied: bool,
) {
    for ((below, pixel), opacity) in below.iter_mut().zip(pixels).zip(opacity) {
        let alpha = (pixel >> 24) as u8;
        let weight = upper_half(widen(alpha), *opacity);
        let colors = if is_premultiplied {
            pixel
                .to_le_bytes()
                .map(|color| upper_half(widen(color), *opacity))
        } else {
            let opaque = pixel | 0xff00_0000;
            opaque
                .to_le_bytes()
                .map(|color| upper_half(widen(color), weight))
        };
        let mut bytes = below.to_le_bytes();
        for (byte, color) in bytes.iter_mut().zip(colors) {
            *byte = blend::add(color, upper_half(widen(*byte), FULL - weight));
        }
        *below = u32::from_le_bytes(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fading_an_opaque_tile_matches_blending_every_texel() {
        let pixels = [
            0xff00ff80, 0xff7f00ff, 0xffffffff, 0xff000000, 0xff43da25, 0xffab2e98, 0xff00dafe,
        ];
        for opacity in 0..=FULL {
            let length = 4 + usize::from(opacity % 4);
            for premultiplied in [false, true] {
                let mut expected = [0x9481d93c; 7];
                let mut actual = expected;
                blend_pixels(
                    &mut expected[..length],
                    &pixels[..length],
                    opacity,
                    premultiplied,
                );
                fade_opaque(
                    &mut actual[..length],
                    &pixels[..length],
                    opacity,
                    premultiplied,
                );
                assert_eq!(
                    actual, expected,
                    "opacity {opacity}, premultiplied {premultiplied}"
                );
            }
        }
    }
}
