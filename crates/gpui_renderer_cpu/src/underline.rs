use crate::DamageRegion;
use gpui::Underline;

use crate::{
    Canvas,
    blend::{self, Wash},
    renderer::covered,
};

pub(crate) fn draw(underline: &Underline, canvas: &mut Canvas<'_>, region: DamageRegion) {
    let area = covered(&underline.bounds, &underline.content_mask, region);
    let color = blend::color(underline.color);
    // Older underline shaders pass the color's alpha as part of the coverage
    // as well as multiplying by it in blend_color.
    #[cfg(gpui_double_underline_alpha)]
    let color = [color[0], color[1], color[2], color[3] * color[3]];
    if area.is_empty() || !color[3].is_finite() || color[3] <= 0.0 {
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
    if !height.is_finite()
        || height <= 0.0
        || !origin.x.is_finite()
        || !origin.y.is_finite()
        || !wave_thickness.is_finite()
        || wave_thickness <= 0.0
        || !half_thickness.is_finite()
        || half_thickness < 0.0
    {
        return;
    }
    let frequency = std::f32::consts::TAU * wave_thickness / height;
    let amplitude = wave_thickness * 0.8 / height;
    if !frequency.is_finite() || !amplitude.is_finite() {
        return;
    }
    // The middle of the wave in each column, and how much closer it is than straight up or down.
    let wave = (area.left..area.right)
        .map(|x| {
            let (sine, cosine) = ((x as f32 + 0.5 - origin.x) / height * frequency).sin_cos();
            let slope = cosine * amplitude * frequency;
            (sine * amplitude, 1.0 / (1.0 + slope * slope).sqrt())
        })
        .collect::<Vec<_>>();
    let channels = blend::channels(color);
    let mut weights = Vec::with_capacity(wave.len());
    for y in area.top..area.bottom {
        let from_middle = (y as f32 + 0.5 - origin.y) / height - 0.5;
        weights.clear();
        weights.extend(wave.iter().map(|(middle, closer)| {
            let distance = ((from_middle - middle) * closer * height).abs() - half_thickness;
            blend::weight((0.5 - distance).clamp(0.0, 1.0) * color[3])
        }));
        let pixels = canvas.pixels_from(area.left, y);
        blend::blend_mask(pixels, channels, &weights, |weight| weight);
    }
}
