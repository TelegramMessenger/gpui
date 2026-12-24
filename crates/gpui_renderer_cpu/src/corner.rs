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
    #[inline]
    fn cover_axes(
        &self,
        x: AxisSample,
        y: AxisSample,
        is_continuous: bool,
        is_hard: bool,
    ) -> Cover {
        let past_border = -x.inner.max(y.inner);
        if is_hard && past_border > 0.5 && !(x.near_corner && y.near_corner) {
            return Cover {
                whole: 1.0,
                border: 0.0,
            };
        }

        // The distances from the outer and the inner edge, negative on the border.
        let outer = if is_continuous {
            combine_continuous(x.outer_cont, y.outer_cont, x.from_corner, y.from_corner)
        } else {
            circular_corner_distance([x.from_middle, y.from_middle], self.radius)
        };
        let whole = (0.5 - outer).clamp(0.0, 1.0);
        if !self.has_border {
            return Cover { whole, border: 0.0 };
        }
        let radii = [self.radius - x.border, self.radius - y.border];
        let is_straight = cfg!(gpui_overlapping_borders) && (radii[0] <= 0.0 || radii[1] <= 0.0)
            || !is_continuous && (x.from_middle <= 0.0 || y.from_middle <= 0.0);
        let inner = if is_straight {
            past_border
        } else if is_continuous {
            -combine_continuous(x.inner_cont, y.inner_cont, x.inner, y.inner)
        } else if past_border < 0.0 {
            -1.0
        } else if x.border == y.border {
            -(outer + x.border)
        } else {
            // An approximation of the distance from an ellipse.
            let radii = radii.map(|radius| radius.max(1e-3));
            let circle = [x.from_middle / radii[0], y.from_middle / radii[1]];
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

#[derive(Clone, Copy, Default)]
struct ContinuousAxis {
    square: f32,
    slope: f32,
}

#[derive(Clone, Copy, Default)]
struct AxisSample {
    from_corner: f32,
    from_middle: f32,
    near_corner: bool,
    border: f32,
    inner: f32,
    outer_cont: ContinuousAxis,
    inner_cont: ContinuousAxis,
}

impl AxisSample {
    #[inline]
    fn new(shape: &CornerShape, pixel: i32, axis: usize, is_continuous: bool, reach: f32) -> Self {
        let inside = pixel as f32 + 0.5 - shape.offset[axis];
        // From here on everything is mirrored to the bottom right, as in the shaders of
        // `gpui_renderer_wgpu`.
        let from_corner = -inside;
        let radius = shape.radius;
        let from_middle = from_corner + radius;
        let near_corner = from_corner >= -reach;
        let to_opposite = 2.0 * shape.half_size[axis] - inside;
        let (border, inner) = if is_opposite_deeper(
            [inside, to_opposite],
            [shape.border[axis], shape.opposite[axis]],
        ) {
            let border = inner_edge(shape.opposite[axis]);
            (border, border - to_opposite)
        } else {
            let border = inner_edge(shape.border[axis]);
            (border, border - inside)
        };
        let outer_cont = if is_continuous {
            continuous_axis(from_corner, shape.half_size[axis], radius)
        } else {
            ContinuousAxis::default()
        };
        let inner_cont = if shape.has_border && is_continuous {
            let inner_radius = radius - border;
            if inner_radius > 0.0 || !cfg!(gpui_overlapping_borders) {
                continuous_axis(inner, shape.half_size[axis] - border, inner_radius)
            } else {
                ContinuousAxis::default()
            }
        } else {
            ContinuousAxis::default()
        };
        Self {
            from_corner,
            from_middle,
            near_corner,
            border,
            inner,
            outer_cont,
            inner_cont,
        }
    }
}

impl Corner {
    pub(crate) fn new(shape: &CornerShape) -> Self {
        let reach = shape.reach();
        let is_continuous = shape.curve == CornerCurve::Continuous && shape.radius > 0.0;
        let effective_reach = if is_continuous { reach } else { shape.radius };
        let is_hard = shape.has_border || shape.edges == StraightEdges::Hard;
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
        let estimated = (rows as usize + 1) * 4;
        let mut corner = Self {
            rows: Vec::with_capacity(rows as usize + 1),
            left: Covers::with_capacity(estimated, shape.has_border),
            right: Covers::with_capacity(estimated, shape.has_border),
        };
        // Precompute the separable x-axis samples when the corner fits in a small stack buffer,
        // avoiding O(rows * columns) polynomial evaluations on continuous corners.
        let mut stack_x = [AxisSample::default(); 65];
        let precomputed_x = if columns <= 64 {
            for column in 0..=columns {
                stack_x[column as usize] =
                    AxisSample::new(shape, column, 0, is_continuous, effective_reach);
            }
            Some(&stack_x[..=columns as usize])
        } else {
            None
        };
        let use_binary_search = columns > 12 && shape.opposite[0] == 0.0;
        for row in 0..=rows {
            let y_sample = AxisSample::new(shape, row, 1, is_continuous, effective_reach);
            let cover = |column: i32| {
                let x_sample = match precomputed_x {
                    Some(samples) => samples[column as usize],
                    None => AxisSample::new(shape, column, 0, is_continuous, effective_reach),
                };
                shape.cover_axes(x_sample, y_sample, is_continuous, is_hard)
            };
            let middle = cover(columns);
            let is_middle = |column| cover(column) == middle;
            let is_covered = |column| cover(column).whole > 0.0;
            // A circle that is larger than the window has millions of pixels at its corner. Its
            // edges are far apart, so that a search finds them without looking at all of these.
            let (start, end) = if use_binary_search {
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
            if shape.has_border {
                (start..end).for_each(|column| corner.left.push(cover(column)));
                let Covers { whole, border } = &corner.left;
                corner.right.whole.extend(whole[first..].iter().rev());
                corner.right.border.extend(border[first..].iter().rev());
            } else {
                (start..end).for_each(|column| corner.left.whole.push(cover(column).whole));
                corner
                    .right
                    .whole
                    .extend(corner.left.whole[first..].iter().rev());
            }
        }
        if !shape.has_border {
            let len = corner.left.whole.len();
            corner.left.border.resize(len, 0.0);
            corner.right.border.resize(len, 0.0);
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
    fn with_capacity(capacity: usize, has_border: bool) -> Self {
        Self {
            whole: Vec::with_capacity(capacity),
            border: if has_border {
                Vec::with_capacity(capacity)
            } else {
                Vec::new()
            },
        }
    }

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

/// One axis's contribution to Core Animation's continuous corner SDF.
/// See `continuous_corner_sdf` in the shaders of `gpui_renderer_wgpu`.
#[inline]
fn continuous_axis(from_corner: f32, half_size: f32, radius: f32) -> ContinuousAxis {
    const EXTENSION: f32 = CONTINUOUS_CORNER_REACH - 1.0;
    let circle = from_corner / radius + 1.0;
    let bend = ((1.14 - EXTENSION - circle) / 1.14).clamp(0.0, 1.0);
    let bend_squared = bend * bend;
    let curve =
        (circle + bend_squared * (0.28182 + bend * (0.672913 - 0.426068 * bend_squared))).max(0.0);
    let curve_slope = 1.0 - bend * (0.494421 + bend * (1.770824 - 1.868719 * bend_squared));
    let arc = circle.max(0.0);
    let blend = ((half_size / radius - 1.0) / EXTENSION).clamp(0.0, 1.0);
    let mix = |from: f32, to: f32| from + (to - from) * blend;
    ContinuousAxis {
        square: mix(arc * arc, curve * curve),
        slope: mix(arc, curve * curve_slope) / radius,
    }
}

#[inline]
fn combine_continuous(
    x: ContinuousAxis,
    y: ContinuousAxis,
    from_corner_x: f32,
    from_corner_y: f32,
) -> f32 {
    let square = x.square + y.square;
    if square == 0.0 {
        return from_corner_x.max(from_corner_y);
    }
    let slope = x.slope + y.slope;
    (square - square.sqrt()) / slope
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuous_corner_separable_table_matches_direct_evaluation() {
        for has_border in [false, true] {
            for radius in [8.0f32, 24.0, 72.0] {
                let shape = CornerShape {
                    radius,
                    curve: CornerCurve::Continuous,
                    edges: StraightEdges::Hard,
                    border: if has_border { [2.0, 1.5] } else { [0.0, 0.0] },
                    opposite: [0.0, 0.0],
                    has_border,
                    offset: [0.25, 0.5],
                    half_size: [120.0, 90.0],
                }
                .simplified();
                let corner = Corner::new(&shape);
                let reach = shape.reach();
                for row_index in 0..=corner.height() as u32 {
                    let row = corner.row(row_index);
                    let (whole, border) = corner.covers(row, false);
                    assert_eq!(whole.len(), border.len());
                    let y = AxisSample::new(&shape, row_index as i32, 1, true, reach);
                    for (offset, (&actual_whole, &actual_border)) in
                        whole.iter().zip(border).enumerate()
                    {
                        let column = row.start + offset as i32;
                        let x = AxisSample::new(&shape, column, 0, true, reach);
                        let expected = shape.cover_axes(x, y, true, true);
                        assert_eq!(actual_whole, expected.whole);
                        assert_eq!(actual_border, expected.border);
                    }
                }
            }
        }
    }
}
