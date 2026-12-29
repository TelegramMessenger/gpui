//! Linear gradients, dithered like in the shaders of `gpui_renderer_wgpu`.

use std::cell::{Cell, OnceCell};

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

/// How many pixels of a row look up their colors in a [`Ramp`] at once.
const CHUNK: usize = 256;
/// Chunk size for the cold non-layer translucent fallback before layer ramps initialize.
const COLD_CHUNK: usize = 64;

/// The colors from one stop to the other in equal steps.
pub(crate) enum Ramp {
    /// The bytes of finished pixels for each row and column of [`DITHER`], so that a row only looks
    /// them up.
    Opaque(Box<[[[[u8; 4]; RAMP]; 4]; 4]>),
    Translucent(TranslucentRamp),
}

/// How many pixels a translucent gradient draws before it computes the layers for them. A small one
/// that changes in every frame would take longer to compute them than to draw.
const PIXELS_WITHOUT_LAYERS: usize = 16 * RAMP;

pub(crate) struct TranslucentRamp {
    /// Colors without dithering.
    colors: Box<[Channels; RAMP]>,
    /// How many pixels were drawn from the colors.
    drawn: Cell<usize>,
    layers: OnceCell<Box<LayerRamps>>,
}

/// Separate `source` and pre-multiplied `keep * 257` ramps for power-of-2 indexed lookups.
struct LayerRamps {
    source: [[[Channels; RAMP]; 4]; 4],
    keep257: [[[u32; RAMP]; 4]; 4],
}

impl TranslucentRamp {
    /// The layers for the next `pixels`, if enough were drawn without them.
    fn layers(&self, pixels: usize) -> Option<&LayerRamps> {
        let drawn = self.drawn.get();
        if drawn < PIXELS_WITHOUT_LAYERS {
            self.drawn.set(drawn + pixels);
            return None;
        }
        Some(self.layers.get_or_init(|| self.compute_layers()))
    }

    fn compute_layers(&self) -> Box<LayerRamps> {
        let mut ramps = Box::new(LayerRamps {
            source: [[[Channels::default(); RAMP]; 4]; 4],
            keep257: [[[0; RAMP]; 4]; 4],
        });
        for ((src_ramp, keep_ramp), dither) in ramps
            .source
            .iter_mut()
            .flatten()
            .zip(ramps.keep257.iter_mut().flatten())
            .zip(DITHER.as_flattened())
        {
            let color_offset = dither * 65535.0;
            let (color_more, color_less) = (
                color_offset.max(0.0) as u16,
                (-color_offset).max(0.0) as u16,
            );
            let weight_offset = dither * 1.5 * f32::from(FULL);
            let (weight_more, weight_less) = (
                weight_offset.max(0.0) as u16,
                (-weight_offset).max(0.0) as u16,
            );
            for ((src_out, keep_out), &[b, g, r, alpha]) in src_ramp
                .iter_mut()
                .zip(keep_ramp.iter_mut())
                .zip(self.colors.iter())
            {
                let channels = [
                    b.saturating_add(color_more).saturating_sub(color_less),
                    g.saturating_add(color_more).saturating_sub(color_less),
                    r.saturating_add(color_more).saturating_sub(color_less),
                    u16::MAX,
                ];
                let weight = alpha
                    .saturating_add(weight_more)
                    .saturating_sub(weight_less)
                    .min(FULL);
                let (source, keep) = Layer::weighted(channels, weight).parts();
                *src_out = source;
                *keep_out = u32::from(keep[0]) * 257;
            }
        }
        ramps
    }
}

/// Computed when it is needed.
pub(crate) type LazyRamp = OnceCell<Ramp>;

/// The ramps of the latest diagonal gradients. A box with round corners is drawn in several
/// parts and a large frame in bands, and each of them needs the same ramp again.
pub(crate) type Ramps = Cache<LazyRamp, 9, 64>;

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

    pub(crate) fn has_finite_alpha(&self) -> bool {
        self.is_opaque
            || (self.colors[0][3].is_finite()
                && self.colors[1][3].is_finite()
                && self.stops[0].is_finite()
                && self.stops[1].is_finite()
                && self.center[0].is_finite()
                && self.center[1].is_finite()
                && self.step[0].is_finite()
                && self.step[1].is_finite())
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
        let y_term = (y as f32 + 0.5 - self.center[1]) * self.step[1];
        let [start, end] = self.stops;
        let center_x = self.center[0];
        let step_x = self.step[0];
        match ramp {
            Ramp::Opaque(ramps) => fill_diagonal_opaque(
                row,
                x,
                &ramps[y as usize % 4],
                center_x,
                step_x,
                y_term,
                start,
                end,
            ),
            Ramp::Translucent(ramp) => {
                if let Some(layers) = ramp.layers(row.len()) {
                    let row_idx = y as usize % 4;
                    fill_diagonal_translucent(
                        row,
                        x,
                        &layers.source[row_idx],
                        &layers.keep257[row_idx],
                        center_x,
                        step_x,
                        y_term,
                        start,
                        end,
                    );
                } else {
                    let mut steps = [0; COLD_CHUNK];
                    let mut sources = [Channels::default(); COLD_CHUNK];
                    let mut weights = [0u16; COLD_CHUNK];
                    let dither = Dither::at(x, y);
                    for (pixels, chunk_x) in
                        row.chunks_mut(COLD_CHUNK).zip((x..).step_by(COLD_CHUNK))
                    {
                        let len = pixels.len();
                        let p_first = progress_at(chunk_x as f32, center_x, step_x, y_term);
                        let p_last = progress_at(
                            (chunk_x + len as i32 - 1) as f32,
                            center_x,
                            step_x,
                            y_term,
                        );
                        let chunk_steps = &mut steps[..len];
                        fill_steps(
                            chunk_steps,
                            chunk_x,
                            center_x,
                            step_x,
                            y_term,
                            start,
                            end,
                            p_first,
                            p_last,
                        );
                        look_up_translucent(&mut sources, &mut weights, &ramp.colors, chunk_steps);
                        dither.blend(pixels, &sources, &weights);
                    }
                }
            }
        }
    }

    fn ramp(&self) -> Ramp {
        #[cfg(test)]
        COMPUTED_RAMPS.set(COMPUTED_RAMPS.get() + 1);
        // The channels of opaque pixels only have to be rounded to 8 bits.
        let full = if self.is_opaque { 65280.0 } else { 65535.0 };
        let mut colors = Box::new([Channels::default(); RAMP]);
        for (index, color) in colors.iter_mut().enumerate() {
            let [b, g, r, alpha] = self.color(index as f32 / (RAMP - 1) as f32);
            let [b, g, r] =
                [b, g, r].map(|channel| blend::round(channel.clamp(0.0, 1.0) * full) as u16);
            let fourth = if self.is_opaque {
                u16::MAX
            } else {
                blend::weight(alpha)
            };
            *color = [b, g, r, fourth];
        }
        if !self.is_opaque {
            return Ramp::Translucent(TranslucentRamp {
                colors,
                drawn: Cell::new(0),
                layers: OnceCell::new(),
            });
        }
        let mut ramps = Box::new([[[[0; 4]; RAMP]; 4]; 4]);
        for (ramp, dither) in ramps.iter_mut().flatten().zip(DITHER.as_flattened()) {
            let offset = (dither * full + 128.0) as i32;
            let (more, less) = (offset.max(0) as u16, offset.min(0).unsigned_abs() as u16);
            // Dithering takes so little away that the alpha stays 255.
            for (byte, channel) in ramp
                .as_flattened_mut()
                .iter_mut()
                .zip(colors.as_flattened())
            {
                *byte = (channel.saturating_add(more).saturating_sub(less) >> 8) as u8;
            }
        }
        Ramp::Opaque(ramps)
    }
}

#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn fill_diagonal_opaque(
    row: &mut [u32],
    x: i32,
    row_ramps: &[[[u8; 4]; RAMP]; 4],
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
    end: f32,
) {
    for (pixels, chunk_x) in row.chunks_mut(CHUNK).zip((x..).step_by(CHUNK)) {
        let len = pixels.len();
        let p_first = progress_at(chunk_x as f32, center_x, step_x, y_term);
        let p_last = progress_at((chunk_x + len as i32 - 1) as f32, center_x, step_x, y_term);
        if let Some(step) = uniform_step(p_first, p_last, start, end) {
            let colors = row_ramps
                .each_ref()
                .map(|ramp| u32::from_le_bytes(ramp[step]));
            blend::repeat(pixels, colors, chunk_x as usize % 4);
            continue;
        }
        fill_steps(
            pixels, chunk_x, center_x, step_x, y_term, start, end, p_first, p_last,
        );
        look_up_in_place(pixels, chunk_x, row_ramps);
    }
}

#[expect(clippy::too_many_arguments)]
fn fill_diagonal_translucent(
    row: &mut [u32],
    x: i32,
    row_sources: &[[Channels; RAMP]; 4],
    row_keeps: &[[u32; RAMP]; 4],
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
    end: f32,
) {
    if row.len() <= 32 {
        fill_diagonal_translucent_chunked::<32>(
            row,
            x,
            row_sources,
            row_keeps,
            center_x,
            step_x,
            y_term,
            start,
            end,
        );
    } else if row.len() <= 64 {
        fill_diagonal_translucent_chunked::<64>(
            row,
            x,
            row_sources,
            row_keeps,
            center_x,
            step_x,
            y_term,
            start,
            end,
        );
    } else {
        fill_diagonal_translucent_chunked::<CHUNK>(
            row,
            x,
            row_sources,
            row_keeps,
            center_x,
            step_x,
            y_term,
            start,
            end,
        );
    }
}

#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn fill_diagonal_translucent_chunked<const N: usize>(
    row: &mut [u32],
    x: i32,
    row_sources: &[[Channels; RAMP]; 4],
    row_keeps: &[[u32; RAMP]; 4],
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
    end: f32,
) {
    let mut steps = [0; N];
    for (pixels, chunk_x) in row.chunks_mut(N).zip((x..).step_by(N)) {
        let len = pixels.len();
        let p_first = progress_at(chunk_x as f32, center_x, step_x, y_term);
        let p_last = progress_at((chunk_x + len as i32 - 1) as f32, center_x, step_x, y_term);
        if let Some(step) = uniform_step(p_first, p_last, start, end) {
            let sources = row_sources.each_ref().map(|ramp| ramp[step]);
            let keeps = row_keeps
                .each_ref()
                .map(|ramp| [(ramp[step] / 257) as u16; 4]);
            Pattern::from_channels(sources, keeps, chunk_x as usize % 4).blend(pixels);
            continue;
        }
        let chunk_steps = &mut steps[..len];
        fill_steps(
            chunk_steps,
            chunk_x,
            center_x,
            step_x,
            y_term,
            start,
            end,
            p_first,
            p_last,
        );
        look_up_layers(pixels, chunk_x, row_sources, row_keeps, chunk_steps);
    }
}

/// Replaces ramp step indices stored in `pixels` with the corresponding opaque dithered pixels.
fn look_up_in_place(pixels: &mut [u32], x: i32, ramps: &[[[u8; 4]; RAMP]; 4]) {
    let ramps: [_; 4] = std::array::from_fn(|index| &ramps[(x as usize % 4 + index) % 4]);
    let (blocks, rest) = pixels.as_chunks_mut::<4>();
    for pixels in blocks {
        let [s0, s1, s2, s3] = *pixels;
        *pixels = [
            u32::from_le_bytes(ramps[0][s0 as usize % RAMP]),
            u32::from_le_bytes(ramps[1][s1 as usize % RAMP]),
            u32::from_le_bytes(ramps[2][s2 as usize % RAMP]),
            u32::from_le_bytes(ramps[3][s3 as usize % RAMP]),
        ];
    }
    for (pixel, ramp) in rest.iter_mut().zip(ramps) {
        *pixel = u32::from_le_bytes(ramp[*pixel as usize % RAMP]);
    }
}

#[inline(always)]
fn uniform_step(p_first: f32, p_last: f32, start: f32, end: f32) -> Option<usize> {
    if end > start {
        if p_first <= start && p_last <= start {
            Some(0)
        } else if p_first >= end && p_last >= end {
            Some(RAMP - 1)
        } else {
            None
        }
    } else if p_first >= start && p_last >= start {
        Some(RAMP - 1)
    } else if p_first < start && p_last < start {
        Some(0)
    } else {
        None
    }
}

#[inline(never)]
fn look_up_layers(
    pixels: &mut [u32],
    x: i32,
    sources: &[[Channels; RAMP]; 4],
    keeps: &[[u32; RAMP]; 4],
    steps: &[u32],
) {
    let src_ramps: [_; 4] = std::array::from_fn(|index| &sources[(x as usize % 4 + index) % 4]);
    let keep_ramps: [_; 4] = std::array::from_fn(|index| &keeps[(x as usize % 4 + index) % 4]);
    let (pixel_blocks, pixel_rest) = pixels.as_chunks_mut::<4>();
    let (step_blocks, step_rest) = steps.as_chunks::<4>();
    for (pixels, steps) in pixel_blocks.iter_mut().zip(step_blocks) {
        let i0 = steps[0] as usize % RAMP;
        let i1 = steps[1] as usize % RAMP;
        let i2 = steps[2] as usize % RAMP;
        let i3 = steps[3] as usize % RAMP;
        let s0 = &src_ramps[0][i0];
        let s1 = &src_ramps[1][i1];
        let s2 = &src_ramps[2][i2];
        let s3 = &src_ramps[3][i3];
        let s = [
            [s0[0], s0[1], s0[2], s0[3]],
            [s1[0], s1[1], s1[2], s1[3]],
            [s2[0], s2[1], s2[2], s2[3]],
            [s3[0], s3[1], s3[2], s3[3]],
        ];
        let k = [
            [keep_ramps[0][i0]; 4],
            [keep_ramps[1][i1]; 4],
            [keep_ramps[2][i2]; 4],
            [keep_ramps[3][i3]; 4],
        ];
        blend::blend_four_layers_257(pixels, &s, &k);
    }
    if !pixel_rest.is_empty() {
        for (i, pixel) in pixel_rest.iter_mut().enumerate() {
            let idx = step_rest[i] as usize % RAMP;
            let src = src_ramps[i][idx];
            let k = keep_ramps[i][idx];
            let mut bytes = pixel.to_le_bytes();
            for (byte, s) in bytes.iter_mut().zip(src) {
                *byte = ((s + ((u32::from(*byte) * k) >> 16) as u16) >> 8) as u8;
            }
            *pixel = u32::from_le_bytes(bytes);
        }
    }
}

fn look_up_translucent(
    colors: &mut [Channels; COLD_CHUNK],
    weights: &mut [u16; COLD_CHUNK],
    ramp: &[Channels; RAMP],
    steps: &[u32],
) {
    let n = steps.len();
    for (color, step) in colors[..n].iter_mut().zip(steps) {
        *color = ramp[*step as usize % RAMP];
    }
    for (weight, color) in weights[..n].iter_mut().zip(&mut colors[..n]) {
        *weight = color[3];
        color[3] = u16::MAX;
    }
}

#[inline(always)]
fn progress_at(x: f32, center_x: f32, step_x: f32, y_term: f32) -> f32 {
    (0.5 + (x + 0.5 - center_x) * step_x) + y_term
}

/// Computes ramp indices for a chunk with row-invariant stop math hoisted out of the loop.
///
/// Each branch processes four-lane blocks in its own loop so LLVM emits SSE2/NEON vectors.
#[inline(never)]
fn fill_steps(
    steps: &mut [u32],
    x: i32,
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
    end: f32,
    p_first: f32,
    p_last: f32,
) {
    let len = steps.len();
    let (blocks, rest) = steps.as_chunks_mut::<4>();
    let rest_x = x + (blocks.len() * 4) as i32;
    let exact_xf = x
        .checked_add(len as i32)
        .is_some_and(|_| x.unsigned_abs() < (1 << 22));
    if end > start {
        if p_first <= start && p_last <= start {
            steps.fill(0);
            return;
        }
        if p_first >= end && p_last >= end {
            steps.fill((RAMP - 1) as u32);
            return;
        }
        let interior = p_first > start && p_first < end && p_last > start && p_last < end;
        if exact_xf {
            if start == 0.0 && end == 1.0 {
                if interior {
                    fill_steps_unit_noclamp(blocks, x, center_x, step_x, y_term);
                } else {
                    fill_steps_unit(blocks, x, center_x, step_x, y_term);
                }
            } else {
                let span = end - start;
                if interior && span.is_finite() {
                    fill_steps_span_noclamp(blocks, x, center_x, step_x, y_term, start, span);
                } else {
                    fill_steps_span(blocks, x, center_x, step_x, y_term, start, span);
                }
            }
        } else {
            fill_steps_tail(
                blocks.as_flattened_mut(),
                x,
                center_x,
                step_x,
                y_term,
                start,
                end,
            );
        }
    } else if p_first >= start && p_last >= start {
        steps.fill((RAMP - 1) as u32);
        return;
    } else if p_first < start && p_last < start {
        steps.fill(0);
        return;
    } else if exact_xf {
        fill_steps_hard(blocks, x, center_x, step_x, y_term, start);
    } else {
        fill_steps_tail(
            blocks.as_flattened_mut(),
            x,
            center_x,
            step_x,
            y_term,
            start,
            end,
        );
    }
    if !rest.is_empty() {
        fill_steps_tail(rest, rest_x, center_x, step_x, y_term, start, end);
    }
}

#[inline(never)]
fn fill_steps_unit_noclamp(
    steps: &mut [[u32; 4]],
    x: i32,
    center_x: f32,
    step_x: f32,
    y_term: f32,
) {
    const LAST: f32 = (RAMP - 1) as f32;
    let mut xf = [x as f32, (x + 1) as f32, (x + 2) as f32, (x + 3) as f32];
    for block in steps {
        for i in 0..4 {
            block[i] = blend::round(progress_at(xf[i], center_x, step_x, y_term) * LAST);
            xf[i] += 4.0;
        }
    }
}

#[inline(never)]
fn fill_steps_unit(steps: &mut [[u32; 4]], x: i32, center_x: f32, step_x: f32, y_term: f32) {
    const LAST: f32 = (RAMP - 1) as f32;
    let mut xf = [x as f32, (x + 1) as f32, (x + 2) as f32, (x + 3) as f32];
    for block in steps {
        for i in 0..4 {
            let p = progress_at(xf[i], center_x, step_x, y_term);
            block[i] = blend::round(p.clamp(0.0, 1.0) * LAST);
            xf[i] += 4.0;
        }
    }
}

#[inline(never)]
fn fill_steps_span_noclamp(
    steps: &mut [[u32; 4]],
    x: i32,
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
    span: f32,
) {
    const LAST: f32 = (RAMP - 1) as f32;
    let mut xf = [x as f32, (x + 1) as f32, (x + 2) as f32, (x + 3) as f32];
    for block in steps {
        for i in 0..4 {
            let p = progress_at(xf[i], center_x, step_x, y_term);
            block[i] = blend::round(((p - start) / span) * LAST);
            xf[i] += 4.0;
        }
    }
}

#[inline(never)]
fn fill_steps_span(
    steps: &mut [[u32; 4]],
    x: i32,
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
    span: f32,
) {
    const LAST: f32 = (RAMP - 1) as f32;
    let mut xf = [x as f32, (x + 1) as f32, (x + 2) as f32, (x + 3) as f32];
    for block in steps {
        for i in 0..4 {
            let p = progress_at(xf[i], center_x, step_x, y_term);
            block[i] = blend::round(((p - start) / span).clamp(0.0, 1.0) * LAST);
            xf[i] += 4.0;
        }
    }
}

#[inline(never)]
fn fill_steps_hard(
    steps: &mut [[u32; 4]],
    x: i32,
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
) {
    const LAST: u32 = (RAMP - 1) as u32;
    for (k, block) in steps.iter_mut().enumerate() {
        let base_x = x + (k as i32) * 4;
        for (i, step) in block.iter_mut().enumerate() {
            let p = (0.5 + ((base_x + i as i32) as f32 + 0.5 - center_x) * step_x) + y_term;
            *step = if p >= start { LAST } else { 0 };
        }
    }
}

#[inline(never)]
fn fill_steps_tail(
    steps: &mut [u32],
    x: i32,
    center_x: f32,
    step_x: f32,
    y_term: f32,
    start: f32,
    end: f32,
) {
    const LAST: f32 = (RAMP - 1) as f32;
    for (i, step) in steps.iter_mut().enumerate() {
        let p = (0.5 + ((x + i as i32) as f32 + 0.5 - center_x) * step_x) + y_term;
        let mix = if end > start {
            ((p - start) / (end - start)).clamp(0.0, 1.0)
        } else if p >= start {
            1.0
        } else {
            0.0
        };
        *step = blend::round(mix * LAST);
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

/// What dithering changes in four neighboring pixels of a translucent gradient.
#[derive(Clone, Copy)]
struct Dither {
    colors: Offsets,
    weights: Offsets,
}

/// What to add to channels and to subtract from them. One of both is always zero, but no channel
/// can leave its range this way.
#[derive(Clone, Copy)]
struct Offsets {
    add: [Channels; 4],
    subtract: [Channels; 4],
}

impl Offsets {
    const NONE: Self = Self {
        add: [[0; 4]; 4],
        subtract: [[0; 4]; 4],
    };

    const fn set(&mut self, pixel: usize, channel: usize, offset: f32) {
        self.add[pixel][channel] = offset.max(0.0) as u16;
        self.subtract[pixel][channel] = (-offset).max(0.0) as u16;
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
    const fn new(x: usize, y: usize) -> Self {
        let mut changes = Self {
            colors: Offsets::NONE,
            weights: Offsets::NONE,
        };
        let mut pixel = 0;
        while pixel < 4 {
            let dither = DITHER[y][(x + pixel) % 4];
            let mut channel = 0;
            while channel < 4 {
                if channel < 3 {
                    changes.colors.set(pixel, channel, dither * 65535.0);
                }
                changes
                    .weights
                    .set(pixel, channel, dither * 1.5 * FULL as f32);
                channel += 1;
            }
            pixel += 1;
        }
        changes
    }

    /// Every [`Dither`] by row and by first column.
    const fn all() -> [[Self; 4]; 4] {
        let mut all = [[Self::new(0, 0); 4]; 4];
        let mut index = 0;
        while index < 16 {
            let (x, y) = (index % 4, index / 4);
            all[y][x] = Self::new(x, y);
            index += 1;
        }
        all
    }

    /// What changes in the pixels from column `x` on. Short rows would take longer to compute this
    /// than to draw.
    fn at(x: i32, y: i32) -> &'static Self {
        static ALL: [[Dither; 4]; 4] = Dither::all();
        &ALL[y as usize % 4][x as usize % 4]
    }

    // Not inlined for the same reason as `blend::blend_weighted`. A loop over blocks of four pixels
    // would be vectorized across the blocks, which takes several times as long on ARM.

    #[inline(never)]
    fn blend(
        &self,
        pixels: &mut [u32],
        colors: &[Channels; COLD_CHUNK],
        weights: &[u16; COLD_CHUNK],
    ) {
        let layers = colors.as_chunks().0.iter().zip(weights.as_chunks::<4>().0);
        for (first, (colors, weights)) in (0..pixels.len()).step_by(4).zip(layers) {
            let colors = self.colors.apply(colors);
            let weights = self.weights.apply(&weights.map(|weight| [weight; 4]));
            with_four(pixels, first, |pixels| {
                let mut bytes = pixels.map(u32::to_le_bytes);
                for ((byte, color), weight) in
                    bytes.as_flattened_mut().iter_mut().zip(colors).zip(weights)
                {
                    *byte = blend::mix(color, weight.min(FULL), *byte);
                }
                *pixels = bytes.map(u32::from_le_bytes);
            });
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    /// What a pixel of a diagonal gradient shows over `below`, computed on its own.
    fn expected(gradient: &Gradient<'_>, x: i32, y: i32, below: u32) -> u32 {
        let last = (RAMP - 1) as f32;
        let step = blend::round(gradient.mix(x, y) * last);
        let color = gradient.color(step as f32 / last);
        let dither = DITHER[y as usize % 4][x as usize % 4];
        let shift = |channel: u32, offset: f32| {
            (channel as i32 + offset as i32).clamp(0, i32::from(u16::MAX)) as u16
        };
        let mut bytes = below.to_le_bytes();
        for (byte, channel) in bytes.iter_mut().zip(&color[..3]) {
            let channel = channel.clamp(0.0, 1.0);
            *byte = if gradient.is_opaque {
                let channel = blend::round(channel * 65280.0);
                (shift(channel, dither * 65280.0 + 128.0) >> 8) as u8
            } else {
                let channel = blend::round(channel * 65535.0);
                let weight = weight_of(color[3], dither);
                blend::mix(shift(channel, dither * 65535.0), weight, *byte)
            };
        }
        bytes[3] = if gradient.is_opaque {
            255
        } else {
            blend::mix(u16::MAX, weight_of(color[3], dither), bytes[3])
        };
        u32::from_le_bytes(bytes)
    }

    fn weight_of(alpha: f32, dither: f32) -> u16 {
        let offset = (dither * 1.5 * f32::from(FULL)) as i32;
        (i32::from(blend::weight(alpha)) + offset).clamp(0, i32::from(FULL)) as u16
    }

    #[test]
    fn rows_of_diagonal_gradients_match_single_pixels() {
        let mut seed = 0x5eed_u64;
        let mut below = |limit: u32| {
            seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (seed >> 32) as u32 % limit
        };
        for case in 0..2000 {
            let is_opaque = case % 2 == 0;
            let mut color = || -> Color {
                let mut color = [0; 4].map(|_| below(5) as f32 / 4.0);
                if is_opaque {
                    color[3] = 1.0;
                }
                color
            };
            let colors = [color(), color()];
            // Some stops are equal, reversed or outside of the gradient line.
            let stops = [0; 2].map(|_| below(7) as f32 / 4.0 - 0.25);
            let color_space = [ColorSpace::Srgb, ColorSpace::Oklab][below(2) as usize];
            let mut length = |most: u32| (below(most * 4) as f32 / 4.0 + 0.25).into();
            let bounds = Bounds {
                origin: point(length(50), length(50)),
                size: size(length(300), length(300)),
            };
            // Never a multiple of 90 degrees.
            let angle = below(4) as f32 * 90.0 + 1.0 + below(89) as f32;
            let stops = [(colors[0], stops[0]), (colors[1], stops[1])];
            let mut ramps = Ramps::default();
            let gradient = Gradient::new(angle, stops, color_space, &bounds, &mut ramps);
            let Direction::Diagonal(ramp) = gradient.direction else {
                panic!("{angle} degrees aren't diagonal");
            };

            let (x, y) = (below(300) as i32, below(300) as i32);
            let length = below(3 * CHUNK as u32);
            let mut row: Vec<u32> = (0..length).map(|_| below(u32::MAX)).collect();
            let expected: Vec<u32> = (row.iter().zip(x..))
                .map(|(&pixel, x)| expected(&gradient, x, y, pixel))
                .collect();
            gradient.fill_diagonal(ramp, &mut row, x, y);
            assert!(
                row == expected,
                "{length} pixels from ({x}, {y}), {angle} degrees, stops {stops:?}"
            );
        }
    }

    #[test]
    fn twenty_distinct_diagonal_gradients_stay_cached() {
        let bounds = Bounds {
            origin: point(0.0.into(), 0.0.into()),
            size: size(64.0.into(), 64.0.into()),
        };
        let mut ramps = Ramps::default();
        let mut row = [0u32; 16];
        COMPUTED_RAMPS.set(0);
        for pass in 0..2 {
            for i in 0..20u32 {
                let c0 = blend::color(gpui::rgb(0x203040 + i * 0x050703).into());
                let c1 = blend::color(gpui::rgb(0x80a0c0 - i * 0x030502).into());
                let gradient = Gradient::new(
                    135.0,
                    [(c0, 0.0), (c1, 1.0)],
                    ColorSpace::Oklab,
                    &bounds,
                    &mut ramps,
                );
                let Direction::Diagonal(ramp) = gradient.direction else {
                    panic!("expected diagonal gradient");
                };
                gradient.fill_diagonal(ramp, &mut row, 0, 0);
            }
            assert_eq!(COMPUTED_RAMPS.get(), 20, "recomputed on pass {pass}");
        }
    }

    #[test]
    fn diagonal_fast_paths_match_single_pixels_across_edges() {
        let verify = |gradient: &Gradient<'_>, x: i32, y: i32, len: usize| {
            let Direction::Diagonal(ramp) = gradient.direction else {
                panic!("expected diagonal gradient");
            };
            let mut seed = 0x9e37_79b9_u64 ^ (len as u64) ^ ((x as u64) << 16);
            let mut row: Vec<u32> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
                    (seed >> 32) as u32
                })
                .collect();
            let want: Vec<u32> = row
                .iter()
                .zip(x..)
                .map(|(&below, px)| expected(gradient, px, y, below))
                .collect();
            gradient.fill_diagonal(ramp, &mut row, x, y);
            assert_eq!(row, want, "x={x} y={y} len={len}");
        };

        let bounds = Bounds {
            origin: point(0.0.into(), 0.0.into()),
            size: size(256.0.into(), 256.0.into()),
        };
        let cases = [
            (37.0, 0.0, 1.0, 1.0, ColorSpace::Srgb),
            (135.0, 0.15, 0.85, 1.0, ColorSpace::Srgb),
            (225.0, 0.35, 0.65, 1.0, ColorSpace::Oklab),
            (45.0, 0.5, 0.5, 1.0, ColorSpace::Srgb),
            (215.0, 0.7, 0.3, 1.0, ColorSpace::Oklab),
            (30.0, -0.2, 1.2, 1.0, ColorSpace::Srgb),
            (63.0, 0.0, 1.0, 0.45, ColorSpace::Srgb),
            (143.0, 0.15, 0.85, 0.999, ColorSpace::Oklab),
            (310.0, 0.35, 0.65, 0.001, ColorSpace::Srgb),
            (120.0, 0.5, 0.5, 0.5, ColorSpace::Srgb),
        ];
        for (angle, start, end, alpha, color_space) in cases {
            let mut ramps = Ramps::default();
            let gradient = Gradient::new(
                angle,
                [
                    ([0.1, 0.8, 0.3, alpha], start),
                    ([0.9, 0.2, 0.7, alpha], end),
                ],
                color_space,
                &bounds,
                &mut ramps,
            );
            for len in [0, 1, 2, 3, 4, 5, 63, 64, 65, 191] {
                for x in [-5, -1, 0, 1, 2, 3] {
                    for y in [0, 1, 2, 3, 127] {
                        verify(&gradient, x, y, len);
                    }
                }
            }
        }

        let far_bounds = Bounds {
            origin: point(((1 << 22) as f32).into(), 0.0.into()),
            size: size(256.0.into(), 256.0.into()),
        };
        let mut ramps = Ramps::default();
        let far = Gradient::new(
            45.0,
            [([0.0, 0.3, 0.9, 1.0], 0.0), ([0.9, 0.7, 0.1, 1.0], 1.0)],
            ColorSpace::Srgb,
            &far_bounds,
            &mut ramps,
        );
        verify(&far, 1 << 22, 10, 131);
    }

    #[test]
    fn translucent_diagonal_uniform_and_mixed_chunks_match_single_pixels() {
        let bounds = Bounds {
            origin: point(0.0.into(), 0.0.into()),
            size: size(256.0.into(), 256.0.into()),
        };
        let dst_alphas = [0u8, 1, 127, 128, 254, 255];
        let alpha_pairs = [
            (0.0, 0.0),
            (0.001, 0.001),
            (0.25, 0.75),
            (0.5, 0.5),
            (0.999, 0.999),
            (0.4, 1.0),
            (1.0, 0.0),
        ];
        let angles = [20.0, 70.0, 110.0, 160.0, 200.0, 250.0, 290.0, 340.0];
        let stop_pairs = [(-0.2, 1.2), (0.3, 0.7), (0.5, 0.5), (0.7, 0.3), (0.0, 0.0)];
        for (idx, &(a0, a1)) in alpha_pairs.iter().enumerate() {
            let color_space = if idx % 2 == 0 {
                ColorSpace::Srgb
            } else {
                ColorSpace::Oklab
            };
            let angle = angles[idx % angles.len()];
            for &(start, end) in &stop_pairs {
                let mut ramps = Ramps::default();
                let gradient = Gradient::new(
                    angle,
                    [
                        ([0.15, 0.65, 0.92, a0], start),
                        ([0.95, 0.25, 0.12, a1], end),
                    ],
                    color_space,
                    &bounds,
                    &mut ramps,
                );
                assert!(!gradient.is_opaque || (a0 >= 1.0 && a1 >= 1.0));
                let Direction::Diagonal(ramp) = gradient.direction else {
                    panic!("expected diagonal gradient");
                };
                for x in [-3_i32, -1, 0, 1, 2, 3] {
                    for y in [0, 1, 2, 3, 19] {
                        for len in [1, 2, 3, 4, 5, 63, 64, 65, 191, 257] {
                            let mut row: Vec<u32> = (0..len)
                                .map(|i| {
                                    let b = ((i * 37 + idx * 13) & 255) as u8;
                                    let g = ((i * 73 + y as usize * 19) & 255) as u8;
                                    let r = ((i * 11 + x.rem_euclid(4) as usize * 53) & 255) as u8;
                                    let a = dst_alphas[i % dst_alphas.len()];
                                    u32::from_le_bytes([b, g, r, a])
                                })
                                .collect();
                            let want: Vec<u32> = row
                                .iter()
                                .zip(x..)
                                .map(|(&below, px)| expected(&gradient, px, y, below))
                                .collect();
                            gradient.fill_diagonal(ramp, &mut row, x, y);
                            assert_eq!(
                                row, want,
                                "a=({a0},{a1}) angle={angle} stops=({start},{end}) x={x} y={y} len={len}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn small_translucent_gradients_compute_no_layers() {
        let bounds = Bounds {
            origin: point(0.0.into(), 0.0.into()),
            size: size(64.0.into(), 64.0.into()),
        };
        let mut ramps = Ramps::default();
        let colors = [([0.2, 0.4, 0.8, 0.5], 0.0), ([0.9, 0.3, 0.1, 0.75], 1.0)];
        let gradient = Gradient::new(45.0, colors, ColorSpace::Srgb, &bounds, &mut ramps);
        let Direction::Diagonal(ramp) = gradient.direction else {
            panic!("expected diagonal gradient");
        };
        let mut pictures = Vec::new();
        for picture in 0..6 {
            let mut pixels = vec![0x80_40_60_80_u32; 64 * 64];
            for (row, y) in pixels.chunks_mut(64).zip(0..) {
                gradient.fill_diagonal(ramp, row, 0, y);
            }
            let Some(Ramp::Translucent(ramp)) = ramp.get() else {
                panic!("expected a translucent ramp");
            };
            let has_drawn_enough = picture * 64 * 64 >= PIXELS_WITHOUT_LAYERS;
            assert_eq!(ramp.layers.get().is_some(), has_drawn_enough);
            pictures.push(pixels);
        }
        assert!(pictures.iter().all(|picture| *picture == pictures[0]));
    }

    #[test]
    fn translucent_diagonal_ramps_are_computed_once() {
        let bounds = Bounds {
            origin: point(0.0.into(), 0.0.into()),
            size: size(256.0.into(), 256.0.into()),
        };
        let mut ramps = Ramps::default();
        let mut row = [0x80_40_60_80_u32; 128];
        COMPUTED_RAMPS.set(0);
        for _ in 0..3 {
            let gradient = Gradient::new(
                135.0,
                [([0.2, 0.4, 0.8, 0.5], 0.25), ([0.9, 0.3, 0.1, 0.75], 0.75)],
                ColorSpace::Oklab,
                &bounds,
                &mut ramps,
            );
            let Direction::Diagonal(ramp) = gradient.direction else {
                panic!("expected diagonal gradient");
            };
            for y in 0..8 {
                gradient.fill_diagonal(ramp, &mut row, 0, y);
            }
        }
        assert_eq!(COMPUTED_RAMPS.get(), 1);
    }

    #[test]
    fn diagonal_translucent_chunk_tiers_match_single_pixels() {
        let bounds = Bounds {
            origin: point(0.0.into(), 0.0.into()),
            size: size(600.0.into(), 600.0.into()),
        };
        let mut ramps = Ramps::default();
        let gradient = Gradient::new(
            127.0,
            [
                ([0.12, 0.71, 0.93, 0.42], 0.1),
                ([0.94, 0.22, 0.18, 0.83], 0.9),
            ],
            ColorSpace::Oklab,
            &bounds,
            &mut ramps,
        );
        let Direction::Diagonal(ramp) = gradient.direction else {
            panic!("expected diagonal gradient");
        };
        // Exercise both cold (before layers are materialized) and warm (split source + keep257
        // LayerRamps) paths across all 32 / 64 / 256 chunk tier boundaries.
        let lengths: [usize; 14] = [0, 1, 15, 31, 32, 33, 63, 64, 65, 128, 255, 256, 257, 513];
        for pass in 0..2 {
            if pass == 1 {
                let mut warm = vec![0x80_40_60_80_u32; 256];
                for y in 0..80 {
                    gradient.fill_diagonal(ramp, &mut warm, 0, y);
                }
                let Some(Ramp::Translucent(translucent)) = ramp.get() else {
                    panic!("expected translucent ramp");
                };
                assert!(translucent.layers.get().is_some());
            }
            for &len in &lengths {
                for x in [-1, 0, 1, 3] {
                    let y = (len as i32 + pass) & 7;
                    let mut row: Vec<u32> = (0..len)
                        .map(|i| {
                            u32::from_le_bytes([
                                (i * 29 + 7) as u8,
                                (i * 53 + 11) as u8,
                                (i * 97 + 19) as u8,
                                (i * 13 + 200) as u8,
                            ])
                        })
                        .collect();
                    let want: Vec<u32> = row
                        .iter()
                        .zip(x..)
                        .map(|(&below, px)| expected(&gradient, px, y, below))
                        .collect();
                    gradient.fill_diagonal(ramp, &mut row, x, y);
                    assert_eq!(row, want, "pass={pass} len={len} x={x} y={y}");
                }
            }
        }
    }
}
