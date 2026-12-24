//! Linear gradients, dithered like in the shaders of `gpui_renderer_wgpu`.

use gpui::{Bounds, ColorSpace, ScaledPixels};

use crate::blend::{self, Channels, Color, FULL, Layer, Pattern};

/// How the color of a gradient changes from pixel to pixel.
#[derive(Clone, Copy)]
pub(crate) enum Direction {
    Across,
    Down,
    Diagonal,
}

/// How many colors a [`Ramp`] has. They are close enough that none in between is missed.
const RAMP: usize = 1024;

/// The colors from one stop to the other in equal steps, without dithering.
struct Ramp {
    colors: Box<[Channels; RAMP]>,
    weights: Option<Box<[u16; RAMP]>>,
}

impl Ramp {
    fn new(colors: &[Color; 2], color_space: ColorSpace, is_opaque: bool) -> Self {
        let mut ramp_colors = Box::new([Channels::default(); RAMP]);
        let mut ramp_weights = (!is_opaque).then(|| Box::new([0u16; RAMP]));
        // The channels of opaque pixels only have to be rounded to 8 bits.
        let full = if is_opaque { 65280.0 } else { 65535.0 };
        let inv_max = 1.0 / (RAMP - 1) as f32;
        for index in 0..RAMP {
            let [b, g, r, alpha] = eval_color(*colors, color_space, index as f32 * inv_max);
            ramp_colors[index] =
                [b, g, r, 1.0].map(|channel| blend::round(channel.clamp(0.0, 1.0) * full) as u16);
            if let Some(weights) = &mut ramp_weights {
                weights[index] = blend::weight(alpha);
            }
        }
        Self {
            colors: ramp_colors,
            weights: ramp_weights,
        }
    }
}

pub(crate) struct Gradient {
    /// The colors at the stops, in the color space they are mixed in.
    colors: [Color; 2],
    /// Where the stops are, as a fraction of the gradient line.
    stops: [f32; 2],
    /// `1.0 / (stops[1] - stops[0])` when `stops[1] > stops[0]`, or `0.0` otherwise.
    inv_span: f32,
    color_space: ColorSpace,
    center: [f32; 2],
    /// How much of the gradient line one pixel to the right and one down are.
    step: [f32; 2],
    pub(crate) direction: Direction,
    pub(crate) is_opaque: bool,
    /// Computed when it is needed.
    ramp: Option<Ramp>,
}

impl Gradient {
    pub(crate) fn new(
        angle: f32,
        [(from, start), (to, end)]: [(Color, f32); 2],
        color_space: ColorSpace,
        bounds: &Bounds<ScaledPixels>,
    ) -> Self {
        let radians = (angle % 360.0 - 90.0).to_radians();
        // Rounding makes the cosine of a right angle differ from zero.
        let snap = |value: f32| if value.abs() < 1e-6 { 0.0 } else { value };
        let (across, down) = (snap(radians.cos()), snap(radians.sin()));
        let size = [bounds.size.width.as_f32(), bounds.size.height.as_f32()];
        let length = across.abs() * size[0] + down.abs() * size[1];
        Self {
            colors: [from, to].map(|color| match color_space {
                ColorSpace::Srgb => color,
                ColorSpace::Oklab => srgb_to_oklab(color),
            }),
            stops: [start, end],
            inv_span: if end > start {
                1.0 / (end - start)
            } else {
                0.0
            },
            color_space,
            center: [
                bounds.origin.x.as_f32() + size[0] * 0.5,
                bounds.origin.y.as_f32() + size[1] * 0.5,
            ],
            step: [across / length, down / length],
            direction: if across == 0.0 {
                Direction::Down
            } else if down == 0.0 {
                Direction::Across
            } else {
                Direction::Diagonal
            },
            is_opaque: from[3] >= 1.0 && to[3] >= 1.0,
            ramp: None,
        }
    }

    pub(crate) fn pixel(&self, x: i32, y: i32) -> Color {
        self.dithered(self.color(self.mix(x, y)), x, y)
    }

    /// Where a pixel is between the stops, from 0 to 1.
    #[inline(always)]
    fn mix(&self, x: i32, y: i32) -> f32 {
        let progress = 0.5
            + (x as f32 + 0.5 - self.center[0]) * self.step[0]
            + (y as f32 + 0.5 - self.center[1]) * self.step[1];
        let [start, end] = self.stops;
        if end > start {
            ((progress - start) * self.inv_span).clamp(0.0, 1.0)
        } else if progress >= start {
            1.0
        } else {
            0.0
        }
    }

    /// The color between the stops before dithering.
    #[inline]
    fn color(&self, mix: f32) -> Color {
        eval_color(self.colors, self.color_space, mix)
    }

    /// Hides the steps between similar colors in a pattern of 4 × 4 pixels.
    ///
    /// At soft edges, the shaders also dither the alpha of an opaque gradient, which lets up to
    /// 0.6% of what is under it shine through. It stays opaque here.
    fn dithered(&self, [b, g, r, alpha]: Color, x: i32, y: i32) -> Color {
        let dither = DITHER[y as usize % 4][x as usize % 4];
        let alpha = if self.is_opaque {
            1.0
        } else {
            alpha + dither * 1.5
        };
        [b + dither, g + dither, r + dither, alpha].map(|channel| channel.clamp(0.0, 1.0))
    }

    /// Fills a row that only the dithering gives different colors.
    pub(crate) fn fill_uniform(&self, row: &mut [u32], x: i32, y: i32) {
        let color = self.color(self.mix(x, y));
        let colors: [Color; 4] =
            std::array::from_fn(|column| self.dithered(color, column as i32, y));
        let first = x as usize % 4;
        if self.is_opaque {
            blend::repeat(row, colors.map(blend::opaque_pixel), first);
        } else {
            Pattern::new(colors.map(Layer::new), first).blend(row);
        }
    }

    pub(crate) fn fill_diagonal(&mut self, row: &mut [u32], x: i32, y: i32) {
        let colors = self.colors;
        let color_space = self.color_space;
        let is_opaque = self.is_opaque;
        let ramp = self
            .ramp
            .get_or_insert_with(|| Ramp::new(&colors, color_space, is_opaque));
        let dither = Dither::new(is_opaque, x, y);
        let row_y = (y as f32 + 0.5 - self.center[1]) * self.step[1];
        let [start, end] = self.stops;
        if end > start {
            let row_progress = 0.5 + (x as f32 + 0.5 - self.center[0]) * self.step[0] + row_y;
            let scale = (RAMP - 1) as f32 * self.inv_span;
            let t_start = (row_progress - start) * scale;
            let t_step = self.step[0] * scale;
            match &ramp.weights {
                None => dither.replace_row(row, &ramp.colors, t_start, t_step),
                Some(weights) => dither.blend_row(row, &ramp.colors, weights, t_start, t_step),
            }
        } else {
            dither.step_row(
                row,
                &ramp.colors,
                ramp.weights.as_deref(),
                x,
                self.center[0],
                self.step[0],
                row_y,
                start,
            );
        }
    }
}

#[inline]
fn eval_color([from, to]: [Color; 2], color_space: ColorSpace, mix: f32) -> Color {
    let mixed = std::array::from_fn(|index| from[index] + (to[index] - from[index]) * mix);
    match color_space {
        ColorSpace::Srgb => mixed,
        ColorSpace::Oklab => oklab_to_srgb(mixed),
    }
}

/// What dithering changes in four neighboring pixels.
struct Dither {
    colors: Offsets,
    color_add: [u16; 4],
    color_subtract: [u16; 4],
    weight_add: [u16; 4],
    weight_subtract: [u16; 4],
}

/// What to add to channels and to subtract from them. One of both is always zero, but no channel
/// can leave its range this way.
struct Offsets {
    add: [Channels; 4],
    subtract: [Channels; 4],
}

impl Offsets {
    fn new(offsets: [[f32; 4]; 4]) -> Self {
        Self {
            add: offsets.map(|channels| channels.map(|offset| offset.max(0.0) as u16)),
            subtract: offsets.map(|channels| channels.map(|offset| (-offset).max(0.0) as u16)),
        }
    }

    #[inline(always)]
    fn apply(&self, channels: &[Channels; 4]) -> [u16; 16] {
        let (add, subtract) = (self.add.as_flattened(), self.subtract.as_flattened());
        let channels = channels.as_flattened();
        std::array::from_fn(|index| {
            channels[index]
                .saturating_add(add[index])
                .saturating_sub(subtract[index])
        })
    }
}

impl Dither {
    fn new(is_opaque: bool, x: i32, y: i32) -> Self {
        let dither: [f32; 4] =
            std::array::from_fn(|index| DITHER[y as usize % 4][(x as usize + index) % 4]);
        // Opaque colors are also rounded to 8 bits.
        let (full, round) = if is_opaque {
            (65280.0, 128.0)
        } else {
            (65535.0, 0.0)
        };
        let weight_scale = 1.5 * f32::from(FULL);
        let color_offsets = dither.map(|dither| dither * full + round);
        Self {
            colors: Offsets::new(color_offsets.map(|offset| [offset, offset, offset, 0.0])),
            color_add: color_offsets.map(|offset| offset.max(0.0) as u16),
            color_subtract: color_offsets.map(|offset| (-offset).max(0.0) as u16),
            weight_add: dither.map(|dither| (dither * weight_scale).max(0.0) as u16),
            weight_subtract: dither.map(|dither| (-dither * weight_scale).max(0.0) as u16),
        }
    }

    // Kept out of line per row so LLVM vectorizes the 4-pixel stepping and SIMD blending without
    // per-chunk call overhead.

    #[inline(never)]
    fn replace_row(
        &self,
        row: &mut [u32],
        ramp_colors: &[Channels; RAMP],
        t_start: f32,
        t_step: f32,
    ) {
        const MAX_RAMP: f32 = (RAMP - 1) as f32;
        let (blocks, rest) = row.as_chunks_mut::<4>();
        let mut column = 0.0f32;
        for pixels in blocks {
            let t = t_start + column * t_step;
            column += 4.0;
            let colors = [
                ramp_colors[blend::round(t.clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1)],
                ramp_colors[blend::round((t + t_step).clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1)],
                ramp_colors
                    [blend::round((t + 2.0 * t_step).clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1)],
                ramp_colors
                    [blend::round((t + 3.0 * t_step).clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1)],
            ];
            let colors = self.colors.apply(&colors);
            let mut bytes = [[0; 4]; 4];
            for (byte, color) in bytes.as_flattened_mut().iter_mut().zip(colors) {
                *byte = (color >> 8) as u8;
            }
            *pixels = bytes.map(u32::from_le_bytes);
        }
        let add = self.color_add;
        let subtract = self.color_subtract;
        for (index, pixel) in rest.iter_mut().enumerate() {
            let t = t_start + (column + index as f32) * t_step;
            let step = blend::round(t.clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1);
            let c = ramp_colors[step];
            let a = add[index];
            let s = subtract[index];
            let b = (c[0].saturating_add(a).saturating_sub(s) >> 8) as u32;
            let g = (c[1].saturating_add(a).saturating_sub(s) >> 8) as u32;
            let r = (c[2].saturating_add(a).saturating_sub(s) >> 8) as u32;
            *pixel = 0xff00_0000 | r << 16 | g << 8 | b;
        }
    }

    #[inline(never)]
    fn blend_row(
        &self,
        row: &mut [u32],
        ramp_colors: &[Channels; RAMP],
        ramp_weights: &[u16; RAMP],
        t_start: f32,
        t_step: f32,
    ) {
        const CHUNK: usize = 32;
        const MAX_RAMP: f32 = (RAMP - 1) as f32;
        let mut column = 0.0f32;
        let mut colors = [Channels::default(); CHUNK];
        let mut weights = [0u16; CHUNK];
        for chunk in row.chunks_mut(CHUNK) {
            let len = chunk.len();
            let (color_blocks, color_rest) = colors[..len].as_chunks_mut::<4>();
            let (weight_blocks, weight_rest) = weights[..len].as_chunks_mut::<4>();
            for (color_block, weight_block) in color_blocks.iter_mut().zip(weight_blocks) {
                let t = t_start + column * t_step;
                column += 4.0;
                let steps = [
                    blend::round(t.clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1),
                    blend::round((t + t_step).clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1),
                    blend::round((t + 2.0 * t_step).clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1),
                    blend::round((t + 3.0 * t_step).clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1),
                ];
                *color_block = steps.map(|step| ramp_colors[step]);
                *weight_block = steps.map(|step| ramp_weights[step]);
            }
            for (index, (color_slot, weight_slot)) in
                color_rest.iter_mut().zip(weight_rest).enumerate()
            {
                let t = t_start + (column + index as f32) * t_step;
                let step = blend::round(t.clamp(0.0, MAX_RAMP)) as usize & (RAMP - 1);
                *color_slot = ramp_colors[step];
                *weight_slot = ramp_weights[step];
            }
            column += color_rest.len() as f32;
            dither_blend_chunk(
                chunk,
                &colors[..len],
                &weights[..len],
                &self.colors,
                &self.weight_add,
                &self.weight_subtract,
            );
        }
    }

    fn step_row(
        &self,
        row: &mut [u32],
        ramp_colors: &[Channels; RAMP],
        ramp_weights: Option<&[u16; RAMP]>,
        x: i32,
        center_x: f32,
        step_x: f32,
        row_y: f32,
        start: f32,
    ) {
        for (column, pixel) in row.iter_mut().enumerate() {
            let index = column % 4;
            let progress = 0.5 + ((x + column as i32) as f32 + 0.5 - center_x) * step_x + row_y;
            let step = if progress >= start { RAMP - 1 } else { 0 };
            let color = ramp_colors[step];
            let add = self.colors.add[index];
            let subtract = self.colors.subtract[index];
            match ramp_weights {
                None => {
                    let a = self.color_add[index];
                    let s = self.color_subtract[index];
                    let b = (color[0].saturating_add(a).saturating_sub(s) >> 8) as u32;
                    let g = (color[1].saturating_add(a).saturating_sub(s) >> 8) as u32;
                    let r = (color[2].saturating_add(a).saturating_sub(s) >> 8) as u32;
                    *pixel = 0xff00_0000 | r << 16 | g << 8 | b;
                }
                Some(ramp_weights) => {
                    let weight = ramp_weights[step]
                        .saturating_add(self.weight_add[index])
                        .saturating_sub(self.weight_subtract[index])
                        .min(FULL);
                    let mut bytes = pixel.to_le_bytes();
                    for channel in 0..4 {
                        let value = color[channel]
                            .saturating_add(add[channel])
                            .saturating_sub(subtract[channel]);
                        bytes[channel] = blend::mix(value, weight, bytes[channel]);
                    }
                    *pixel = u32::from_le_bytes(bytes);
                }
            }
        }
    }
}

#[inline(never)]
fn dither_blend_chunk(
    pixels: &mut [u32],
    colors: &[Channels],
    weights: &[u16],
    dither_colors: &Offsets,
    weight_add: &[u16; 4],
    weight_subtract: &[u16; 4],
) {
    let (pixel_blocks, pixel_rest) = pixels.as_chunks_mut::<4>();
    let (color_blocks, color_rest) = colors.as_chunks::<4>();
    let (weight_blocks, weight_rest) = weights.as_chunks::<4>();
    for ((pixels, colors), weights) in pixel_blocks.iter_mut().zip(color_blocks).zip(weight_blocks)
    {
        let colors = dither_colors.apply(colors);
        let weights: [Channels; 4] = std::array::from_fn(|index| {
            let weight = weights[index]
                .saturating_add(weight_add[index])
                .saturating_sub(weight_subtract[index])
                .min(FULL);
            [weight; 4]
        });
        let mut bytes = pixels.map(u32::to_le_bytes);
        for ((byte, color), &weight) in bytes
            .as_flattened_mut()
            .iter_mut()
            .zip(colors)
            .zip(weights.as_flattened())
        {
            *byte = blend::mix(color, weight, *byte);
        }
        *pixels = bytes.map(u32::from_le_bytes);
    }
    for (index, ((pixel, color), &raw_weight)) in pixel_rest
        .iter_mut()
        .zip(color_rest)
        .zip(weight_rest)
        .enumerate()
    {
        let add = dither_colors.add[index];
        let subtract = dither_colors.subtract[index];
        let weight = raw_weight
            .saturating_add(weight_add[index])
            .saturating_sub(weight_subtract[index])
            .min(FULL);
        let mut bytes = pixel.to_le_bytes();
        for channel in 0..4 {
            let value = color[channel]
                .saturating_add(add[channel])
                .saturating_sub(subtract[channel]);
            bytes[channel] = blend::mix(value, weight, bytes[channel]);
        }
        *pixel = u32::from_le_bytes(bytes);
    }
}

/// Ordered (Bayer 4x4) thresholds between -1 and 1, as a fraction of a pixel's channel.
const DITHER: [[f32; 4]; 4] = {
    let mut dither = [[0.0; 4]; 4];
    let mut index = 0;
    while index < 16 {
        let (x, y) = (index % 4, index / 4);
        let z = x ^ y;
        let threshold = (z & 1) << 3 | (y & 1) << 2 | z & 2 | (y & 2) >> 1;
        dither[y][x] = ((threshold as f32 + 0.5) / 8.0 - 1.0) / 255.0;
        index += 1;
    }
    dither
};

/// Converts to Oklab, with the lightness, `a` and `b` in place of red, green and blue.
/// Reference: <https://bottosson.github.io/posts/oklab/#converting-from-linear-srgb-to-oklab>
fn srgb_to_oklab([b, g, r, alpha]: Color) -> Color {
    let [b, g, r] = [b, g, r].map(|channel| {
        if channel < 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    });
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        alpha,
    ]
}

fn oklab_to_srgb([b, a, lightness, alpha]: Color) -> Color {
    let l = (lightness + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (lightness - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s = (lightness - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    let [b, g, r] = [
        -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s,
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
    ]
    .map(|channel| {
        if channel < 0.0031308 {
            channel * 12.92
        } else {
            1.055 * channel.powf(1.0 / 2.4) - 0.055
        }
    });
    [b, g, r, alpha]
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    #[test]
    fn diagonal_fill_matches_pixel_across_widths_and_stop_orders() {
        let bounds = Bounds {
            origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size: size(ScaledPixels(64.0), ScaledPixels(48.0)),
        };
        let cases = [
            (
                35.0,
                [([0.2, 0.5, 0.9, 1.0], 0.1), ([0.9, 0.3, 0.1, 1.0], 0.9)],
                ColorSpace::Srgb,
            ),
            (
                135.0,
                [([0.1, 0.8, 0.4, 0.45], 0.0), ([0.7, 0.2, 0.9, 0.75], 1.0)],
                ColorSpace::Oklab,
            ),
            (
                45.0,
                [([0.1, 0.2, 0.9, 1.0], 0.5), ([0.9, 0.8, 0.1, 1.0], 0.5)],
                ColorSpace::Srgb,
            ),
            (
                45.0,
                [([0.1, 0.2, 0.9, 0.6], 0.6), ([0.9, 0.8, 0.1, 0.4], 0.2)],
                ColorSpace::Srgb,
            ),
        ];
        for (angle, stops, color_space) in cases {
            let mut gradient = Gradient::new(angle, stops, color_space, &bounds);
            for width in [0usize, 1, 2, 3, 4, 5, 31, 32, 33, 37] {
                let mut row = vec![0xff40_6080u32; width];
                gradient.fill_diagonal(&mut row, 3, 5);
                for (column, &pixel) in row.iter().enumerate() {
                    let expected = gradient.pixel(3 + column as i32, 5);
                    let expected_pixel = if gradient.is_opaque {
                        blend::opaque_pixel(expected)
                    } else {
                        let mut dst = [0xff40_6080u32];
                        blend::Wash::new(expected).blend(&mut dst);
                        dst[0]
                    };
                    for shift in [0, 8, 16, 24] {
                        let actual_ch = ((pixel >> shift) & 0xff) as i32;
                        let expected_ch = ((expected_pixel >> shift) & 0xff) as i32;
                        assert!(
                            (actual_ch - expected_ch).abs() <= 2,
                            "mismatch at width={width} col={column} shift={shift}: actual={actual_ch} expected={expected_ch}"
                        );
                    }
                }
            }
        }
    }
}
