//! Linear gradients, dithered like in the shaders of `gpui_renderer_wgpu`.

use std::cell::OnceCell;

use gpui::{Bounds, ColorSpace, ScaledPixels};

use crate::{
    blend::{self, Channels, Color, FULL, Layer, Pattern, with_four},
    cache::{Cache, Key},
};

/// How the color of a gradient changes from pixel to pixel.
#[derive(Clone, Copy)]
pub(crate) enum Direction<'a> {
    Across,
    Down,
    Diagonal(&'a LazyRamp),
}

/// How many colors a [`Ramp`] has. They are close enough that none in between is missed.
const RAMP: usize = 1024;

/// The colors from one stop to the other in equal steps, without dithering.
pub(crate) struct Ramp {
    colors: Box<[Channels; RAMP]>,
    weights: Box<[Channels; RAMP]>,
}

/// Computed when it is needed.
pub(crate) type LazyRamp = OnceCell<Ramp>;

/// The ramps of the latest diagonal gradients. A box with round corners is drawn in several
/// parts and a large frame in bands, and each of them needs the same ramp again.
pub(crate) type Ramps = Cache<LazyRamp, 9, 16>;

pub(crate) struct Gradient<'a> {
    /// The colors at the stops, in the color space they are mixed in.
    colors: [Color; 2],
    /// Where the stops are, as a fraction of the gradient line.
    stops: [f32; 2],
    color_space: ColorSpace,
    center: [f32; 2],
    /// How much of the gradient line one pixel to the right and one down are.
    step: [f32; 2],
    pub(crate) direction: Direction<'a>,
    pub(crate) is_opaque: bool,
}

impl<'a> Gradient<'a> {
    pub(crate) fn new(
        angle: f32,
        [(from, start), (to, end)]: [(Color, f32); 2],
        color_space: ColorSpace,
        bounds: &Bounds<ScaledPixels>,
        ramps: &'a mut Ramps,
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
                Direction::Diagonal(ramps.get(ramp_key([from, to], color_space), LazyRamp::new))
            },
            is_opaque: from[3] >= 1.0 && to[3] >= 1.0,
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
            ((progress - start) / (end - start)).clamp(0.0, 1.0)
        } else if progress >= start {
            1.0
        } else {
            0.0
        }
    }

    /// The color between the stops before dithering.
    fn color(&self, mix: f32) -> Color {
        let [from, to] = self.colors;
        let mixed = std::array::from_fn(|index| from[index] + (to[index] - from[index]) * mix);
        match self.color_space {
            ColorSpace::Srgb => mixed,
            ColorSpace::Oklab => oklab_to_srgb(mixed),
        }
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

    pub(crate) fn fill_diagonal(&self, ramp: &LazyRamp, row: &mut [u32], x: i32, y: i32) {
        let ramp = ramp.get_or_init(|| self.ramp());
        let dither = Dither::new(self.is_opaque, x, y);
        for (first, x) in (0..row.len()).step_by(4).zip((x..).step_by(4)) {
            let steps: [usize; 4] = std::array::from_fn(|index| {
                let mix = self.mix(x + index as i32, y);
                blend::round(mix * (RAMP - 1) as f32) as usize % RAMP
            });
            let colors = steps.map(|step| ramp.colors[step]);
            with_four(row, first, |pixels| {
                if self.is_opaque {
                    dither.replace(pixels, &colors);
                } else {
                    dither.blend(pixels, &colors, &steps.map(|step| ramp.weights[step]));
                }
            });
        }
    }

    fn ramp(&self) -> Ramp {
        #[cfg(test)]
        COMPUTED_RAMPS.set(COMPUTED_RAMPS.get() + 1);
        let mut ramp = Ramp {
            colors: Box::new([Channels::default(); RAMP]),
            weights: Box::new([Channels::default(); RAMP]),
        };
        // The channels of opaque pixels only have to be rounded to 8 bits.
        let full = if self.is_opaque { 65280.0 } else { 65535.0 };
        for (index, (channels, weights)) in ramp
            .colors
            .iter_mut()
            .zip(ramp.weights.iter_mut())
            .enumerate()
        {
            let [b, g, r, alpha] = self.color(index as f32 / (RAMP - 1) as f32);
            *channels =
                [b, g, r, 1.0].map(|channel| blend::round(channel.clamp(0.0, 1.0) * full) as u16);
            *weights = [blend::weight(alpha); 4];
        }
        ramp
    }
}

/// Everything that a [`Ramp`] depends on.
fn ramp_key(stops: [Color; 2], color_space: ColorSpace) -> Key<9> {
    let mut key = [color_space as u32; 9];
    for (bits, channel) in key.iter_mut().zip(stops.as_flattened()) {
        *bits = channel.to_bits();
    }
    key
}

/// What dithering changes in four neighboring pixels.
struct Dither {
    colors: Offsets,
    weights: Offsets,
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
        Self {
            colors: Offsets::new(dither.map(|dither| {
                let offset = dither * full + round;
                [offset, offset, offset, 0.0]
            })),
            weights: Offsets::new(dither.map(|dither| [dither * 1.5 * f32::from(FULL); 4])),
        }
    }

    // Not inlined for the same reason as `blend::blend_weighted`.

    #[inline(never)]
    fn replace(&self, pixels: &mut [u32; 4], colors: &[Channels; 4]) {
        let colors = self.colors.apply(colors);
        let mut bytes = [[0; 4]; 4];
        for (byte, color) in bytes.as_flattened_mut().iter_mut().zip(colors) {
            *byte = (color >> 8) as u8;
        }
        *pixels = bytes.map(u32::from_le_bytes);
    }

    #[inline(never)]
    fn blend(&self, pixels: &mut [u32; 4], colors: &[Channels; 4], weights: &[Channels; 4]) {
        let colors = self.colors.apply(colors);
        let weights = self.weights.apply(weights);
        let mut bytes = pixels.map(u32::to_le_bytes);
        for ((byte, color), weight) in bytes.as_flattened_mut().iter_mut().zip(colors).zip(weights)
        {
            *byte = blend::mix(color, weight.min(FULL), *byte);
        }
        *pixels = bytes.map(u32::from_le_bytes);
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
std::thread_local! {
    /// How many ramps the current test has computed.
    pub(crate) static COMPUTED_RAMPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
