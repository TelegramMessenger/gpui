//! How much of each pixel the corner of a box covers.

#[cfg(gpui_corner_curve)]
pub(crate) use gpui::CornerCurve;

#[cfg(not(gpui_corner_curve))]
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum CornerCurve {
    Circular,
    Continuous,
}

macro_rules! curve {
    ($primitive:expr) => {{
        #[cfg(gpui_corner_curve)]
        {
            $primitive.corner_curve
        }
        #[cfg(not(gpui_corner_curve))]
        {
            $crate::corner::CornerCurve::Circular
        }
    }};
}
pub(crate) use curve;

use std::ops::Range;

use crate::cache::Key;

/// How far from a corner a continuous curve leaves the edge, in radii.
const CONTINUOUS_CORNER_REACH: f32 = 1.528665;

/// What happens where a straight edge without a border runs through a pixel.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum StraightEdges {
    /// The pixel is covered partly.
    Soft,
    /// The pixel is covered completely or not at all.
    Hard,
}

/// Everything that the pixels at a corner depend on. All corners are mirrored to the top left.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct CornerShape {
    pub(crate) radius: f32,
    pub(crate) curve: CornerCurve,
    pub(crate) edges: StraightEdges,
    /// The widths of the borders on the left and at the top, or zero.
    pub(crate) border: [f32; 2],
    /// The widths of the borders on the right and at the bottom, or zero if they don't reach past
    /// the middle of the box.
    pub(crate) opposite: [f32; 2],
    pub(crate) has_border: bool,
    /// How far the edges are to the right of and below the line between two pixels.
    pub(crate) offset: [f32; 2],
    /// Half the size of the box, or infinity where that is so large that it doesn't matter.
    pub(crate) half_size: [f32; 2],
}

/// How much of a pixel a box covers, and its border.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Cover {
    pub(crate) whole: f32,
    pub(crate) border: f32,
}

/// The pixels at a corner, computed once for all boxes that have such a corner.
pub(crate) struct Corner {
    /// The last one stands for all rows after it.
    rows: Vec<CornerRow>,
    /// The pixels of all rows from left to right, with the corner on the left and on the right.
    left: Covers,
    right: Covers,
}

#[derive(Default)]
struct Covers {
    whole: Vec<f32>,
    border: Vec<f32>,
}

/// One row at a corner. Pixels are counted from the edge.
#[derive(Clone, Copy)]
pub(crate) struct CornerRow {
    /// The first pixel that is covered at all.
    pub(crate) start: i32,
    /// From this pixel on, all are covered like `middle`.
    pub(crate) end: i32,
    pub(crate) middle: Cover,
    /// Where the pixels between `start` and `end` are.
    first: usize,
}

impl CornerShape {
    /// The bits of all fields.
    pub(crate) fn key(&self) -> Key<10> {
        let Self {
            radius,
            curve,
            edges,
            border: [border_x, border_y],
            opposite: [opposite_x, opposite_y],
            has_border,
            offset: [offset_x, offset_y],
            half_size: [half_width, half_height],
        } = *self;
        let [a, b, c, d, e, f, g, h, i] = [
            radius,
            border_x,
            border_y,
            opposite_x,
            opposite_y,
            offset_x,
            offset_y,
            half_width,
            half_height,
        ]
        .map(f32::to_bits);
        let kind = (curve as u32) << 2 | (edges as u32) << 1 | u32::from(has_border);
        [kind, a, b, c, d, e, f, g, h, i]
    }

    /// Forgets the size of the box if the curve ends before the middle of each side, so that
    /// boxes of different sizes share their corners.
    pub(crate) fn simplified(mut self) -> Self {
        let reach = self.reach() + 1.0;
        for axis in 0..2 {
            let half = self.half_size[axis];
            if self.opposite[axis] <= half - 0.5 {
                self.opposite[axis] = 0.0;
            }
            if half >= reach && self.opposite[axis] == 0.0 {
                self.half_size[axis] = f32::INFINITY;
            }
        }
        self
    }

    /// How far from the edges the corner makes a difference.
    fn reach(&self) -> f32 {
        match self.curve {
            CornerCurve::Circular => self.radius,
            CornerCurve::Continuous => self.radius * CONTINUOUS_CORNER_REACH,
        }
    }

    /// How a pixel is covered whose center is this far inside the left and the upper edge.
    fn cover(&self, inside: [f32; 2]) -> Cover {
        // From here on everything is mirrored to the bottom right, as in the shaders of
        // `gpui_renderer_wgpu`.
        let from_corner = inside.map(|distance| -distance);
        let radius = self.radius;
        let from_middle = from_corner.map(|distance| distance + radius);
        let is_continuous = self.curve == CornerCurve::Continuous && radius > 0.0;
        let reach = if is_continuous { self.reach() } else { radius };
        let is_near_corner = from_corner.iter().all(|distance| *distance >= -reach);

        let [(border_x, inner_x), (border_y, inner_y)] = [0, 1].map(|axis| {
            let to_opposite = 2.0 * self.half_size[axis] - inside[axis];
            if is_opposite_deeper(
                [inside[axis], to_opposite],
                [self.border[axis], self.opposite[axis]],
            ) {
                let border = inner_edge(self.opposite[axis]);
                (border, border - to_opposite)
            } else {
                let border = inner_edge(self.border[axis]);
                (border, border - inside[axis])
            }
        });
        let border = [border_x, border_y];
        let from_inner_corner = [inner_x, inner_y];
        let past_border = -from_inner_corner[0].max(from_inner_corner[1]);
        let is_hard = self.has_border || self.edges == StraightEdges::Hard;
        if is_hard && past_border > 0.5 && !is_near_corner {
            return Cover {
                whole: 1.0,
                border: 0.0,
            };
        }

        // The distances from the outer and the inner edge, negative on the border.
        let outer = if is_continuous {
            continuous_corner_distance(from_corner, self.half_size, [radius; 2])
        } else {
            circular_corner_distance(from_middle, radius)
        };
        let whole = (0.5 - outer).clamp(0.0, 1.0);
        // The edge of a corner between two sides without a border is soft too.
        if !self.has_border || border == [inner_edge(0.0); 2] {
            return Cover { whole, border: 0.0 };
        }
        let radii = border.map(|width| radius - width);
        let is_straight = cfg!(gpui_overlapping_borders)
            && radii.iter().any(|radius| *radius <= 0.0)
            || !is_continuous && from_middle.iter().any(|distance| *distance <= 0.0);
        let inner = if is_straight {
            past_border
        } else if is_continuous {
            let half_size = [self.half_size[0] - border[0], self.half_size[1] - border[1]];
            -continuous_corner_distance(from_inner_corner, half_size, radii)
        } else if past_border < 0.0 {
            -1.0
        } else if border[0] == border[1] {
            -(outer + border[0])
        } else {
            // An approximation of the distance from an ellipse.
            let radii = radii.map(|radius| radius.max(1e-3));
            let circle: [f32; 2] = std::array::from_fn(|axis| from_middle[axis] / radii[axis]);
            let length = circle[0].hypot(circle[1]);
            let gradient = (circle[0] / radii[0]).hypot(circle[1] / radii[1]) / length;
            (1.0 - length) / gradient
        };
        Cover {
            whole,
            border: if inner.max(outer) < 0.5 {
                (0.5 - inner).clamp(0.0, 1.0) * whole
            } else {
                0.0
            },
        }
    }
}

impl Corner {
    pub(crate) fn new(shape: &CornerShape) -> Self {
        let reach = shape.reach();
        // Past these, all pixels of a row and all rows are alike, or belong to another corner.
        let [columns, rows]: [i32; 2] = std::array::from_fn(|axis| {
            let past = if shape.opposite[axis] > 0.0 {
                f32::INFINITY
            } else {
                reach.max(shape.border[axis] + 0.5)
            };
            let past = past.min(shape.half_size[axis] + 1.0);
            (past + shape.offset[axis]) as i32 + 1
        });
        let mut corner = Self {
            rows: Vec::with_capacity(rows as usize + 1),
            left: Covers::default(),
            right: Covers::default(),
        };
        for row in 0..=rows {
            let inside = |pixel: i32, axis: usize| pixel as f32 + 0.5 - shape.offset[axis];
            let cover = |column: i32| shape.cover([inside(column, 0), inside(row, 1)]);
            let middle = cover(columns);
            let is_middle = |column| cover(column) == middle;
            let is_covered = |column| cover(column).whole > 0.0;
            // A circle that is larger than the window has millions of pixels at its corner. Its
            // edges are far apart, so that a search finds them without looking at all of these.
            let (start, end) = if columns > 64 && shape.opposite[0] == 0.0 {
                let end = first_past(0..columns, is_middle);
                (first_past(0..end, is_covered), end)
            } else {
                let last = (0..columns).rfind(|column| !is_middle(*column));
                let end = last.map_or(0, |last| last + 1);
                let start = (0..end).find(|column| is_covered(*column));
                (start.unwrap_or(end), end)
            };
            let first = corner.left.whole.len();
            corner.rows.push(CornerRow {
                start,
                end,
                middle,
                first,
            });
            (start..end).for_each(|column| corner.left.push(cover(column)));
            let Covers { whole, border } = &corner.left;
            corner.right.whole.extend(whole[first..].iter().rev());
            corner.right.border.extend(border[first..].iter().rev());
        }
        corner
    }

    /// After how many rows from the edge all others are alike.
    pub(crate) fn height(&self) -> i32 {
        self.rows.len() as i32 - 1
    }

    /// The row with this number from the edge.
    pub(crate) fn row(&self, row: u32) -> &CornerRow {
        &self.rows[(row as usize).min(self.rows.len() - 1)]
    }

    /// The covers of the pixels between the start and the end of a row, from left to right. The
    /// first slice is for the whole box and the second for the border.
    pub(crate) fn covers(&self, row: &CornerRow, is_right: bool) -> (&[f32], &[f32]) {
        let covers = if is_right { &self.right } else { &self.left };
        let pixels = row.first..row.first + (row.end - row.start) as usize;
        (&covers.whole[pixels.clone()], &covers.border[pixels])
    }
}

impl Covers {
    fn push(&mut self, Cover { whole, border }: Cover) {
        self.whole.push(whole);
        self.border.push(border);
    }
}

/// The first pixel of a range that is past an edge, if all after it are too.
fn first_past(pixels: Range<i32>, is_past: impl Fn(i32) -> bool) -> i32 {
    let Range { mut start, mut end } = pixels;
    while start < end {
        let middle = start + (end - start) / 2;
        if is_past(middle) {
            end = middle;
        } else {
            start = middle + 1;
        }
    }
    start
}

/// Whether a pixel belongs to the border on the opposite side and not to the one on its own side
/// of the box, given its distances from both edges and their borders' widths. A wide border can
/// reach past the middle.
pub(crate) fn is_opposite_deeper(distances: [f32; 2], widths: [f32; 2]) -> bool {
    let [own, opposite] = [distances[0] - widths[0], distances[1] - widths[1]];
    cfg!(gpui_overlapping_borders) && own.min(opposite) < 0.5 && opposite < own
}

/// How far the inner edge of a border is from the outer one. Where there is no border, it is
/// moved out so far that it doesn't show up as antialiasing.
pub(crate) fn inner_edge(border_width: f32) -> f32 {
    if border_width == 0.0 {
        -0.5
    } else {
        border_width
    }
}

/// The signed distance from the edge of a box, negative inside. `from_middle` is the vector from
/// the middle of the corner's circle.
fn circular_corner_distance(from_middle: [f32; 2], radius: f32) -> f32 {
    let along = from_middle[0].max(from_middle[1]);
    if radius == 0.0 {
        return along;
    }
    let [x, y] = from_middle.map(|distance| distance.max(0.0));
    (x * x + y * y).sqrt() + along.min(0.0) - radius
}

/// The distance from the edge of a box whose corners follow Core Animation's continuous curve.
/// See `continuous_corner_sdf` in the shaders of `gpui_renderer_wgpu`.
fn continuous_corner_distance(from_corner: [f32; 2], half_size: [f32; 2], radii: [f32; 2]) -> f32 {
    let extension = CONTINUOUS_CORNER_REACH - 1.0;
    let mut square = 0.0;
    let mut slope = 0.0;
    for axis in 0..2 {
        let circle = from_corner[axis] / radii[axis] + 1.0;
        let bend = ((1.14 - extension - circle) / 1.14).clamp(0.0, 1.0);
        let bend_squared = bend * bend;
        let curve = (circle
            + bend_squared * (0.28182 + bend * (0.672913 - 0.426068 * bend_squared)))
            .max(0.0);
        let curve_slope = 1.0 - bend * (0.494421 + bend * (1.770824 - 1.868719 * bend_squared));
        let arc = circle.max(0.0);
        let blend = ((half_size[axis] / radii[axis] - 1.0) / extension).clamp(0.0, 1.0);
        let mix = |from: f32, to: f32| from + (to - from) * blend;
        square += mix(arc * arc, curve * curve);
        slope += mix(arc, curve * curve_slope) / radii[axis];
    }
    if square == 0.0 {
        return from_corner[0].max(from_corner[1]);
    }
    (square - square.sqrt()) / slope
}
