//! Shrinks raster images on the CPU before they're uploaded to the sprite atlas.
//!
//! The renderers sample images with a single bilinear tap and no mip levels, so an image drawn
//! much smaller than its source skips most of its pixels and aliases. Averaging the source
//! pixels down to about the drawn size first avoids that.

use crate::{DevicePixels, Size, size};

/// An image is shrunk only when it's drawn this many times smaller than its source. Below that,
/// a bilinear tap still covers the pixels between samples well enough.
const MIN_DOWNSCALE: f32 = 1.5;

/// Atlas sizes are rounded to this many steps per halving, so an image animated through many
/// sizes is resampled only a few times per octave.
const STEPS_PER_OCTAVE: f32 = 4.;

/// The size to store an image of `source` size in the atlas when it's drawn at `drawn` device
/// pixels.
///
/// That's `source` unless the image is drawn more than [`MIN_DOWNSCALE`] times smaller in both
/// directions. Then it's `source` shrunk by the largest step of a quarter octave that keeps it
/// at least as large as `drawn`, so the renderer still only shrinks it by less than a step.
pub(crate) fn image_atlas_size(source: Size<DevicePixels>, drawn: Size<f32>) -> Size<DevicePixels> {
    if source.width.0 <= 0 || source.height.0 <= 0 || drawn.width <= 0. || drawn.height <= 0. {
        return source;
    }
    let ratio = (source.width.0 as f32 / drawn.width).min(source.height.0 as f32 / drawn.height);
    if ratio <= MIN_DOWNSCALE {
        return source;
    }
    let steps = (ratio.log2() * STEPS_PER_OCTAVE).floor();
    let scale = (steps / STEPS_PER_OCTAVE).exp2();
    size(
        DevicePixels((source.width.0 as f32 / scale).ceil().max(1.) as i32),
        DevicePixels((source.height.0 as f32 / scale).ceil().max(1.) as i32),
    )
}

/// Shrinks straight-alpha BGRA8 `pixels` of size `from` to size `to` by averaging the source
/// pixels each destination pixel covers.
///
/// Colors are averaged weighted by their alpha, so transparent pixels don't darken the edges of
/// opaque ones.
pub(crate) fn downscale_bgra(
    pixels: &[u8],
    from: Size<DevicePixels>,
    to: Size<DevicePixels>,
) -> Vec<u8> {
    let (from_width, from_height) = (from.width.0 as usize, from.height.0 as usize);
    let (to_width, to_height) = (to.width.0 as usize, to.height.0 as usize);
    debug_assert_eq!(pixels.len(), from_width * from_height * 4);
    debug_assert!(to_width <= from_width && to_height <= from_height);

    let columns = coverage(from_width, to_width);
    let rows = coverage(from_height, to_height);

    // Shrink each source row horizontally, with premultiplied colors, and add it to the
    // destination rows it covers. A source row covers at most a few destination rows, so the
    // shrunk rows aren't kept.
    let mut sums = vec![[0f32; 4]; to_width * to_height];
    let mut premultiplied = vec![[0f32; 4]; from_width];
    let mut narrowed = vec![[0f32; 4]; to_width];
    let mut first_row = 0;
    for (y, source_row) in pixels.chunks_exact(from_width * 4).enumerate() {
        for (pixel, &[b, g, r, a]) in premultiplied.iter_mut().zip(source_row.as_chunks().0) {
            let alpha = f32::from(a);
            *pixel = [
                f32::from(b) * alpha,
                f32::from(g) * alpha,
                f32::from(r) * alpha,
                alpha,
            ];
        }
        for (column, narrowed_pixel) in columns.iter().zip(&mut narrowed) {
            *narrowed_pixel = column.weigh(|x| premultiplied[x]);
        }
        while rows[first_row].end() <= y {
            first_row += 1;
        }
        for (row_index, row) in rows.iter().enumerate().skip(first_row) {
            let Some(weight) = row.weight(y) else {
                break;
            };
            let sum_row = &mut sums[row_index * to_width..][..to_width];
            for (sum, value) in sum_row.iter_mut().zip(&narrowed) {
                for (sum, value) in sum.iter_mut().zip(value) {
                    *sum += value * weight;
                }
            }
        }
    }

    // Unpremultiply.
    let mut output = vec![0; to_width * to_height * 4];
    for ([b, g, r, alpha], output_pixel) in sums.into_iter().zip(output.chunks_exact_mut(4)) {
        if alpha > 0. {
            output_pixel[0] = to_unorm8(b / alpha);
            output_pixel[1] = to_unorm8(g / alpha);
            output_pixel[2] = to_unorm8(r / alpha);
            output_pixel[3] = to_unorm8(alpha);
        }
    }
    output
}

fn to_unorm8(value: f32) -> u8 {
    value.round().clamp(0., 255.) as u8
}

/// The source pixels a destination pixel covers along one direction, and how much of each.
struct Coverage {
    start: usize,
    weights: Vec<f32>,
}

impl Coverage {
    fn end(&self) -> usize {
        self.start + self.weights.len()
    }

    /// How much of source pixel `index` this destination pixel covers, or `None` if it starts
    /// after `index`.
    fn weight(&self, index: usize) -> Option<f32> {
        let offset = index.checked_sub(self.start)?;
        Some(self.weights.get(offset).copied().unwrap_or(0.))
    }

    fn weigh(&self, mut pixel: impl FnMut(usize) -> [f32; 4]) -> [f32; 4] {
        let mut sum = [0.; 4];
        for (offset, weight) in self.weights.iter().enumerate() {
            let value = pixel(self.start + offset);
            for (sum, value) in sum.iter_mut().zip(value) {
                *sum += value * weight;
            }
        }
        sum
    }
}

/// For each of `to` destination pixels, the share of the `from` source pixels it covers. Each
/// destination pixel's weights add up to 1.
fn coverage(from: usize, to: usize) -> Vec<Coverage> {
    let scale = from as f64 / to as f64;
    (0..to)
        .map(|index| {
            let left = index as f64 * scale;
            let right = ((index + 1) as f64 * scale).min(from as f64);
            let start = left.floor() as usize;
            let end = (right.ceil() as usize).min(from);
            let weights = (start..end)
                .map(|source| {
                    let overlap = right.min(source as f64 + 1.) - left.max(source as f64);
                    (overlap / (right - left)) as f32
                })
                .collect();
            Coverage { start, weights }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_size(width: i32, height: i32) -> Size<DevicePixels> {
        size(DevicePixels(width), DevicePixels(height))
    }

    #[test]
    fn images_drawn_near_their_source_size_are_not_shrunk() {
        let source = device_size(256, 256);
        for drawn in [256., 512., 200., 171.] {
            assert_eq!(
                image_atlas_size(source, size(drawn, drawn)),
                source,
                "drawn at {drawn}"
            );
        }
    }

    #[test]
    fn images_drawn_much_smaller_are_shrunk_to_at_least_the_drawn_size() {
        let source = device_size(256, 128);
        for drawn in [160., 64., 48., 32., 17., 16., 3., 1.] {
            let drawn = size(drawn, drawn / 2.);
            let atlas = image_atlas_size(source, drawn);
            assert!(
                atlas.width.0 < source.width.0 && atlas.height.0 < source.height.0,
                "{drawn:?} keeps the source size"
            );
            assert!(
                atlas.width.0 as f32 >= drawn.width && atlas.height.0 as f32 >= drawn.height,
                "{atlas:?} is smaller than the drawn {drawn:?}"
            );
            assert!(
                (atlas.width.0 as f32) < drawn.width * 1.2 + 1.,
                "{atlas:?} is more than a step larger than the drawn {drawn:?}"
            );
        }
    }

    #[test]
    fn nearby_drawn_sizes_share_an_atlas_size() {
        let source = device_size(1024, 1024);
        let mut sizes = (100..200)
            .map(|drawn| image_atlas_size(source, size(drawn as f32, drawn as f32)))
            .collect::<Vec<_>>();
        sizes.dedup();
        // An octave of drawn sizes spans four steps, and five atlas sizes when its ends fall at
        // the edges of steps.
        assert!(sizes.len() <= 5, "{sizes:?}");
    }

    #[test]
    fn shrinking_averages_the_pixels_each_destination_pixel_covers() {
        // A checkerboard of black and white pixels, the worst case for a single sample.
        let pixels = (0..8)
            .flat_map(|y| {
                (0..8).flat_map(move |x| {
                    let value = if (x + y) % 2 == 0 { 0 } else { 255 };
                    [value, value, value, 255]
                })
            })
            .collect::<Vec<u8>>();
        let shrunk = downscale_bgra(&pixels, device_size(8, 8), device_size(3, 3));
        for pixel in shrunk.chunks_exact(4) {
            assert_eq!(pixel[3], 255);
            for channel in &pixel[..3] {
                assert!(
                    (112..=144).contains(channel),
                    "a checkerboard shrinks to grey, got {pixel:?}"
                );
            }
        }
    }

    #[test]
    fn shrinking_weights_colors_by_alpha() {
        // Red, opaque, next to transparent black.
        let pixels = [0, 0, 255, 255, 0, 0, 0, 0];
        let shrunk = downscale_bgra(&pixels, device_size(2, 1), device_size(1, 1));
        assert_eq!(shrunk, [0, 0, 255, 128]);
    }
}
