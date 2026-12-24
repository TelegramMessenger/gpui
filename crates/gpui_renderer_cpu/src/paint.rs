//! What shapes are filled with.

use crate::DamageRegion;
use gpui::{Background, BackgroundKind, Bounds, Hsla, ScaledPixels};

use crate::{
    blend::{self, Channels, Color, Layer, Layers, Wash},
    gradient::{Direction, Gradient},
};

/// Fills the pixels of a shape.
pub(crate) trait Paint {
    /// Draws over a row that starts at column `x` and is inside the shape.
    fn fill(&mut self, row: &mut [u32], x: i32, y: i32);

    /// Draws over the four pixels from column `x` on, of which the shape covers only a part.
    fn cover(&mut self, pixels: &mut [u32; 4], x: i32, y: i32, coverage: &[f32; 4]);

    /// Draws over a row where every pixel has the same partial coverage.
    fn fill_uniform(&mut self, row: &mut [u32], x: i32, y: i32, coverage: f32) {
        let len = row.len();
        for offset in (0..len).step_by(4) {
            let weights =
                std::array::from_fn(|index| if offset + index < len { coverage } else { 0.0 });
            blend::with_four(row, offset, |pixels| {
                self.cover(pixels, x + offset as i32, y, &weights);
            });
        }
    }
}

/// Four pixels in a row.
#[derive(Clone, Copy, Default)]
pub(crate) struct Four {
    pub(crate) channels: [Channels; 4],
    pub(crate) alpha: [f32; 4],
}

impl Four {
    pub(crate) fn new(colors: [Color; 4]) -> Self {
        Self {
            channels: colors.map(blend::channels),
            alpha: colors.map(|[.., alpha]| alpha),
        }
    }
}

/// The background of a quad or a path.
pub(crate) enum BackgroundPaint {
    Solid {
        color: Color,
        wash: Wash,
        four: Four,
    },
    Varied(VariedPaint),
}

impl BackgroundPaint {
    /// Prepares to draw the pixels in `area` of a background that extends over `bounds`.
    pub(crate) fn new(
        background: &Background,
        bounds: &Bounds<ScaledPixels>,
        area: DamageRegion,
    ) -> Self {
        let origin = [bounds.origin.x.as_f32(), bounds.origin.y.as_f32()];
        let kind = match background.kind() {
            BackgroundKind::Solid(color) => return Self::solid(color),
            BackgroundKind::LinearGradient {
                angle,
                stops,
                color_space,
            } => Kind::Gradient(Gradient::new(
                angle,
                stops.map(|stop| (blend::color(stop.color), stop.percentage)),
                color_space,
                bounds,
            )),
            BackgroundKind::PatternSlash {
                color,
                width,
                interval,
            } => {
                let period = (width + interval) * std::f32::consts::FRAC_1_SQRT_2;
                Kind::Slash {
                    color: blend::color(color),
                    origin,
                    period,
                    threshold: period * (width / (width + interval)) / 2.0,
                }
            }
            BackgroundKind::Checkerboard { color, size } => Kind::Checkerboard {
                color: blend::color(color),
                origin,
                size,
            },
        };
        Self::Varied(VariedPaint {
            kind,
            area,
            strips: Default::default(),
            four: Four::default(),
        })
    }

    pub(crate) fn solid(color: Hsla) -> Self {
        let color = blend::color(color);
        Self::Solid {
            color,
            wash: Wash::new(color),
            four: Four::new([color; 4]),
        }
    }

    /// The four pixels from column `x` on.
    #[inline(always)]
    pub(crate) fn four(&mut self, x: i32, y: i32) -> &Four {
        match self {
            Self::Solid { four, .. } => four,
            Self::Varied(paint) => paint.four(x, y),
        }
    }
}

impl Paint for BackgroundPaint {
    fn fill(&mut self, row: &mut [u32], x: i32, y: i32) {
        match self {
            Self::Solid { wash, .. } => wash.blend(row),
            Self::Varied(paint) => paint.fill(row, x, y),
        }
    }

    #[inline(always)]
    fn cover(&mut self, pixels: &mut [u32; 4], x: i32, y: i32, coverage: &[f32; 4]) {
        let Four { channels, alpha } = self.four(x, y);
        blend::blend_covered(pixels, channels, alpha, coverage);
    }

    fn fill_uniform(&mut self, row: &mut [u32], x: i32, y: i32, coverage: f32) {
        match self {
            Self::Solid { color, .. } => {
                let [b, g, r, a] = *color;
                Wash::new([b, g, r, a * coverage]).blend(row);
            }
            Self::Varied(_) => {
                let len = row.len();
                for offset in (0..len).step_by(4) {
                    let weights =
                        std::array::from_fn(
                            |index| {
                                if offset + index < len { coverage } else { 0.0 }
                            },
                        );
                    blend::with_four(row, offset, |pixels| {
                        self.cover(pixels, x + offset as i32, y, &weights);
                    });
                }
            }
        }
    }
}

/// A background whose pixels differ.
pub(crate) struct VariedPaint {
    kind: Kind,
    area: DamageRegion,
    strips: [Option<Strip>; 4],
    four: Four,
}

enum Kind {
    Gradient(Gradient),
    Slash {
        color: Color,
        origin: [f32; 2],
        /// The distance between the middles of two stripes.
        period: f32,
        /// Half the width of a stripe.
        threshold: f32,
    },
    Checkerboard {
        color: Color,
        origin: [f32; 2],
        size: f32,
    },
}

/// A row that is computed once and drawn often.
enum Strip {
    Opaque(Vec<u32>),
    Translucent(Layers),
}

impl VariedPaint {
    fn four(&mut self, x: i32, y: i32) -> &Four {
        self.four = Four::new(std::array::from_fn(|index| self.color(x + index as i32, y)));
        &self.four
    }

    fn color(&self, x: i32, y: i32) -> Color {
        let (center_x, center_y) = (x as f32 + 0.5, y as f32 + 0.5);
        match &self.kind {
            Kind::Gradient(gradient) => gradient.pixel(x, y),
            &Kind::Slash {
                color: [b, g, r, alpha],
                origin,
                period,
                threshold,
            } => {
                let along =
                    (center_x - origin[0] + center_y - origin[1]) * std::f32::consts::FRAC_1_SQRT_2;
                let pattern = along % period;
                let distance = pattern.min(period - pattern) - threshold;
                [b, g, r, alpha * (0.5 - distance).clamp(0.0, 1.0)]
            }
            &Kind::Checkerboard {
                color: [b, g, r, alpha],
                origin,
                size,
            } => {
                let column = ((center_x - origin[0]) / size).floor();
                let row = ((center_y - origin[1]) / size).floor();
                [b, g, r, alpha * ((column + row) % 2.0).clamp(0.0, 1.0)]
            }
        }
    }

    fn fill(&mut self, row: &mut [u32], x: i32, y: i32) {
        let area = self.area;
        let width = area.right - area.left;
        // Which strip the row shows, how far to the left the strip starts, and how long it is.
        let (strip, offset, length) = match self.kind {
            Kind::Gradient(ref mut gradient) => match gradient.direction {
                Direction::Down => return gradient.fill_uniform(row, x, y),
                Direction::Diagonal => return gradient.fill_diagonal(row, x, y),
                // Only the dithering changes from row to row.
                Direction::Across => (y as usize % 4, 0, width),
            },
            // The next row is the same, one pixel further left.
            Kind::Slash { .. } => (0, y - area.top, width + area.bottom - area.top),
            Kind::Checkerboard { origin, size, .. } => {
                let row = (y as f32 + 0.5 - origin[1]) / size;
                (row as usize % 2, 0, width)
            }
        };
        if self.strips[strip].is_none() {
            let row = y - offset;
            let colors = (area.left..area.left + length).map(|x| self.color(x, row));
            let is_opaque = matches!(&self.kind, Kind::Gradient(gradient) if gradient.is_opaque);
            self.strips[strip] = Some(if is_opaque {
                Strip::Opaque(colors.map(blend::opaque_pixel).collect())
            } else {
                let mut layers = Layers::default();
                colors.for_each(|color| layers.push(Layer::new(color)));
                Strip::Translucent(layers)
            });
        }
        let first = (x - area.left + offset) as usize;
        match &self.strips[strip] {
            Some(Strip::Opaque(pixels)) => {
                row.copy_from_slice(&pixels[first..first + row.len()]);
            }
            Some(Strip::Translucent(layers)) => layers.blend(row, first),
            None => {}
        }
    }
}
