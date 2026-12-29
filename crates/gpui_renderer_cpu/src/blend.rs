//! Blending with 16 bits per channel, so that a blend only rounds its result.
//!
//! The loops handle four or sixteen pixels at a time and widen bytes the way they do because
//! compilers turn that into good SIMD code for baseline x86-64 and aarch64.

use gpui::{Hsla, Rgba};

/// Blue, green, red and alpha between 0 and 1. The color isn't multiplied by alpha.
pub(crate) type Color = [f32; 4];

/// The same channels with 16 bits each.
pub(crate) type Channels = [u16; 4];

/// The weight of a color that hides what is under it.
///
/// A byte is widened by repeating it. The upper half of its product with a weight is then the
/// weighted channel with 8 bits after the point: `0xffff * FULL >> 16 == 255 << 8`.
pub(crate) const FULL: u16 = 0xff01;

/// Rounds a channel with 8 bits after the point, and adds what two products lose on average.
pub(crate) const ROUND: u16 = 0x80 + 1;

/// How many pixels a [`Pattern`] repeats.
const PATTERN: usize = 4;

pub(crate) fn color(color: Hsla) -> Color {
    let Rgba { r, g, b, a } = color.into();
    [b, g, r, a].map(|channel| channel.clamp(0.0, 1.0))
}

/// The pixel of a color, regardless of its alpha.
pub(crate) fn opaque_pixel([b, g, r, _]: Color) -> u32 {
    let [b, g, r] = [b, g, r].map(|channel| round(channel * 255.0));
    0xff00_0000 | r << 16 | g << 8 | b
}

/// The channels to blend by weight. The weight already includes the color's alpha.
pub(crate) fn channels([b, g, r, _]: Color) -> Channels {
    [b, g, r, 1.0].map(|channel| round(channel * 65535.0) as u16)
}

#[inline(always)]
pub(crate) fn weight(alpha: f32) -> u16 {
    round(alpha * f32::from(FULL)) as u16
}

/// Rounds a number between 0 and 2^23. Adding 2^23 rounds it and leaves the result in the lowest
/// bits, which compilers do for four numbers at once. A cast also has to check for numbers that
/// are too large.
#[inline(always)]
pub(crate) fn round(number: f32) -> u32 {
    const OFFSET: u32 = 1 << 23;
    (number + OFFSET as f32).to_bits() % OFFSET
}

#[inline(always)]
pub(crate) fn upper_half(a: u16, b: u16) -> u16 {
    ((u32::from(a) * u32::from(b)) >> 16) as u16
}

/// Repeats a byte. Multiplying it by 257 does the same, but LLVM would merge that with the
/// multiplication that follows, which then takes 32 bits per channel.
#[inline(always)]
pub(crate) fn widen(byte: u8) -> u16 {
    u16::from_le_bytes([byte, byte])
}

/// Adds up two weighted channels. The light of a premultiplied picture can go above its alpha,
/// so the sum stops at white.
#[inline(always)]
pub(crate) fn add(one: u16, other: u16) -> u8 {
    (one.saturating_add(other).saturating_add(ROUND) >> 8) as u8
}

/// Blends a color over a byte.
#[inline(always)]
pub(crate) fn mix(color: u16, weight: u16, byte: u8) -> u8 {
    add(
        upper_half(color, weight),
        upper_half(widen(byte), FULL - weight),
    )
}

/// A pixel that is ready to be blended over others.
#[derive(Clone, Copy, Default)]
pub(crate) struct Layer {
    /// The channels multiplied by alpha, with 8 bits after the point and rounded.
    source: Channels,
    /// The weight of what is under the layer.
    keep: u16,
}

impl Layer {
    pub(crate) fn new([b, g, r, a]: Color) -> Self {
        Self {
            source: [b * a, g * a, r * a, a].map(|channel| (channel * 65280.0 + 1.0) as u16 + 0x80),
            keep: FULL - weight(a),
        }
    }

    /// A layer that looks the same as with [`blend_mask`].
    pub(crate) fn weighted(channels: Channels, weight: u16) -> Self {
        Self {
            source: channels.map(|channel| upper_half(channel, weight) + ROUND),
            keep: FULL - weight,
        }
    }

    #[inline(always)]
    pub(crate) fn parts(self) -> (Channels, Channels) {
        (self.source, [self.keep; 4])
    }

    #[inline(always)]
    pub(crate) fn source(self) -> Channels {
        self.source
    }

    #[inline(always)]
    pub(crate) fn keep257(self) -> u32 {
        u32::from(self.keep) * 257
    }
}

/// Layers that repeat along a row.
pub(crate) struct Pattern {
    source: [Channels; PATTERN],
    keep: [Channels; PATTERN],
}

impl Pattern {
    /// Repeats `layers`, starting with the one at `first`.
    pub(crate) fn new<const N: usize>(layers: [Layer; N], first: usize) -> Self {
        const { assert!(PATTERN.is_multiple_of(N)) }
        let layer = |index: usize| layers[(first + index) % N];
        Self {
            source: std::array::from_fn(|index| layer(index).source),
            keep: std::array::from_fn(|index| [layer(index).keep; 4]),
        }
    }

    /// Repeats pre-expanded `(source, keep)` channel arrays, starting with `first`.
    pub(crate) fn from_channels(
        source: [Channels; PATTERN],
        keep: [Channels; PATTERN],
        first: usize,
    ) -> Self {
        Self {
            source: std::array::from_fn(|index| source[(first + index) % PATTERN]),
            keep: std::array::from_fn(|index| keep[(first + index) % PATTERN]),
        }
    }

    #[inline(never)]
    pub(crate) fn blend(&self, row: &mut [u32]) {
        let source = self.source;
        let keep257: [[u32; 4]; 4] = self.keep.map(|k| k.map(|v| u32::from(v) * 257));
        let (quads, rest) = row.as_chunks_mut::<16>();
        for chunk in quads {
            for pixels in chunk.as_chunks_mut::<4>().0 {
                blend_four_layers_257(pixels, &source, &keep257);
            }
        }
        let (blocks, tail) = rest.as_chunks_mut::<4>();
        for pixels in blocks {
            blend_four_layers_257(pixels, &source, &keep257);
        }
        for ((pixel, source), keep) in tail.iter_mut().zip(&source).zip(&self.keep) {
            blend_layers(std::array::from_mut(pixel), &[*source], &[*keep]);
        }
    }
}

/// One color for many pixels.
pub(crate) enum Wash {
    Nothing,
    Opaque(u32),
    Translucent(Layer),
}

impl Wash {
    pub(crate) fn new(color: Color) -> Self {
        let [.., alpha] = color;
        if alpha <= 0.0 {
            Self::Nothing
        } else if alpha >= 1.0 {
            Self::Opaque(opaque_pixel(color))
        } else {
            Self::Translucent(Layer::new(color))
        }
    }

    pub(crate) fn blend(&self, row: &mut [u32]) {
        match self {
            Self::Nothing => {}
            Self::Opaque(pixel) => fill(row, *pixel),
            Self::Translucent(layer) => blend_uniform_layer(row, *layer),
        }
    }
}

#[inline(always)]
pub(crate) fn blend_four_layers_257(
    pixels: &mut [u32; 4],
    source: &[Channels; 4],
    keep257: &[[u32; 4]; 4],
) {
    let mut bytes = pixels.map(u32::to_le_bytes);
    for ((byte, source), keep) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(source.as_flattened())
        .zip(keep257.as_flattened())
    {
        *byte = ((source + ((u32::from(*byte) * *keep) >> 16) as u16) >> 8) as u8;
    }
    *pixels = bytes.map(u32::from_le_bytes);
}

#[inline(never)]
pub(crate) fn blend_uniform_layer(row: &mut [u32], layer: Layer) {
    let source = [layer.source; 4];
    let keep257 = [[u32::from(layer.keep) * 257; 4]; 4];
    let (quads, rest) = row.as_chunks_mut::<16>();
    for chunk in quads {
        for pixels in chunk.as_chunks_mut::<4>().0 {
            blend_four_layers_257(pixels, &source, &keep257);
        }
    }
    let (blocks, tail) = rest.as_chunks_mut::<4>();
    for pixels in blocks {
        blend_four_layers_257(pixels, &source, &keep257);
    }
    for pixel in tail {
        blend_layers(
            std::array::from_mut(pixel),
            &[layer.source],
            &[[layer.keep; 4]],
        );
    }
}

#[cfg(test)]
#[inline(always)]
pub(crate) fn blend_four_uniform_layer(pixels: &mut [u32; 4], layer: Layer) {
    blend_layers(pixels, &[layer.source; 4], &[[layer.keep; 4]; 4]);
}

#[inline(always)]
pub(crate) fn blend_four_layers(
    pixels: &mut [u32; 4],
    source: &[Channels; 4],
    keep: &[Channels; 4],
) {
    blend_layers(pixels, source, keep);
}

/// Repeats four pixels along a row, starting with the one at `first`.
pub(crate) fn repeat(row: &mut [u32], pixels: [u32; 4], first: usize) {
    let pixels: [u32; 4] = std::array::from_fn(|index| pixels[(first + index) % 4]);
    let (blocks, rest) = row.as_chunks_mut::<32>();
    for block in blocks {
        for four in block.as_chunks_mut().0 {
            *four = pixels;
        }
    }
    for (pixel, repeated) in rest.iter_mut().zip(pixels.iter().cycle()) {
        *pixel = *repeated;
    }
}

/// Like [`slice::fill`], which LLVM only does for eight pixels at a time.
pub(crate) fn fill(row: &mut [u32], pixel: u32) {
    let (blocks, rest) = row.as_chunks_mut::<32>();
    for block in blocks {
        *block = [pixel; 32];
    }
    rest.fill(pixel);
}

/// Layers that differ from pixel to pixel.
#[derive(Default)]
pub(crate) struct Layers {
    source: Vec<Channels>,
    keep257: Vec<u32>,
}

impl Layers {
    pub(crate) fn push(&mut self, layer: Layer) {
        self.source.push(layer.source);
        self.keep257.push(layer.keep257());
    }

    /// Replaces the layers by `color`, each as strong as `strengths` say, where `u16::MAX` is the
    /// full color. They look the same as with [`blend_mask`].
    pub(crate) fn replace(&mut self, color: Color, strengths: &[u16]) {
        let (channels, alpha) = (channels(color), weight(color[3]));
        self.source.clear();
        self.keep257.clear();
        self.source.reserve(strengths.len());
        self.keep257.reserve(strengths.len());
        for &strength in strengths {
            let w = upper_half(strength, alpha);
            self.source
                .push(channels.map(|channel| upper_half(channel, w) + ROUND));
            self.keep257.push(u32::from(FULL - w) * 257);
        }
    }

    /// Blends the layers from the one at `first` on over a row.
    pub(crate) fn blend(&self, row: &mut [u32], first: usize) {
        blend_row(row, &self.source[first..], &self.keep257[first..]);
    }
}

pub(crate) fn blend_row(row: &mut [u32], source: &[Channels], keep257: &[u32]) {
    let (source, keep257) = (&source[..row.len()], &keep257[..row.len()]);
    let (blocks, rest) = row.as_chunks_mut::<4>();
    let (sources, rest_source) = source.as_chunks::<4>();
    let (keeps, rest_keep) = keep257.as_chunks::<4>();
    for ((pixels, source), keep) in blocks.iter_mut().zip(sources).zip(keeps) {
        let k = [[keep[0]; 4], [keep[1]; 4], [keep[2]; 4], [keep[3]; 4]];
        blend_four_layers_257(pixels, source, &k);
    }
    for ((pixel, source), &keep) in rest.iter_mut().zip(rest_source).zip(rest_keep) {
        let bytes = pixel.to_le_bytes();
        let out = [
            ((source[0] + ((u32::from(bytes[0]) * keep) >> 16) as u16) >> 8) as u8,
            ((source[1] + ((u32::from(bytes[1]) * keep) >> 16) as u16) >> 8) as u8,
            ((source[2] + ((u32::from(bytes[2]) * keep) >> 16) as u16) >> 8) as u8,
            ((source[3] + ((u32::from(bytes[3]) * keep) >> 16) as u16) >> 8) as u8,
        ];
        *pixel = u32::from_le_bytes(out);
    }
}

#[inline(always)]
fn blend_layers<const N: usize>(
    pixels: &mut [u32; N],
    source: &[Channels; N],
    keep: &[Channels; N],
) {
    let mut bytes = pixels.map(u32::to_le_bytes);
    for ((byte, source), keep) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(source.as_flattened())
        .zip(keep.as_flattened())
    {
        *byte = ((source + upper_half(widen(*byte), *keep)) >> 8) as u8;
    }
    *pixels = bytes.map(u32::from_le_bytes);
}

/// Blends four colors over four pixels, each as strongly as its weight says.
///
/// This isn't inlined on ARM because LLVM only turns it into good SIMD code while it doesn't know
/// where the arguments come from. On x86-64, the call costs more than that.
#[cfg_attr(target_arch = "x86_64", inline(always))]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
pub(crate) fn blend_weighted(
    pixels: &mut [u32; 4],
    colors: &[Channels; 4],
    weights: &[Channels; 4],
) {
    blend_looked_up(pixels, colors, weights);
}

/// Does the same as [`blend_weighted`] with weights that come from a table, all four of a pixel at
/// once. LLVM loads them as they are, so the code is good on every processor without a call.
#[inline(always)]
pub(crate) fn blend_looked_up(
    pixels: &mut [u32; 4],
    colors: &[Channels; 4],
    weights: &[Channels; 4],
) {
    let mut bytes = pixels.map(u32::to_le_bytes);
    for ((byte, color), weight) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(colors.as_flattened())
        .zip(weights.as_flattened())
    {
        *byte = mix(*color, *weight, *byte);
    }
    *pixels = bytes.map(u32::from_le_bytes);
}

/// Blends four colors over the part of four pixels that a shape covers.
///
/// Not inlined for the same reason as [`blend_weighted`].
#[inline(never)]
pub(crate) fn blend_covered(
    pixels: &mut [u32; 4],
    colors: &[Channels; 4],
    alpha: &[f32; 4],
    coverage: &[f32; 4],
) {
    let weights: [u16; 4] = std::array::from_fn(|index| weight(coverage[index] * alpha[index]));
    let weights: [u16; 16] = std::array::from_fn(|channel| weights[channel / 4]);
    let mut bytes = pixels.map(u32::to_le_bytes);
    for ((byte, color), weight) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(colors.as_flattened())
        .zip(weights)
    {
        *byte = mix(*color, weight, *byte);
    }
    *pixels = bytes.map(u32::from_le_bytes);
}

/// The same weight for every channel.
#[inline(always)]
pub(crate) fn each_channel(weights: [u16; 4]) -> [Channels; 4] {
    weights.map(|weight| [weight; 4])
}

/// Blends two colors over each of four pixels. They are next to each other and not one over the
/// other, so their weights add up to at most [`FULL`].
#[inline(always)]
pub(crate) fn blend_neighbors(
    pixels: &mut [u32; 4],
    colors: [&[Channels; 4]; 2],
    weights: [[u16; 4]; 2],
) {
    let weights = weights.map(each_channel);
    blend_neighbor_channels(pixels, colors[0], &weights[0], colors[1], &weights[1]);
}

/// Not inlined for the same reason as [`blend_weighted`].
#[inline(never)]
fn blend_neighbor_channels(
    pixels: &mut [u32; 4],
    first_colors: &[Channels; 4],
    first_weights: &[Channels; 4],
    second_colors: &[Channels; 4],
    second_weights: &[Channels; 4],
) {
    let mut bytes = pixels.map(u32::to_le_bytes);
    for ((((byte, first_color), first_weight), second_color), second_weight) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(first_colors.as_flattened())
        .zip(first_weights.as_flattened())
        .zip(second_colors.as_flattened())
        .zip(second_weights.as_flattened())
    {
        // Both weights can be rounded up.
        let keep = FULL.saturating_sub(first_weight + second_weight);
        let sum = upper_half(*first_color, *first_weight)
            + upper_half(*second_color, *second_weight)
            + upper_half(widen(*byte), keep);
        *byte = ((sum + ROUND) >> 8) as u8;
    }
    *pixels = bytes.map(u32::from_le_bytes);
}

/// Calls `draw` with the four pixels from the one at `first` on. At the end of `pixels` there
/// can be fewer, which are drawn in a copy.
#[inline(always)]
pub(crate) fn with_four(pixels: &mut [u32], first: usize, draw: impl FnOnce(&mut [u32; 4])) {
    let pixels = &mut pixels[first..];
    let mut copy = [0; 4];
    let missing = pixels.len() < copy.len();
    let four = match pixels.first_chunk_mut() {
        Some(four) => four,
        None => {
            copy[..pixels.len()].copy_from_slice(pixels);
            &mut copy
        }
    };
    draw(four);
    if missing {
        pixels.copy_from_slice(&copy[..pixels.len()]);
    }
}

/// Blends one color over a row with strengths scaled by `scale` (`upper_half(strength, scale)`).
/// `pixels` can go on after them.
#[inline(always)]
pub(crate) fn blend_mask_scaled(
    pixels: &mut [u32],
    channels: Channels,
    strengths: &[u16],
    scale: u16,
) {
    if scale > FULL {
        blend_mask(pixels, channels, strengths, |strength| {
            upper_half(strength, scale)
        });
        return;
    }
    let (blocks, rest) = strengths.as_chunks::<4>();
    if channels == [0, 0, 0, u16::MAX] {
        if !blocks.is_empty() {
            blend_black_scaled_blocks(pixels.as_chunks_mut().0, blocks, scale);
        }
        if !rest.is_empty() {
            let tail = four_or_fewer(rest);
            if tail != [0; 4] {
                with_four(pixels, strengths.len() - rest.len(), |pixels| {
                    blend_black_scaled_blocks(std::array::from_mut(pixels), &[tail], scale);
                });
            }
        }
    } else {
        if !blocks.is_empty() {
            blend_color_scaled_blocks(pixels.as_chunks_mut().0, &channels, blocks, scale);
        }
        if !rest.is_empty() {
            let tail = four_or_fewer(rest);
            if tail != [0; 4] {
                with_four(pixels, strengths.len() - rest.len(), |pixels| {
                    blend_color_scaled_blocks(
                        std::array::from_mut(pixels),
                        &channels,
                        &[tail],
                        scale,
                    );
                });
            }
        }
    }
}

/// Blends one color over a row using pre-scaled weights (`0..=FULL`).
#[inline(always)]
pub(crate) fn blend_mask(
    pixels: &mut [u32],
    channels: Channels,
    strengths: &[u16],
    weight: impl Fn(u16) -> u16 + Copy,
) {
    let (blocks, rest) = strengths.as_chunks();
    if !blocks.is_empty() {
        blend_strength_blocks(pixels.as_chunks_mut().0, channels, blocks, weight);
    }
    if !rest.is_empty() {
        let tail = four_or_fewer(rest);
        if tail != [0; 4] {
            with_four(pixels, strengths.len() - rest.len(), |pixels| {
                blend_strength_blocks(std::array::from_mut(pixels), channels, &[tail], weight);
            });
        }
    }
}

#[inline(always)]
fn blend_four_black_w(pixels: &mut [u32; 4], w: [u32; 4]) {
    let keep257 = [
        [(u32::from(FULL) - w[0]) * 257; 4],
        [(u32::from(FULL) - w[1]) * 257; 4],
        [(u32::from(FULL) - w[2]) * 257; 4],
        [(u32::from(FULL) - w[3]) * 257; 4],
    ];
    let src = [
        [ROUND, ROUND, ROUND, (w[0] as u16).saturating_sub(1) + ROUND],
        [ROUND, ROUND, ROUND, (w[1] as u16).saturating_sub(1) + ROUND],
        [ROUND, ROUND, ROUND, (w[2] as u16).saturating_sub(1) + ROUND],
        [ROUND, ROUND, ROUND, (w[3] as u16).saturating_sub(1) + ROUND],
    ];
    blend_four_layers_257(pixels, &src, &keep257);
}

#[cfg_attr(target_arch = "x86_64", inline(always))]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn blend_black_scaled_blocks(pixels: &mut [[u32; 4]], blocks: &[[u16; 4]], scale: u16) {
    let len = pixels.len().min(blocks.len());
    let (pixel_pairs, pixel_rem) = pixels[..len].as_chunks_mut::<2>();
    let (block_pairs, block_rem) = blocks[..len].as_chunks::<2>();
    for ([p0, p1], [s0, s1]) in pixel_pairs.iter_mut().zip(block_pairs) {
        let flat = [s0[0], s0[1], s0[2], s0[3], s1[0], s1[1], s1[2], s1[3]];
        if flat == [0; 8] {
            continue;
        }
        let w = [
            (u32::from(flat[0]) * u32::from(scale)) >> 16,
            (u32::from(flat[1]) * u32::from(scale)) >> 16,
            (u32::from(flat[2]) * u32::from(scale)) >> 16,
            (u32::from(flat[3]) * u32::from(scale)) >> 16,
            (u32::from(flat[4]) * u32::from(scale)) >> 16,
            (u32::from(flat[5]) * u32::from(scale)) >> 16,
            (u32::from(flat[6]) * u32::from(scale)) >> 16,
            (u32::from(flat[7]) * u32::from(scale)) >> 16,
        ];
        if *s0 != [0; 4] {
            blend_four_black_w(p0, [w[0], w[1], w[2], w[3]]);
        }
        if *s1 != [0; 4] {
            blend_four_black_w(p1, [w[4], w[5], w[6], w[7]]);
        }
    }
    for (pixels, &strengths) in pixel_rem.iter_mut().zip(block_rem) {
        if strengths == [0; 4] {
            continue;
        }
        let w = [
            (u32::from(strengths[0]) * u32::from(scale)) >> 16,
            (u32::from(strengths[1]) * u32::from(scale)) >> 16,
            (u32::from(strengths[2]) * u32::from(scale)) >> 16,
            (u32::from(strengths[3]) * u32::from(scale)) >> 16,
        ];
        blend_four_black_w(pixels, w);
    }
}

#[inline(always)]
fn blend_four_color_w(pixels: &mut [u32; 4], ch32: [u32; 4], w: [u32; 4]) {
    let keep257 = [
        [(u32::from(FULL) - w[0]) * 257; 4],
        [(u32::from(FULL) - w[1]) * 257; 4],
        [(u32::from(FULL) - w[2]) * 257; 4],
        [(u32::from(FULL) - w[3]) * 257; 4],
    ];
    let src = [
        [
            ((ch32[0] * w[0]) >> 16) as u16 + ROUND,
            ((ch32[1] * w[0]) >> 16) as u16 + ROUND,
            ((ch32[2] * w[0]) >> 16) as u16 + ROUND,
            ((ch32[3] * w[0]) >> 16) as u16 + ROUND,
        ],
        [
            ((ch32[0] * w[1]) >> 16) as u16 + ROUND,
            ((ch32[1] * w[1]) >> 16) as u16 + ROUND,
            ((ch32[2] * w[1]) >> 16) as u16 + ROUND,
            ((ch32[3] * w[1]) >> 16) as u16 + ROUND,
        ],
        [
            ((ch32[0] * w[2]) >> 16) as u16 + ROUND,
            ((ch32[1] * w[2]) >> 16) as u16 + ROUND,
            ((ch32[2] * w[2]) >> 16) as u16 + ROUND,
            ((ch32[3] * w[2]) >> 16) as u16 + ROUND,
        ],
        [
            ((ch32[0] * w[3]) >> 16) as u16 + ROUND,
            ((ch32[1] * w[3]) >> 16) as u16 + ROUND,
            ((ch32[2] * w[3]) >> 16) as u16 + ROUND,
            ((ch32[3] * w[3]) >> 16) as u16 + ROUND,
        ],
    ];
    blend_four_layers_257(pixels, &src, &keep257);
}

#[cfg_attr(target_arch = "x86_64", inline(always))]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn blend_color_scaled_blocks(
    pixels: &mut [[u32; 4]],
    channels: &Channels,
    blocks: &[[u16; 4]],
    scale: u16,
) {
    let ch32 = [
        u32::from(channels[0]),
        u32::from(channels[1]),
        u32::from(channels[2]),
        u32::from(channels[3]),
    ];
    let len = pixels.len().min(blocks.len());
    let (pixel_pairs, pixel_rem) = pixels[..len].as_chunks_mut::<2>();
    let (block_pairs, block_rem) = blocks[..len].as_chunks::<2>();
    for ([p0, p1], [s0, s1]) in pixel_pairs.iter_mut().zip(block_pairs) {
        let flat = [s0[0], s0[1], s0[2], s0[3], s1[0], s1[1], s1[2], s1[3]];
        if flat == [0; 8] {
            continue;
        }
        let w = [
            (u32::from(flat[0]) * u32::from(scale)) >> 16,
            (u32::from(flat[1]) * u32::from(scale)) >> 16,
            (u32::from(flat[2]) * u32::from(scale)) >> 16,
            (u32::from(flat[3]) * u32::from(scale)) >> 16,
            (u32::from(flat[4]) * u32::from(scale)) >> 16,
            (u32::from(flat[5]) * u32::from(scale)) >> 16,
            (u32::from(flat[6]) * u32::from(scale)) >> 16,
            (u32::from(flat[7]) * u32::from(scale)) >> 16,
        ];
        if *s0 != [0; 4] {
            blend_four_color_w(p0, ch32, [w[0], w[1], w[2], w[3]]);
        }
        if *s1 != [0; 4] {
            blend_four_color_w(p1, ch32, [w[4], w[5], w[6], w[7]]);
        }
    }
    for (pixels, &strengths) in pixel_rem.iter_mut().zip(block_rem) {
        if strengths == [0; 4] {
            continue;
        }
        let w = [
            (u32::from(strengths[0]) * u32::from(scale)) >> 16,
            (u32::from(strengths[1]) * u32::from(scale)) >> 16,
            (u32::from(strengths[2]) * u32::from(scale)) >> 16,
            (u32::from(strengths[3]) * u32::from(scale)) >> 16,
        ];
        blend_four_color_w(pixels, ch32, w);
    }
}

/// Not inlined on ARM for the same reason as [`blend_weighted`].
#[cfg_attr(target_arch = "x86_64", inline(always))]
#[cfg_attr(not(target_arch = "x86_64"), inline(never))]
fn blend_strength_blocks(
    pixels: &mut [[u32; 4]],
    channels: Channels,
    blocks: &[[u16; 4]],
    weight: impl Fn(u16) -> u16,
) {
    let colors = [channels; 4];
    for (pixels, strengths) in pixels.iter_mut().zip(blocks) {
        if *strengths == [0; 4] {
            continue;
        }
        let weights = each_channel(strengths.map(&weight));
        blend_looked_up(pixels, &colors, &weights);
    }
}

/// Copies up to four values and fills up with zeros.
#[inline(always)]
pub(crate) fn four_or_fewer<T: Copy + Default>(values: &[T]) -> [T; 4] {
    match *values {
        [a, b, c, d, ..] => [a, b, c, d],
        [a, b, c] => [a, b, c, T::default()],
        [a, b] => [a, b, T::default(), T::default()],
        [a] => [a, T::default(), T::default(), T::default()],
        [] => [T::default(); 4],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What blending would give with unlimited precision, for one channel.
    fn exact(source: f32, alpha: f32, below: u8) -> f64 {
        let (source, alpha) = (f64::from(source), f64::from(alpha));
        source * alpha * 255.0 + f64::from(below) * (1.0 - alpha)
    }

    /// Every value a channel can have, in pixels whose other channels differ.
    fn pixels() -> [u32; 256] {
        std::array::from_fn(|index| {
            let byte = index as u8;
            u32::from_le_bytes([byte, byte.wrapping_mul(7), !byte, byte.wrapping_add(90)])
        })
    }

    #[track_caller]
    fn assert_blended(before: &[u32], after: &[u32], color: Color, alpha: f32) {
        let [b, g, r, _] = color;
        for (before, after) in before.iter().zip(after) {
            let channels = before.to_le_bytes().into_iter().zip(after.to_le_bytes());
            for ((before, after), source) in channels.zip([b, g, r, 1.0]) {
                let exact = exact(source, alpha, before);
                assert!(
                    (f64::from(after) - exact).abs() <= 0.51,
                    "{source} with alpha {alpha} over {before} gave {after}, not {exact}"
                );
            }
        }
    }

    #[test]
    fn blends_round_to_the_nearest_value() {
        let before = pixels();
        for step in 0..=1000 {
            let alpha = step as f32 / 1000.0;
            let color = [0.0, 1.0, 0.7371, alpha];

            let mut after = before;
            Wash::new(color).blend(&mut after);
            assert_blended(&before, &after, color, alpha);

            let mut after = before;
            blend_mask(
                &mut after,
                channels(color),
                &[weight(alpha); 256],
                |weight| weight,
            );
            assert_blended(&before, &after, color, alpha);

            let mut after = before;
            let mut layers = Layers::default();
            (0..before.len()).for_each(|_| layers.push(Layer::new(color)));
            layers.blend(&mut after, 0);
            assert_blended(&before, &after, color, alpha);

            let mut after = before;
            let colors = [channels(color); 4];
            let weights = [weight(alpha * 0.25), weight(alpha * 0.75)];
            for pixels in after.as_chunks_mut().0 {
                blend_neighbors(pixels, [&colors; 2], weights.map(|weight| [weight; 4]));
            }
            assert_blended(&before, &after, color, alpha);
        }
    }

    #[test]
    fn rows_of_any_length_are_blended_completely() {
        let color = [0.2, 0.4, 0.6, 0.5];
        for length in 0..40 {
            let before = &pixels()[..length];
            let mut washed = before.to_vec();
            Wash::new(color).blend(&mut washed);
            let mut masked = before.to_vec();
            blend_mask(
                &mut masked,
                channels(color),
                &vec![weight(0.5); length],
                |weight| weight,
            );
            assert_eq!(washed, masked);
            assert_blended(before, &washed, color, 0.5);
        }
    }

    #[test]
    fn layers_of_a_color_look_like_a_mask() {
        let before = pixels();
        let mut layers = Layers::default();
        for strength in (0..=u16::MAX).step_by(51) {
            // The last block is not always full.
            let length = before.len() - usize::from(strength) % 4;
            for color in [[0.0, 1.0, 0.7371, 1.0], [0.2, 0.4, 0.6, 0.35]] {
                let [mut masked, mut layered] = [before; 2];
                let alpha = weight(color[3]);
                blend_mask(
                    &mut masked[..length],
                    channels(color),
                    &[strength; 256][..length],
                    |strength| upper_half(strength, alpha),
                );
                layers.replace(color, &[strength; 256][..length]);
                layers.blend(&mut layered[..length], 0);
                assert!(
                    layered == masked,
                    "strength {strength} of {color:?} differs"
                );
            }
        }
    }

    #[test]
    fn a_mask_leaves_the_pixels_after_it_alone() {
        let before = pixels();
        let mut after = before;
        blend_mask(
            &mut after,
            channels([1.0; 4]),
            &[FULL, 0, FULL, 0, FULL],
            |weight| weight,
        );
        assert_eq!(
            after[..5],
            [u32::MAX, before[1], u32::MAX, before[3], u32::MAX]
        );
        assert_eq!(after[5..], before[5..]);
    }

    #[test]
    fn blend_mask_matches_reference_across_lengths_and_mixed_weights() {
        let before = pixels();
        let colors_list = [
            [0.0, 0.0, 0.0, 1.0],
            [0.13, 0.47, 0.89, 1.0],
            [0.25, 0.60, 0.95, 0.65],
            [1.0, 1.0, 1.0, 1.0],
        ];
        let pattern = [0u16, 1, 128, 32768, 65000, FULL, 0, FULL, 4096];
        for color in colors_list {
            let ch = channels(color);
            for len in 0..=25 {
                let weights: Vec<u16> = (0..len)
                    .map(|i| pattern[(i + len) % pattern.len()])
                    .collect();
                let mut got = before;
                blend_mask(&mut got, channels(color), &weights, |weight| weight);
                let mut expected = before;
                for (dest, &w) in expected[..len].iter_mut().zip(&weights) {
                    if w == 0 {
                        continue;
                    }
                    let mut bytes = dest.to_le_bytes();
                    for (byte, &c) in bytes.iter_mut().zip(&ch) {
                        *byte = mix(c, w, *byte);
                    }
                    *dest = u32::from_le_bytes(bytes);
                }
                assert_eq!(got, expected, "color={color:?} len={len}");
            }
        }
    }

    #[test]
    fn weighted_layers_match_mix_for_all_destination_bytes() {
        let edge_colors = [0u16, 1, 255, 256, 32767, 32768, 65279, 65280, 65534, 65535];
        let edge_weights = [0u16, 1, 2, 127, 128, 32767, 32768, 65279, 65280, FULL];
        let before = pixels();
        for &weight in &edge_weights {
            for &color in &edge_colors {
                let channels = [color, color.wrapping_mul(17), !color, u16::MAX];
                let layer = Layer::weighted(channels, weight);
                let (source, keep257) = (layer.source(), layer.keep257());
                let mut got = before;
                blend_row(&mut got, &[source; 256], &[keep257; 256]);
                let mut want = before;
                for pixel in &mut want {
                    let mut bytes = pixel.to_le_bytes();
                    for (byte, &channel) in bytes.iter_mut().zip(&channels) {
                        *byte = mix(channel, weight, *byte);
                    }
                    *pixel = u32::from_le_bytes(bytes);
                }
                assert_eq!(got, want, "color={color} weight={weight}");
            }
        }
    }

    #[test]
    fn blend_uniform_layer_matches_pattern_across_lengths() {
        let before = pixels();
        for color in [
            [0.0, 0.0, 0.0, 0.0],
            [0.12, 0.45, 0.88, 0.17],
            [0.91, 0.33, 0.07, 0.65],
            [0.5, 0.5, 0.5, 0.996],
            [0.2, 0.8, 0.4, 1.0],
        ] {
            let layer = Layer::new(color);
            let pattern = Pattern::new([layer], 0);
            let wash = Wash::new(color);
            for len in 0..=40 {
                let mut got_wash = before[..len].to_vec();
                wash.blend(&mut got_wash);
                if color[3] > 0.0 && color[3] < 1.0 {
                    let mut want_pattern = before[..len].to_vec();
                    pattern.blend(&mut want_pattern);
                    assert_eq!(got_wash, want_pattern, "wash len={len} color={color:?}");
                }
                let mut got_uniform = before[..len].to_vec();
                blend_uniform_layer(&mut got_uniform, layer);
                let mut want_pattern = before[..len].to_vec();
                pattern.blend(&mut want_pattern);
                assert_eq!(
                    got_uniform, want_pattern,
                    "uniform len={len} color={color:?}"
                );
            }
            let mut got_four: [u32; 4] = before[10..14].try_into().unwrap();
            let mut want_four = got_four;
            blend_four_uniform_layer(&mut got_four, layer);
            pattern.blend(&mut want_four);
            assert_eq!(got_four, want_four, "four color={color:?}");
        }
    }

    #[test]
    fn blend_mask_scaled_weights_match_reference() {
        let before = pixels();
        let strengths_pat = [0u16, 1, 255, 1024, 32768, 65000, u16::MAX, 0, 17, 4096];
        for color in [[0.0, 0.0, 0.0, 1.0], [0.21, 0.53, 0.87, 0.62]] {
            let ch = channels(color);
            for scale in [0u16, 1, 128, 16384, 32768, FULL - 1, FULL] {
                for len in 0..=25 {
                    let strengths: Vec<u16> = (0..len)
                        .map(|i| strengths_pat[(i + len) % strengths_pat.len()])
                        .collect();
                    let mut got = before;
                    blend_mask(&mut got, ch, &strengths, |s| upper_half(s, scale));
                    let mut expected = before;
                    for (dest, &s) in expected[..len].iter_mut().zip(&strengths) {
                        if s == 0 {
                            continue;
                        }
                        let w = upper_half(s, scale);
                        let mut bytes = dest.to_le_bytes();
                        for (byte, &c) in bytes.iter_mut().zip(&ch) {
                            *byte = mix(c, w, *byte);
                        }
                        *dest = u32::from_le_bytes(bytes);
                    }
                    assert_eq!(got, expected, "color={color:?} scale={scale} len={len}");
                }
            }
        }
    }

    #[test]
    fn blend_mask_scaled_matches_reference_across_colors_scales_and_tails() {
        let before = pixels();
        let patterns: [&[u16]; 3] = [
            &[0, 0, 0, 0, 0, 0, 0, 0, 12345, 0, 0, 0, 65535],
            &[1, 255, 4096, 32768, 0, 0, 0, 0, 65000, 17, 65535, 999],
            &[0, 65535, 0, 128, 32767, 0, 0, 0, 0, 42, 0, 65534, 1],
        ];
        let colors = [
            [0.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 0.0, 0.35],
            [0.21, 0.53, 0.87, 0.62],
            [1.0, 1.0, 1.0, 0.8],
        ];
        for color in colors {
            let ch = channels(color);
            for scale in [0u16, 1, 128, 16384, 32768, FULL - 1, FULL, FULL + 1] {
                for pat in patterns {
                    for len in 0..=29 {
                        let strengths: Vec<u16> =
                            (0..len).map(|i| pat[(i + len) % pat.len()]).collect();
                        let mut got = before;
                        blend_mask_scaled(&mut got, ch, &strengths, scale);
                        let mut expected = before;
                        blend_mask(&mut expected, ch, &strengths, |s| upper_half(s, scale));
                        assert_eq!(got, expected, "color={color:?} scale={scale} len={len}");
                        assert_eq!(got[len..], before[len..], "touched pixels past len={len}");
                    }
                }
            }
        }
    }

    #[test]
    fn pattern_from_channels_matches_layers_across_offsets_and_lengths() {
        let before = pixels();
        let layers = [
            Layer::new([0.1, 0.2, 0.3, 0.25]),
            Layer::new([0.8, 0.4, 0.1, 0.5]),
            Layer::new([0.3, 0.9, 0.6, 0.75]),
            Layer::new([0.95, 0.15, 0.85, 0.99]),
        ];
        let source = layers.map(Layer::source);
        let keep = layers.map(|l| l.parts().1);
        for first in 0..4 {
            let from_layers = Pattern::new(layers, first);
            let from_ch = Pattern::from_channels(source, keep, first);
            for len in 0..=37 {
                let mut got = before[..len].to_vec();
                let mut want = before[..len].to_vec();
                from_ch.blend(&mut got);
                from_layers.blend(&mut want);
                assert_eq!(got, want, "first={first} len={len}");
            }
        }
    }
}
