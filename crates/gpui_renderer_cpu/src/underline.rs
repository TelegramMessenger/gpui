use crate::DamageRegion;
use gpui::Underline;

use crate::{
    Canvas,
    blend::{self, Wash},
    renderer::covered,
};

#[derive(Default)]
pub(crate) struct Waves {
    shape: [f32; 4],
    width: usize,
    weights: Vec<u16>,
}

pub(crate) fn draw(
    underline: &Underline,
    canvas: &mut Canvas<'_>,
    region: DamageRegion,
    waves: &mut Waves,
) {
    let area = covered(&underline.bounds, &underline.content_mask, region);
    let color = blend::color(underline.color);
    // Older underline shaders pass the color's alpha as part of the coverage
    // as well as multiplying by it in blend_color.
    #[cfg(gpui_double_underline_alpha)]
    let color = [color[0], color[1], color[2], color[3] * color[3]];
    if area.is_empty() || color[3] == 0.0 {
        return;
    }
    if !underline.wavy.as_bool() {
        let wash = Wash::new(color);
        for (_, row) in canvas.rows(area) {
            wash.blend(row);
        }
        return;
    }

    // Follows `fs_underline` in the shaders of `gpui_renderer_wgpu`.
    let height = underline.bounds.size.height.as_f32();
    let origin = underline.bounds.origin.map(|position| position.as_f32());
    let wave_thickness = underline.wave_thickness.as_f32();
    let half_thickness = underline.thickness.as_f32() * 0.5;
    let width = (area.right - area.left) as usize;
    let rows = (area.bottom - area.top) as usize;
    let shape = [height, wave_thickness, half_thickness, color[3]];
    let reuse = width <= 512
        && rows <= 8
        && area.left >= 0
        && area.top >= 0
        && area.right <= 1 << 23
        && area.bottom <= 1 << 23
        && area.left as f32 == origin.x
        && area.top as f32 == origin.y;
    if reuse
        && waves.shape == shape
        && width <= waves.width
        && rows * waves.width <= waves.weights.len()
    {
        for (y, weights) in (area.top..area.bottom).zip(waves.weights.chunks_exact(waves.width)) {
            blend::blend_mask(canvas.pixels_from(area.left, y), color, &weights[..width]);
        }
        return;
    }
    if reuse {
        waves.shape = shape;
        waves.width = width;
        waves.weights.clear();
        waves.weights.reserve(width * rows);
    }
    let frequency = std::f32::consts::TAU * wave_thickness / height;
    let amplitude = wave_thickness * 0.8 / height;
    // The middle of the wave in each column, and how much closer it is than straight up or down.
    let wave = (area.left..area.right)
        .map(|x| {
            let (sine, cosine) = ((x as f32 + 0.5 - origin.x) / height * frequency).sin_cos();
            let slope = cosine * amplitude * frequency;
            (sine * amplitude, 1.0 / (1.0 + slope * slope).sqrt())
        })
        .collect::<Vec<_>>();
    let mut weights = Vec::with_capacity(wave.len());
    for y in area.top..area.bottom {
        let from_middle = (y as f32 + 0.5 - origin.y) / height - 0.5;
        weights.clear();
        weights.extend(wave.iter().map(|(middle, closer)| {
            let distance = ((from_middle - middle) * closer * height).abs() - half_thickness;
            blend::weight((0.5 - distance).clamp(0.0, 1.0) * color[3])
        }));
        if reuse {
            waves.weights.extend_from_slice(&weights);
        }
        blend::blend_mask(canvas.pixels_from(area.left, y), color, &weights);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Bounds, ContentMask, ScaledPixels, point, size};

    #[test]
    fn reusing_a_wave_matches_drawing_each_underline_from_scratch() {
        let mut waves = Waves::default();
        for (x, y, width, height, wave, stroke, alpha) in [
            (3., 1., 110., 4.5, 1.5, 2., 0.8),
            (13., 7., 35., 4.5, 1.5, 2., 0.8),
            (3.25, 2., 90., 4.5, 1.5, 2., 0.8),
            (7., 2.25, 90., 4.5, 1.5, 2., 0.8),
            (7., 2., 90., 4.5, 1.5, 2., 0.5),
            (7., 2., 90., 4.5, 1.5, 1., 0.5),
            (7., 2., 90., 4.5, 1., 1., 0.5),
            (7., 2., 90., 3., 1., 1., 0.5),
            (7., 2., 513., 3., 1., 1., 0.5),
        ] {
            let bounds = Bounds {
                origin: point(ScaledPixels(x), ScaledPixels(y)),
                size: size(ScaledPixels(width), ScaledPixels(height)),
            };
            let underline = Underline {
                order: 0,
                wave_thickness: ScaledPixels(wave),
                bounds,
                content_mask: ContentMask { bounds },
                color: gpui::red().opacity(alpha),
                thickness: ScaledPixels(stroke),
                wavy: true.into(),
            };
            for (left, top, bottom) in [(0, 0, 4), (0, 0, 16), (15, 0, 16), (0, 3, 16)] {
                let area = DamageRegion {
                    left,
                    top,
                    right: 540,
                    bottom,
                };
                let paint = |cache: &mut Waves| {
                    let mut pixels = vec![0xffcb4057; 540 * 16];
                    draw(
                        &underline,
                        &mut Canvas::new(&mut pixels, 540, 16),
                        area,
                        cache,
                    );
                    pixels
                };
                assert!(paint(&mut waves) == paint(&mut Waves::default()));
                assert!(waves.weights.len() <= 512 * 8);
            }
        }
    }
}
