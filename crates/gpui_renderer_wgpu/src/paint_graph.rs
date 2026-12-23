//! Draws `COLR` version 1 glyphs, such as the emoji Fedora installs.
//!
//! Such a glyph is a graph of outlines, gradients, transforms, clips and blend modes. Swash draws
//! every other kind of glyph, but not this one: <https://github.com/dfrg/swash/issues/21>. Once it
//! does, it can replace this module.

use anyhow::{Context as _, Result, ensure};
use gpui_util::ResultExt as _;
use skrifa::{
    FontRef, GlyphId, MetadataProvider as _,
    color::{
        Brush, Color as PaletteColor, ColorGlyph, ColorGlyphFormat, ColorPainter, ColorStop,
        CompositeMode, Extend, Transform as FontTransform,
    },
    instance::{LocationRef, NormalizedCoord, Size},
    outline::{DrawSettings, OutlineGlyphCollection, OutlineGlyphFormat, OutlinePen},
    raw::types::{BoundingBox, Point as FontPoint},
};
use swash::{
    scale::{
        Source, StrikeWith,
        image::{Content, Image},
    },
    zeno::Placement,
};
use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Path,
    PathBuilder, Pattern, Pixmap, Point, RadialGradient, Rect, Shader, SpreadMode, SweepGradient,
    Transform,
};

/// The most pixels an image and the layers above it may have together, at 4 bytes per pixel.
const MAX_LAYER_PIXELS: u64 = 1 << 24;

/// The most work a glyph may take, counted in pixels to fill. Skrifa limits the number and depth of
/// paints, but not their size.
const MAX_WORK: u64 = 1 << 28;

/// The work of reading a segment of an outline. It also limits the memory for the clips of layers.
const WORK_PER_SEGMENT: u64 = 1 << 6;

/// The work of a segment in a row of pixels, which tiny-skia scans four times.
const WORK_PER_CROSSING: u64 = 1 << 7;

/// Draws a glyph from its paint graph, or returns `None` if it has none. The image is empty if
/// there is nothing to see.
pub(crate) fn render(
    font_data: &[u8],
    face_index: u32,
    coords: &[swash::NormalizedCoord],
    glyph_id: u16,
    pixels_per_em: f32,
) -> Result<Option<Image>> {
    let font = FontRef::from_index(font_data, face_index)?;
    let Some(glyph) = font
        .color_glyphs()
        .get_with_format(GlyphId::new(glyph_id.into()), ColorGlyphFormat::ColrV1)
    else {
        return Ok(None);
    };
    // Skrifa can also read `CFF ` and `VARC` outlines, but a single one may take a million steps.
    let format = OutlineGlyphFormat::Glyf;
    let Some(outlines) = OutlineGlyphCollection::with_format(&font, format) else {
        return Ok(None);
    };
    let coords = coords
        .iter()
        .map(|&coord| NormalizedCoord::from_bits(coord))
        .collect::<Vec<_>>();
    let location = LocationRef::new(&coords);
    let palettes = font.color_palettes();
    let palette = palettes.get(0);
    let units_per_em = font.metrics(Size::unscaled(), location).units_per_em;
    let scale = pixels_per_em / f32::from(units_per_em);
    // Fonts measure up from the baseline, images measure down.
    let to_pixels = Transform::from_scale(scale, -scale);
    let mut painter = Painter {
        outlines,
        location,
        palette: palette
            .as_ref()
            .map(|palette| palette.colors())
            .unwrap_or_default(),
        transforms: vec![to_pixels],
        bounds: None,
        image: None,
        layers: Vec::new(),
        max_layers: 0,
        work_left: Some(MAX_WORK),
    };

    let bounds = match glyph.bounding_box(location, Size::unscaled()) {
        Some(clip_box) => painter.clip_box(clip_box).map(|clip| clip.bounds()),
        // Without a clip box, the outlines tell the size.
        None => {
            painter.follow(&glyph)?;
            painter.bounds
        }
    };
    let Some(bounds) = bounds else {
        return Ok(Some(Image::new()));
    };
    let bounds = bounds.round_out().context("color glyph is too large")?;
    let pixels = u64::from(bounds.width()) * u64::from(bounds.height());
    ensure!(pixels <= MAX_LAYER_PIXELS, "color glyph is too large");
    painter.max_layers = MAX_LAYER_PIXELS / pixels - 1;
    painter.image = Pixmap::new(bounds.width(), bounds.height());
    painter.transforms = vec![to_pixels.post_translate(-(bounds.x() as f32), -(bounds.y() as f32))];
    painter.follow(&glyph)?;
    let image = painter.image.context("no image for a color glyph")?;
    Ok(Some(Image {
        // The pixels have straight alpha, like those of a bitmap. Swash's color outlines don't.
        source: Source::ColorBitmap(StrikeWith::BestFit),
        content: Content::Color,
        placement: Placement {
            left: bounds.x(),
            top: -bounds.y(),
            width: bounds.width(),
            height: bounds.height(),
        },
        data: image.take_demultiplied(),
    }))
}

struct Painter<'a> {
    outlines: OutlineGlyphCollection<'a>,
    location: LocationRef<'a>,
    palette: &'a [PaletteColor],
    /// Transforms from font units to pixels. The last one is in effect.
    transforms: Vec<Transform>,
    /// The bounds of all outlines so far.
    bounds: Option<Rect>,
    /// What the glyph is drawn on, or `None` to only measure it.
    image: Option<Pixmap>,
    /// The layers above the image, the top one last. A layer that can't be seen is `None`.
    layers: Vec<Option<Layer>>,
    max_layers: u64,
    /// `None` once the glyph turned out to be too complex.
    work_left: Option<u64>,
}

struct Layer {
    pixmap: Pixmap,
    /// The part of the layer that is drawn on the one below.
    clip: Path,
}

impl Painter<'_> {
    /// Follows the paint graph of a glyph. Without an image, this only measures the glyph.
    fn follow(&mut self, glyph: &ColorGlyph<'_>) -> Result<()> {
        glyph.paint(self.location, self)?;
        ensure!(self.work_left.is_some(), "color glyph is too complex");
        Ok(())
    }

    fn transform(&self) -> Transform {
        self.transforms.last().copied().unwrap_or_default()
    }

    /// Returns the current transform with `next` applied before it.
    fn transform_after(&self, next: FontTransform) -> Transform {
        let next = Transform::from_row(next.xx, next.yx, next.xy, next.yy, next.dx, next.dy);
        self.transform().pre_concat(next)
    }

    fn spend(&mut self, work: u64) -> Option<()> {
        self.work_left = self.work_left?.checked_sub(work);
        self.work_left.map(|_| ())
    }

    fn outline(&mut self, glyph_id: GlyphId) -> Option<Path> {
        // Skrifa follows the graph to its end, even if the glyph turned out to be too complex.
        self.work_left?;
        let mut pen = PathPen(PathBuilder::new());
        let settings = DrawSettings::unhinted(Size::unscaled(), self.location);
        self.outlines
            .get(glyph_id)?
            .draw(settings, &mut pen)
            .log_err()?;
        let outline = pen.0.finish()?.transform(self.transform())?;
        self.spend(WORK_PER_SEGMENT * outline.len() as u64)?;
        let bounds = outline.bounds();
        self.bounds = self.bounds.map_or(Some(bounds), |all| all.join(&bounds));
        Some(outline)
    }

    fn clip_box(&self, clip_box: BoundingBox<f32>) -> Option<Path> {
        let rect = Rect::from_ltrb(
            clip_box.x_min,
            clip_box.y_min,
            clip_box.x_max,
            clip_box.y_max,
        )?;
        PathBuilder::from_rect(rect).transform(self.transform())
    }

    /// Returns the whole area of the image.
    fn canvas(&self) -> Option<Rect> {
        let image = self.image.as_ref()?;
        Rect::from_xywh(0., 0., image.width() as f32, image.height() as f32)
    }

    fn color(&self, palette_index: u16, alpha: f32) -> Color {
        let mut color = match self.palette.get(usize::from(palette_index)) {
            Some(color) => Color::from_rgba8(color.red, color.green, color.blue, color.alpha),
            // The text color, which has the index 0xFFFF, isn't known here.
            None => Color::BLACK,
        };
        color.apply_opacity(alpha);
        color
    }

    fn gradient_stops(&self, color_stops: &[ColorStop]) -> Vec<GradientStop> {
        color_stops
            .iter()
            .map(|stop| GradientStop::new(stop.offset, self.color(stop.palette_index, stop.alpha)))
            .collect()
    }

    fn shader(&self, brush: Brush<'_>, transform: Transform) -> Option<Shader<'static>> {
        let point = |point: FontPoint<f32>| Point::from_xy(point.x, point.y);
        match brush {
            Brush::Solid {
                palette_index,
                alpha,
            } => Some(Shader::SolidColor(self.color(palette_index, alpha))),
            Brush::LinearGradient {
                p0,
                p1,
                color_stops,
                extend,
            } => LinearGradient::new(
                point(p0),
                point(p1),
                self.gradient_stops(color_stops),
                spread_mode(extend),
                transform,
            ),
            Brush::RadialGradient {
                c0,
                r0,
                c1,
                r1,
                color_stops,
                extend,
            } => self.radial_gradient(
                point(c0),
                r0,
                point(c1),
                r1,
                color_stops,
                spread_mode(extend),
                transform,
            ),
            Brush::SweepGradient {
                c0,
                start_angle,
                end_angle,
                color_stops,
                extend,
            } => SweepGradient::new(
                Point::zero(),
                // tiny-skia ignores the angles if the first one is 0 or if they are 360 degrees
                // apart: https://github.com/linebender/tiny-skia/issues/192.
                start_angle - 0.001,
                end_angle,
                self.gradient_stops(color_stops),
                spread_mode(extend),
                // The angles are clockwise.
                transform.pre_translate(c0.x, c0.y).pre_scale(1., -1.),
            ),
        }
    }

    fn radial_gradient(
        &self,
        mut c0: Point,
        mut r0: f32,
        mut c1: Point,
        mut r1: f32,
        color_stops: &[ColorStop],
        mode: SpreadMode,
        transform: Transform,
    ) -> Option<Shader<'static>> {
        if r0 >= 0.0 && r1 >= 0.0 {
            return RadialGradient::new(
                c0,
                r0,
                c1,
                r1,
                self.gradient_stops(color_stops),
                mode,
                transform,
            );
        }
        // Skrifa normalizes color stops to 0..=1 by moving the circles along the cone, which can
        // make one or both radii negative. tiny-skia rejects negative radii, so project onto r >= 0.
        let dr = r1 - r0;
        if dr == 0.0 {
            return None;
        }
        let dx = c1.x - c0.x;
        let dy = c1.y - c0.y;
        let stops = match mode {
            SpreadMode::Pad => {
                let t_zero = -r0 / dr;
                let c_zero = Point::from_xy(c0.x + dx * t_zero, c0.y + dy * t_zero);
                if r0 <= 0.0 && r1 <= 0.0 {
                    let (end_point, end_radius, stop) = if dr > 0.0 {
                        (
                            Point::from_xy(c_zero.x + dx, c_zero.y + dy),
                            dr,
                            color_stops.last()?,
                        )
                    } else {
                        (
                            Point::from_xy(c_zero.x - dx, c_zero.y - dy),
                            -dr,
                            color_stops.first()?,
                        )
                    };
                    c0 = c_zero;
                    r0 = 0.0;
                    c1 = end_point;
                    r1 = end_radius;
                    let color = self.color(stop.palette_index, stop.alpha);
                    // Keep two stops so tiny-skia preserves the conical mask instead of collapsing
                    // to a solid fill across the whole path.
                    vec![GradientStop::new(0.0, color), GradientStop::new(1.0, color)]
                } else if r0 < 0.0 {
                    c0 = c_zero;
                    r0 = 0.0;
                    self.truncate_stops_start(color_stops, t_zero)?
                } else {
                    c1 = c_zero;
                    r1 = 0.0;
                    self.truncate_stops_end(color_stops, t_zero)?
                }
            }
            SpreadMode::Repeat | SpreadMode::Reflect => {
                let step = if mode == SpreadMode::Reflect {
                    2.0
                } else {
                    1.0
                };
                let mut periods = if dr > 0.0 {
                    let mut periods = (-r0 / dr).ceil();
                    if mode == SpreadMode::Reflect && periods.rem_euclid(2.0) != 0.0 {
                        periods += 1.0;
                    }
                    periods
                } else {
                    let mut periods = (-r1 / dr).floor();
                    if mode == SpreadMode::Reflect && periods.rem_euclid(2.0) != 0.0 {
                        periods -= 1.0;
                    }
                    periods
                };
                if r0 + periods * dr < 0.0 || r1 + periods * dr < 0.0 {
                    periods += if dr > 0.0 { step } else { -step };
                }
                c0 = Point::from_xy(c0.x + dx * periods, c0.y + dy * periods);
                c1 = Point::from_xy(c1.x + dx * periods, c1.y + dy * periods);
                r0 = (r0 + periods * dr).max(0.0);
                r1 = (r1 + periods * dr).max(0.0);
                self.gradient_stops(color_stops)
            }
        };
        RadialGradient::new(c0, r0, c1, r1, stops, mode, transform)
    }

    fn truncate_stops_start(&self, stops: &[ColorStop], t_zero: f32) -> Option<Vec<GradientStop>> {
        let idx = stops.partition_point(|stop| stop.offset <= t_zero);
        if idx == stops.len() {
            let stop = stops.last()?;
            let color = self.color(stop.palette_index, stop.alpha);
            return Some(vec![
                GradientStop::new(0.0, color),
                GradientStop::new(1.0, color),
            ]);
        }
        let prev = stops[idx - 1];
        let next = stops[idx];
        let cut_color = lerp_color(
            self.color(prev.palette_index, prev.alpha),
            self.color(next.palette_index, next.alpha),
            (t_zero - prev.offset) / (next.offset - prev.offset),
        )?;
        let span = 1.0 - t_zero;
        let mut truncated = Vec::with_capacity(stops.len() - idx + 1);
        truncated.push(GradientStop::new(0.0, cut_color));
        for stop in &stops[idx..] {
            truncated.push(GradientStop::new(
                (stop.offset - t_zero) / span,
                self.color(stop.palette_index, stop.alpha),
            ));
        }
        Some(truncated)
    }

    fn truncate_stops_end(&self, stops: &[ColorStop], t_zero: f32) -> Option<Vec<GradientStop>> {
        let idx = stops.partition_point(|stop| stop.offset < t_zero);
        if idx == 0 {
            let stop = stops.first()?;
            let color = self.color(stop.palette_index, stop.alpha);
            return Some(vec![
                GradientStop::new(0.0, color),
                GradientStop::new(1.0, color),
            ]);
        }
        if idx == stops.len() {
            return Some(self.gradient_stops(stops));
        }
        let prev = stops[idx - 1];
        let next = stops[idx];
        let cut_color = lerp_color(
            self.color(prev.palette_index, prev.alpha),
            self.color(next.palette_index, next.alpha),
            (t_zero - prev.offset) / (next.offset - prev.offset),
        )?;
        let mut truncated = Vec::with_capacity(idx + 1);
        for stop in &stops[..idx] {
            truncated.push(GradientStop::new(
                stop.offset / t_zero,
                self.color(stop.palette_index, stop.alpha),
            ));
        }
        truncated.push(GradientStop::new(1.0, cut_color));
        Some(truncated)
    }

    /// Fills a path with a brush on the top layer.
    fn paint(&mut self, path: &Path, brush: Brush<'_>, transform: Transform) -> Option<()> {
        let stops = match &brush {
            Brush::Solid { .. } => 0,
            Brush::LinearGradient { color_stops, .. }
            | Brush::RadialGradient { color_stops, .. }
            | Brush::SweepGradient { color_stops, .. } => color_stops.len(),
        };
        // Each pixel is compared with each stop.
        self.spend_on_fill(path, 1 + stops)?;
        let shader = self.shader(brush, transform)?;
        self.fill_path(path, shader, BlendMode::SourceOver)
    }

    /// Counts the work of filling a path. Returns `None` if there is nothing to see.
    fn spend_on_fill(&mut self, path: &Path, work_per_pixel: usize) -> Option<()> {
        let visible = path.bounds().intersect(&self.canvas()?)?;
        if visible.is_empty() {
            return None;
        }
        let area = visible.round_out()?;
        let pixels = u64::from(area.width()) * u64::from(area.height());
        self.spend(pixels * work_per_pixel as u64)?;

        // How many more segments cross a row than the one above it, as if all points were joined.
        let mut changes = vec![0i32; visible.height() as usize + 2];
        let row = |point: &Point| {
            let y = point.y.clamp(visible.top(), visible.bottom());
            (y - visible.top()) as usize
        };
        let rows = path.points().iter().map(row);
        for (from, to) in rows.clone().zip(rows.skip(1)) {
            changes[from.min(to)] += 1;
            changes[from.max(to) + 1] -= 1;
        }
        let (mut in_row, mut most_in_row, mut crossings) = (0, 0, 0);
        for change in changes {
            in_row += change;
            most_in_row = most_in_row.max(in_row);
            crossings += i64::from(in_row);
        }
        self.spend(WORK_PER_CROSSING * crossings as u64)?;
        // tiny-skia keeps the segments of a row sorted, and each may have to pass all others.
        self.spend(path.len() as u64 * most_in_row as u64)
    }

    fn fill_path(&mut self, path: &Path, shader: Shader<'_>, blend_mode: BlendMode) -> Option<()> {
        let pixmap = match self.layers.last_mut() {
            Some(layer) => &mut layer.as_mut()?.pixmap,
            None => self.image.as_mut()?,
        };
        let paint = Paint {
            shader,
            blend_mode,
            ..Paint::default()
        };
        pixmap.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
        Some(())
    }

    /// Starts a layer that shows only inside `clip`.
    fn push(&mut self, clip: Option<Path>) {
        let layer = clip.and_then(|clip| {
            if let Some(None) = self.layers.last() {
                return None;
            }
            let image = self.image.as_ref()?;
            let (width, height) = (image.width(), image.height());
            if self.layers.len() as u64 >= self.max_layers {
                self.work_left = None;
            }
            self.spend(u64::from(width) * u64::from(height))?;
            let pixmap = Pixmap::new(width, height)?;
            Some(Layer { pixmap, clip })
        });
        self.layers.push(layer);
    }

    /// Ends the top layer and draws it on the one below.
    fn pop(&mut self, blend_mode: BlendMode) -> Option<()> {
        let Layer { pixmap, clip } = self.layers.pop()??;
        self.spend_on_fill(&clip, 1)?;
        let pattern = Pattern::new(
            pixmap.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Nearest,
            1.,
            Transform::identity(),
        );
        self.fill_path(&clip, pattern, blend_mode)
    }
}

impl ColorPainter for Painter<'_> {
    fn push_transform(&mut self, transform: FontTransform) {
        self.transforms.push(self.transform_after(transform));
    }

    fn pop_transform(&mut self) {
        self.transforms.pop();
    }

    fn push_clip_glyph(&mut self, glyph_id: GlyphId) {
        let clip = self.outline(glyph_id);
        self.push(clip);
    }

    fn push_clip_box(&mut self, clip_box: BoundingBox<f32>) {
        self.push(self.clip_box(clip_box));
    }

    fn pop_clip(&mut self) {
        self.pop(BlendMode::SourceOver);
    }

    fn fill(&mut self, brush: Brush<'_>) {
        if let Some(canvas) = self.canvas() {
            self.paint(&PathBuilder::from_rect(canvas), brush, self.transform());
        }
    }

    fn fill_glyph(
        &mut self,
        glyph_id: GlyphId,
        brush_transform: Option<FontTransform>,
        brush: Brush<'_>,
    ) {
        if let Some(outline) = self.outline(glyph_id) {
            let transform = match brush_transform {
                Some(transform) => self.transform_after(transform),
                None => self.transform(),
            };
            self.paint(&outline, brush, transform);
        }
    }

    fn push_layer(&mut self, _composite_mode: CompositeMode) {
        self.push(self.canvas().map(PathBuilder::from_rect));
    }

    fn pop_layer_with_mode(&mut self, composite_mode: CompositeMode) {
        self.pop(blend_mode(composite_mode));
    }
}

struct PathPen(PathBuilder);

impl OutlinePen for PathPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0.quad_to(cx0, cy0, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.cubic_to(cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        self.0.close();
    }
}

fn srgb_to_linear(channel: f32) -> f32 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(channel: f32) -> f32 {
    if channel <= 0.0031308 {
        channel * 12.92
    } else {
        1.055 * channel.powf(1.0 / 2.4) - 0.055
    }
}

fn lerp_color(a: Color, b: Color, t: f32) -> Option<Color> {
    let alpha = (a.alpha() + (b.alpha() - a.alpha()) * t).clamp(0.0, 1.0);
    if alpha == 0.0 {
        return Some(Color::TRANSPARENT);
    }
    let lerp_channel = |from: f32, to: f32| {
        let from_premul = srgb_to_linear(from) * a.alpha();
        let to_premul = srgb_to_linear(to) * b.alpha();
        let linear = (from_premul + (to_premul - from_premul) * t) / alpha;
        linear_to_srgb(linear.clamp(0.0, 1.0)).clamp(0.0, 1.0)
    };
    Color::from_rgba(
        lerp_channel(a.red(), b.red()),
        lerp_channel(a.green(), b.green()),
        lerp_channel(a.blue(), b.blue()),
        alpha,
    )
}

fn spread_mode(extend: Extend) -> SpreadMode {
    match extend {
        Extend::Pad | Extend::Unknown => SpreadMode::Pad,
        Extend::Repeat => SpreadMode::Repeat,
        Extend::Reflect => SpreadMode::Reflect,
    }
}

fn blend_mode(composite_mode: CompositeMode) -> BlendMode {
    match composite_mode {
        CompositeMode::Clear | CompositeMode::Unknown => BlendMode::Clear,
        CompositeMode::Src => BlendMode::Source,
        CompositeMode::Dest => BlendMode::Destination,
        CompositeMode::SrcOver => BlendMode::SourceOver,
        CompositeMode::DestOver => BlendMode::DestinationOver,
        CompositeMode::SrcIn => BlendMode::SourceIn,
        CompositeMode::DestIn => BlendMode::DestinationIn,
        CompositeMode::SrcOut => BlendMode::SourceOut,
        CompositeMode::DestOut => BlendMode::DestinationOut,
        CompositeMode::SrcAtop => BlendMode::SourceAtop,
        CompositeMode::DestAtop => BlendMode::DestinationAtop,
        CompositeMode::Xor => BlendMode::Xor,
        CompositeMode::Plus => BlendMode::Plus,
        CompositeMode::Screen => BlendMode::Screen,
        CompositeMode::Overlay => BlendMode::Overlay,
        CompositeMode::Darken => BlendMode::Darken,
        CompositeMode::Lighten => BlendMode::Lighten,
        CompositeMode::ColorDodge => BlendMode::ColorDodge,
        CompositeMode::ColorBurn => BlendMode::ColorBurn,
        CompositeMode::HardLight => BlendMode::HardLight,
        CompositeMode::SoftLight => BlendMode::SoftLight,
        CompositeMode::Difference => BlendMode::Difference,
        CompositeMode::Exclusion => BlendMode::Exclusion,
        CompositeMode::Multiply => BlendMode::Multiply,
        CompositeMode::HslHue => BlendMode::Hue,
        CompositeMode::HslSaturation => BlendMode::Saturation,
        CompositeMode::HslColor => BlendMode::Color,
        CompositeMode::HslLuminosity => BlendMode::Luminosity,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FONT: &[u8] = include_bytes!("../../gpui/test_fonts/GpuiTestColorV1.ttf");

    fn render_character(character: char, pixels_per_em: f32) -> Result<Image> {
        let charmap = FontRef::new(FONT)?.charmap();
        let glyph_id = charmap.map(character).context("no such character")?;
        let glyph_id = u16::try_from(glyph_id.to_u32())?;
        let image = render(FONT, 0, &[], glyph_id, pixels_per_em)?;
        image.context("nothing is drawn")
    }

    /// Asserts how a character looks at 10 pixels per em, where a pixel is 100 font units wide. The
    /// letters of a row are the strongest colors of its pixels: red, blue or black, in lower case
    /// if half transparent.
    #[track_caller]
    fn assert_drawn(character: char, left: i32, top: i32, expected: &[&str]) {
        let image = render_character(character, 10.).unwrap();
        let rows = image
            .data
            .chunks_exact(4 * image.placement.width as usize)
            .map(|row| {
                let pixels = row.chunks_exact(4).map(|pixel| match pixel {
                    [.., 0] => '.',
                    [0, 0, 0, 127 | 128] => 'k',
                    [0, 0, 255, 127 | 128] => 'b',
                    [red, _, blue, 255] if red > blue => 'R',
                    [red, _, blue, 255] if red < blue => 'B',
                    _ => '?',
                });
                pixels.collect::<String>()
            })
            .collect::<Vec<_>>();
        assert_eq!(rows, expected);
        assert_eq!((image.placement.left, image.placement.top), (left, top));
    }

    #[test]
    fn linear_gradient_is_cut_at_the_clip_box() {
        assert_drawn('L', 1, 3, &["RRBB"; 3]);
    }

    #[test]
    fn radial_gradient_starts_in_the_center() {
        assert_drawn(
            'R',
            0,
            6,
            &["BBBBBB", "BRRRRB", "BRRRRB", "BRRRRB", "BRRRRB", "BBBBBB"],
        );
    }

    #[test]
    fn sweep_gradient_turns_counterclockwise() {
        assert_drawn(
            'S',
            0,
            6,
            &["RRRRRR", "RRRRRR", "RRRRRR", "RRRBBB", "RRRBBB", "RRRBBB"],
        );
    }

    #[test]
    fn source_is_composed_with_the_backdrop() {
        assert_drawn(
            'C',
            0,
            9,
            &[
                ".........",
                ".........",
                ".........",
                "RRRBBB...",
                "RRRBBB...",
                "RRRBBB...",
                "RRRRRR...",
                "RRRRRR...",
                "RRRRRR...",
            ],
        );
    }

    #[test]
    fn outline_in_an_outline_is_clipped() {
        assert_drawn(
            'N',
            0,
            9,
            &[
                ".........",
                ".........",
                ".........",
                "...bbb...",
                "...bbb...",
                "...bbb...",
                ".........",
                ".........",
                ".........",
            ],
        );
    }

    #[test]
    fn graph_without_an_outline_is_empty() {
        let image = render_character('E', 10.).unwrap();
        assert!(image.data.is_empty());
    }

    #[test]
    fn text_color_is_black() {
        assert_drawn('T', 0, 6, &["kkkkkk"; 6]);
    }

    #[test]
    fn glyph_over_a_limit_is_refused() {
        assert!(render_character('H', 1.).is_ok());
        for (character, pixels_per_em, expected) in [
            ('H', 40., "too complex"),
            ('H', 100., "too large"),
            // This one has a layer.
            ('C', 4000., "too complex"),
            // This one fills 4,900 outlines of 170 segments.
            ('O', 1., "too complex"),
        ] {
            let error = render_character(character, pixels_per_em).err().unwrap();
            assert_eq!(error.to_string(), format!("color glyph is {expected}"));
        }
    }

    fn font_with_radial_gradient(
        c0: (i16, i16),
        r0: u16,
        c1: (i16, i16),
        r1: u16,
        extend: u8,
        stops: &[(f32, u16, f32)],
    ) -> Vec<u8> {
        let mut data = FONT.to_vec();
        let glyph_id = u16::try_from(
            FontRef::new(&data)
                .unwrap()
                .charmap()
                .map('A')
                .unwrap()
                .to_u32(),
        )
        .unwrap();

        let mut colr = Vec::new();
        // COLR v1 header (34 bytes).
        colr.extend(1u16.to_be_bytes());
        colr.extend(0u16.to_be_bytes());
        colr.extend(0u32.to_be_bytes());
        colr.extend(0u32.to_be_bytes());
        colr.extend(0u16.to_be_bytes());
        colr.extend(34u32.to_be_bytes()); // baseGlyphListOffset
        colr.extend(0u32.to_be_bytes());
        colr.extend(0u32.to_be_bytes());
        colr.extend(0u32.to_be_bytes());
        colr.extend(0u32.to_be_bytes());
        // BaseGlyphList (10 bytes): 1 record pointing to PaintGlyph at +10.
        colr.extend(1u32.to_be_bytes());
        colr.extend(glyph_id.to_be_bytes());
        colr.extend(10u32.to_be_bytes());
        // PaintGlyph (6 bytes): format 10, paintOffset +6, glyph_id.
        colr.push(10);
        colr.extend([0, 0, 6]);
        colr.extend(glyph_id.to_be_bytes());
        // PaintRadialGradient (16 bytes): format 6, colorLineOffset +16.
        colr.push(6);
        colr.extend([0, 0, 16]);
        colr.extend(c0.0.to_be_bytes());
        colr.extend(c0.1.to_be_bytes());
        colr.extend(r0.to_be_bytes());
        colr.extend(c1.0.to_be_bytes());
        colr.extend(c1.1.to_be_bytes());
        colr.extend(r1.to_be_bytes());
        // ColorLine: extend, numStops, stops (F2Dot14 offset, paletteIndex, F2Dot14 alpha).
        colr.push(extend);
        colr.extend((stops.len() as u16).to_be_bytes());
        for &(offset, palette_index, alpha) in stops {
            let fixed_offset = (offset * 16384.0).round() as i16;
            let fixed_alpha = (alpha * 16384.0).round() as i16;
            colr.extend(fixed_offset.to_be_bytes());
            colr.extend(palette_index.to_be_bytes());
            colr.extend(fixed_alpha.to_be_bytes());
        }

        while !data.len().is_multiple_of(4) {
            data.push(0);
        }
        let colr_offset = data.len() as u32;
        let colr_len = colr.len() as u32;
        data.extend_from_slice(&colr);

        let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
        for i in 0..num_tables {
            let record = 12 + i * 16;
            if &data[record..record + 4] == b"COLR" {
                data[record + 8..record + 12].copy_from_slice(&colr_offset.to_be_bytes());
                data[record + 12..record + 16].copy_from_slice(&colr_len.to_be_bytes());
                break;
            }
        }
        data
    }

    fn render_radial(font: &[u8], pixels_per_em: f32) -> Image {
        let glyph_id = u16::try_from(
            FontRef::new(font)
                .unwrap()
                .charmap()
                .map('A')
                .unwrap()
                .to_u32(),
        )
        .unwrap();
        render(font, 0, &[], glyph_id, pixels_per_em)
            .unwrap()
            .unwrap()
    }

    fn pixel_at(image: &Image, x: usize, y: usize) -> [u8; 4] {
        let offset = (y * image.placement.width as usize + x) * 4;
        image.data[offset..offset + 4].try_into().unwrap()
    }

    #[test]
    fn radial_gradient_handles_negative_normalized_radii() {
        // Pad with r0 < 0 < r1 and an interior stop at 0.5 (r = 230):
        // stops [(-1.0, red), (0.5, blue), (1.0, blue)] normalize to r0 = -460, r1 = 460
        // with stops [(0.0, red), (0.75, blue), (1.0, blue)]. Truncating at r = 0 (t = 0.5)
        // must interpolate the center color and rescale the 0.75 stop to 0.5 (r = 230).
        let font = font_with_radial_gradient(
            (300, 300),
            0,
            (300, 300),
            460,
            0,
            &[(-1.0, 0, 1.0), (0.5, 1, 1.0), (1.0, 1, 1.0)],
        );
        let image = render_radial(&font, 20.);
        assert_eq!((image.placement.width, image.placement.height), (12, 12));
        let center = pixel_at(&image, 6, 6);
        assert_eq!(center[3], 255);
        assert!(center[0] > 50 && center[2] > 170, "center={center:?}");
        // Pixel (0, 6) center is ~276 font units from (300, 300): past the rescaled 0.5 stop
        // (r = 230) so it must be pure blue, yet well before an unrescaled 0.75 stop (r = 345).
        assert_eq!(pixel_at(&image, 0, 6), [0, 0, 255, 255]);

        // Pad with transparent red (1, 0, 0, 0) to opaque blue (0, 0, 1, 1) at r0 = -100, r1 = 100:
        // premultiplied linear interpolation at t = 0.5 gives blue (0, 0, 1, 0.5) with no red.
        let font = font_with_radial_gradient(
            (300, 300),
            0,
            (300, 300),
            200,
            0,
            &[(-0.5, 0, 0.0), (0.5, 1, 1.0)],
        );
        let image = render_radial(&font, 20.);
        let center = pixel_at(&image, 6, 6);
        assert_eq!(
            center[0], 0,
            "transparent red leaked into center={center:?}"
        );
        assert_eq!(center[1], 0, "center={center:?}");
        assert_eq!(center[2], 255, "center={center:?}");
        assert!(
            (150..255).contains(&center[3]),
            "expected semi-transparent blue in center, got {center:?}"
        );

        // Pad with r0 > 0 > r1:
        // stops [(0.0, red), (0.5, red), (1.5, blue)] normalize to r0 = 460, r1 = -230.
        let font = font_with_radial_gradient(
            (300, 300),
            460,
            (300, 300),
            0,
            0,
            &[(0.0, 0, 1.0), (0.5, 0, 1.0), (1.5, 1, 1.0)],
        );
        let image = render_radial(&font, 20.);
        let center = pixel_at(&image, 6, 6);
        assert_eq!(center[3], 255);
        assert!(center[0] > 110 && center[2] > 100, "center={center:?}");
        assert_eq!(pixel_at(&image, 0, 0), [255, 0, 0, 255]);

        // Pad with r0 > 0 > r1 where f32 rounding produces t_zero = 1.0 while the normalized last
        // stop offset rounds to 0.99999994 (so partition_point returns stops.len()).
        let font = font_with_radial_gradient(
            (300, 300),
            566,
            (300, 300),
            1,
            0,
            &[(-2.0, 0, 1.0), (16413.0 / 16384.0, 1, 1.0)],
        );
        let image = render_radial(&font, 20.);
        assert!(image.data.chunks_exact(4).all(|pixel| pixel[3] == 255));

        // Pad with both radii negative (r0 < r1 < 0) on a non-concentric cone:
        // positive cone opens right from (0, 300) with last-stop blue; outside stays transparent.
        let font = font_with_radial_gradient(
            (0, 300),
            0,
            (600, 300),
            300,
            0,
            &[(-1.5, 0, 1.0), (-0.5, 1, 1.0)],
        );
        let image = render_radial(&font, 10.);
        assert_eq!(pixel_at(&image, 5, 3), [0, 0, 255, 255]);
        assert_eq!(pixel_at(&image, 0, 0), [0, 0, 0, 0]);

        // Pad with both radii negative (r1 < r0 < 0) on a non-concentric cone:
        // positive cone opens right from (0, 300) with first-stop red; outside stays transparent.
        let font = font_with_radial_gradient(
            (600, 300),
            300,
            (0, 300),
            0,
            0,
            &[(1.5, 0, 1.0), (1.75, 1, 1.0)],
        );
        let image = render_radial(&font, 10.);
        assert_eq!(pixel_at(&image, 5, 3), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&image, 0, 0), [0, 0, 0, 0]);

        // Repeat and reflect shift the circles by a full period into non-negative radii.
        for (extend, period_shift) in [(1u8, 1u16), (2u8, 2u16)] {
            // dr > 0: normalized r0 = -100, r1 = 100 matches r0 = -100 + 200*shift, r1 = 100 + 200*shift.
            let negative = font_with_radial_gradient(
                (300, 300),
                0,
                (300, 300),
                200,
                extend,
                &[(-0.5, 0, 1.0), (0.5, 1, 1.0)],
            );
            let shifted = font_with_radial_gradient(
                (300, 300),
                200 * period_shift - 100,
                (300, 300),
                200 * period_shift + 100,
                extend,
                &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
            );
            let actual = render_radial(&negative, 20.);
            let expected = render_radial(&shifted, 20.);
            assert!(actual.data.chunks_exact(4).all(|pixel| pixel[3] == 255));
            assert_eq!(actual.data, expected.data, "extend={extend}, dr>0");

            // dr < 0: normalized r0 = 100, r1 = -100 matches r0 = 100 + 200*shift, r1 = -100 + 200*shift.
            let negative = font_with_radial_gradient(
                (300, 300),
                200,
                (300, 300),
                0,
                extend,
                &[(0.5, 0, 1.0), (1.5, 1, 1.0)],
            );
            let shifted = font_with_radial_gradient(
                (300, 300),
                200 * period_shift + 100,
                (300, 300),
                200 * period_shift - 100,
                extend,
                &[(0.0, 0, 1.0), (1.0, 1, 1.0)],
            );
            let actual = render_radial(&negative, 20.);
            let expected = render_radial(&shifted, 20.);
            assert!(actual.data.chunks_exact(4).all(|pixel| pixel[3] == 255));
            assert_eq!(actual.data, expected.data, "extend={extend}, dr<0");
        }
    }
}
