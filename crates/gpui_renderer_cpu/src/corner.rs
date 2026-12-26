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
    /// From the row `first` on. The one at `height` stands for all rows after it.
    rows: Vec<CornerRow>,
    first: i32,
    height: i32,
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
}

/// Row-invariant values for evaluating pixel coverage along one horizontal row of a corner.
struct RowShape<'a> {
    shape: &'a CornerShape,
    from_corner_y: f32,
    from_middle_y: f32,
    is_continuous: bool,
    reach: f32,
    y_near_corner: bool,
    border_y: f32,
    inner_y: f32,
    is_hard: bool,
    y_outer_sq: f32,
    outer_y: (f32, f32),
    inner_y_axis: (f32, f32),
}

impl<'a> RowShape<'a> {
    #[inline(always)]
    fn new(shape: &'a CornerShape, inside_y: f32) -> Self {
        let from_corner_y = -inside_y;
        let radius = shape.radius;
        let from_middle_y = from_corner_y + radius;
        let is_continuous = shape.curve == CornerCurve::Continuous && radius > 0.0;
        let reach = if is_continuous { shape.reach() } else { radius };
        let y_near_corner = from_corner_y >= -reach;
        let to_opposite_y = 2.0 * shape.half_size[1] - inside_y;
        let (border_y, inner_y) = if is_opposite_deeper(
            [inside_y, to_opposite_y],
            [shape.border[1], shape.opposite[1]],
        ) {
            let border = inner_edge(shape.opposite[1]);
            (border, border - to_opposite_y)
        } else {
            let border = inner_edge(shape.border[1]);
            (border, border - inside_y)
        };
        let is_hard = shape.has_border || shape.edges == StraightEdges::Hard;
        let y_outer_pos = from_middle_y.max(0.0);
        let y_outer_sq = y_outer_pos * y_outer_pos;
        let outer_y = if is_continuous {
            continuous_axis(from_corner_y, shape.half_size[1], radius)
        } else {
            (0.0, 0.0)
        };
        let inner_y_axis = if is_continuous && shape.has_border {
            continuous_axis(inner_y, shape.half_size[1] - border_y, radius - border_y)
        } else {
            (0.0, 0.0)
        };
        Self {
            shape,
            from_corner_y,
            from_middle_y,
            is_continuous,
            reach,
            y_near_corner,
            border_y,
            inner_y,
            is_hard,
            y_outer_sq,
            outer_y,
            inner_y_axis,
        }
    }

    /// How a pixel is covered whose center is `inside_x` inside the left edge.
    #[inline(always)]
    fn cover(&self, inside_x: f32) -> Cover {
        let shape = self.shape;
        // From here on everything is mirrored to the bottom right, as in the shaders of
        // `gpui_renderer_wgpu`.
        let from_corner_x = -inside_x;
        let radius = shape.radius;
        let from_middle_x = from_corner_x + radius;
        let is_near_corner = from_corner_x >= -self.reach && self.y_near_corner;

        let to_opposite_x = 2.0 * shape.half_size[0] - inside_x;
        let (border_x, inner_x) = if is_opposite_deeper(
            [inside_x, to_opposite_x],
            [shape.border[0], shape.opposite[0]],
        ) {
            let border = inner_edge(shape.opposite[0]);
            (border, border - to_opposite_x)
        } else {
            let border = inner_edge(shape.border[0]);
            (border, border - inside_x)
        };
        let border = [border_x, self.border_y];
        let past_border = -inner_x.max(self.inner_y);
        if self.is_hard && past_border > 0.5 && !is_near_corner {
            return Cover {
                whole: 1.0,
                border: 0.0,
            };
        }

        // The distances from the outer and the inner edge, negative on the border.
        let outer = if self.is_continuous {
            let (square_x, slope_x) = continuous_axis(from_corner_x, shape.half_size[0], radius);
            let square = square_x + self.outer_y.0;
            if square == 0.0 {
                from_corner_x.max(self.from_corner_y)
            } else {
                (square - square.sqrt()) / (slope_x + self.outer_y.1)
            }
        } else if radius == 0.0 {
            from_middle_x.max(self.from_middle_y)
        } else {
            let x_pos = from_middle_x.max(0.0);
            let along = from_middle_x.max(self.from_middle_y);
            (x_pos * x_pos + self.y_outer_sq).sqrt() + along.min(0.0) - radius
        };
        let whole = (0.5 - outer).clamp(0.0, 1.0);
        // The edge of a corner between two sides without a border is soft too.
        if whole == 0.0 || !shape.has_border || border == [inner_edge(0.0); 2] {
            return Cover { whole, border: 0.0 };
        }
        let radii = border.map(|width| radius - width);
        let is_straight = cfg!(gpui_overlapping_borders)
            && radii.iter().any(|radius| *radius <= 0.0)
            || !self.is_continuous && (from_middle_x <= 0.0 || self.from_middle_y <= 0.0);
        let inner = if is_straight {
            past_border
        } else if self.is_continuous {
            let (square_x, slope_x) =
                continuous_axis(inner_x, shape.half_size[0] - border_x, radii[0]);
            let square = square_x + self.inner_y_axis.0;
            -if square == 0.0 {
                inner_x.max(self.inner_y)
            } else {
                (square - square.sqrt()) / (slope_x + self.inner_y_axis.1)
            }
        } else if past_border < 0.0 {
            -1.0
        } else if border_x == self.border_y {
            -(outer + border_x)
        } else {
            // An approximation of the distance from an ellipse.
            let radii = radii.map(|radius| radius.max(1e-3));
            let circle = [from_middle_x / radii[0], self.from_middle_y / radii[1]];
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

/// A corner with more rows or columns than this, seen from its edges, only has the ones that are
/// drawn. All of them would take gigabytes, and most are outside the window.
const MOST_KEPT: i32 = 4096;

/// The rows and columns of a corner that are drawn, counted from its edges.
pub(crate) struct Seen {
    pub(crate) rows: Range<i32>,
    pub(crate) columns: Range<i32>,
}

impl Corner {
    /// How many columns and rows from the edges the corner differs from what is past it.
    fn extent(shape: &CornerShape) -> [i32; 2] {
        let reach = shape.reach();
        // Past these, all pixels of a row and all rows are alike, or belong to another corner.
        std::array::from_fn(|axis| {
            let past = if shape.opposite[axis] > 0.0 {
                f32::INFINITY
            } else {
                reach.max(shape.border[axis] + 0.5)
            };
            let past = past.min(shape.half_size[axis] + 1.0);
            ((past + shape.offset[axis]) as i32).saturating_add(1)
        })
    }

    /// Whether [`new`](Self::new) keeps only what is seen of this corner.
    pub(crate) fn is_too_large(shape: &CornerShape) -> bool {
        Self::extent(shape).iter().any(|length| *length > MOST_KEPT)
    }

    /// `seen` only matters if the corner [`is_too_large`](Self::is_too_large) to keep all of it.
    pub(crate) fn new(shape: &CornerShape, seen: Seen) -> Self {
        let [columns, rows] = Self::extent(shape);
        let is_cut = Self::is_too_large(shape);
        let (first_row, last_row) = if is_cut {
            let first = seen.rows.start.clamp(0, rows);
            (first, (seen.rows.end - 1).clamp(first, rows))
        } else {
            (0, rows)
        };
        let symmetric = shape.border[0] == shape.border[1]
            && shape.opposite == [0.0, 0.0]
            && shape.offset[0] == shape.offset[1]
            && shape.half_size[0] == shape.half_size[1]
            && columns == rows;
        let count = (last_row - first_row) as usize + 1;
        let capacity = count * 8;
        let mut corner = Self {
            first: first_row,
            height: rows,
            rows: Vec::with_capacity(count),
            left: Covers::with_capacity(capacity),
            right: Covers::with_capacity(capacity),
        };
        let mut scratch = Vec::new();
        for row in first_row..=last_row {
            let row_shape = RowShape::new(shape, row as f32 + 0.5 - shape.offset[1]);
            let cover = |column: i32| row_shape.cover(column as f32 + 0.5 - shape.offset[0]);
            let middle = cover(columns);
            let is_plain_middle = middle
                == Cover {
                    whole: 1.0,
                    border: 0.0,
                };
            if is_cut {
                let mut from = seen.columns.start.clamp(0, columns);
                let mut to = seen.columns.end.clamp(from, columns);
                // Without an edge from the other side, a search finds both ends of the pixels
                // that differ.
                if shape.opposite[0] == 0.0 {
                    let end = first_past(0..columns, |column| cover(column) == middle);
                    let start = first_past(0..end, |column| cover(column).whole > 0.0);
                    from = from.max(start);
                    to = to.min(end).max(from);
                }
                scratch.clear();
                for column in from..to {
                    scratch.push(cover(column));
                }
                corner.push_row(from, to, middle, &scratch);
                continue;
            }
            let circular_band = !row_shape.is_continuous
                && shape.opposite == [0.0, 0.0]
                && (!shape.has_border || shape.border[0] == shape.border[1])
                && row_shape.inner_y <= -0.5
                && row_shape.from_middle_y > 0.0
                && shape.radius > 0.0
                && is_plain_middle;
            if circular_band {
                let r = shape.radius;
                let r_out = r + 0.5;
                let d_out_sq = r_out * r_out - row_shape.y_outer_sq;
                let lo = if d_out_sq > 0.0 {
                    ((r - d_out_sq.sqrt() + shape.offset[0] - 0.5).floor() as i32 - 2)
                        .clamp(0, columns)
                } else {
                    columns
                };
                let border_width = if shape.has_border {
                    inner_edge(shape.border[0]).max(0.0)
                } else {
                    0.0
                };
                let r_in = (r - border_width - 0.5).max(0.0);
                let d_in_sq = r_in * r_in - row_shape.y_outer_sq;
                let hi = if d_in_sq > 0.0 {
                    ((r - d_in_sq.sqrt() + shape.offset[0] - 0.5).ceil() as i32 + 2)
                        .clamp(lo, columns)
                } else {
                    (r.max(border_width + 0.5) + shape.offset[0] + 2.0).min(columns as f32) as i32
                }
                .clamp(lo, columns);
                scratch.clear();
                for column in lo..hi {
                    scratch.push(cover(column));
                }
                let end_rel = scratch
                    .iter()
                    .rposition(|&pixel| pixel != middle)
                    .map_or(0, |last| last + 1);
                let start_rel = scratch[..end_rel]
                    .iter()
                    .position(|&pixel| pixel.whole > 0.0)
                    .unwrap_or(end_rel);
                // Without any other pixel, all are like the middle.
                let (start, end) = if end_rel == 0 {
                    (0, 0)
                } else {
                    (lo + start_rel as i32, lo + end_rel as i32)
                };
                corner.push_row(start, end, middle, &scratch[start_rel..end_rel]);
                continue;
            }
            if columns > 64 && shape.opposite[0] == 0.0 {
                // A circle that is larger than the window has millions of pixels at its corner. Its
                // edges are far apart, so that a search finds them without looking at all of these.
                let end = first_past(0..columns, |column| cover(column) == middle);
                let start = first_past(0..end, |column| cover(column).whole > 0.0);
                scratch.clear();
                for column in start..end {
                    scratch.push(cover(column));
                }
                corner.push_row(start, end, middle, &scratch);
                continue;
            }
            scratch.clear();
            let mirror_columns = if symmetric { row.min(columns) } else { 0 };
            for column in 0..mirror_columns {
                let prev = corner.rows[column as usize];
                let pixel = if row < prev.start {
                    Cover::default()
                } else if row >= prev.end {
                    prev.middle
                } else {
                    let index = prev.first + (row - prev.start) as usize;
                    Cover {
                        whole: corner.left.whole[index],
                        border: corner.left.border[index],
                    }
                };
                scratch.push(pixel);
            }
            for column in mirror_columns..columns {
                scratch.push(cover(column));
            }
            let end = scratch
                .iter()
                .rposition(|&pixel| pixel != middle)
                .map_or(0, |last| last + 1);
            let start = scratch[..end]
                .iter()
                .position(|&pixel| pixel.whole > 0.0)
                .unwrap_or(end);
            corner.push_row(start as i32, end as i32, middle, &scratch[start..end]);
        }
        corner
    }

    fn push_row(&mut self, start: i32, end: i32, middle: Cover, pixels: &[Cover]) {
        let first = self.left.whole.len();
        self.rows.push(CornerRow {
            start,
            end,
            middle,
            first,
        });
        for &pixel in pixels {
            self.left.push(pixel);
        }
        let Covers { whole, border } = &self.left;
        self.right.whole.extend(whole[first..].iter().rev());
        self.right.border.extend(border[first..].iter().rev());
    }

    /// After how many rows from the edge all others are alike.
    pub(crate) fn height(&self) -> i32 {
        self.height
    }

    /// The row with this number from the edge.
    pub(crate) fn row(&self, row: u32) -> &CornerRow {
        let row = row.min(self.height as u32) as i32;
        &self.rows[((row - self.first).max(0) as usize).min(self.rows.len() - 1)]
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
    fn with_capacity(capacity: usize) -> Self {
        Self {
            whole: Vec::with_capacity(capacity),
            border: Vec::with_capacity(capacity),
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

/// One axis of Core Animation's continuous corner curve.
/// See `continuous_corner_sdf` in the shaders of `gpui_renderer_wgpu`.
#[inline(always)]
fn continuous_axis(from_corner: f32, half_size: f32, radius: f32) -> (f32, f32) {
    let extension = CONTINUOUS_CORNER_REACH - 1.0;
    let circle = from_corner / radius + 1.0;
    let bend = ((1.14 - extension - circle) / 1.14).clamp(0.0, 1.0);
    let bend_squared = bend * bend;
    let curve =
        (circle + bend_squared * (0.28182 + bend * (0.672913 - 0.426068 * bend_squared))).max(0.0);
    let curve_slope = 1.0 - bend * (0.494421 + bend * (1.770824 - 1.868719 * bend_squared));
    let arc = circle.max(0.0);
    let blend = ((half_size / radius - 1.0) / extension).clamp(0.0, 1.0);
    let mix = |from: f32, to: f32| from + (to - from) * blend;
    (
        mix(arc * arc, curve * curve),
        mix(arc, curve * curve_slope) / radius,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn everything() -> Seen {
        Seen {
            rows: 0..i32::MAX,
            columns: 0..i32::MAX,
        }
    }

    fn reference_continuous(from_corner: [f32; 2], half_size: [f32; 2], radii: [f32; 2]) -> f32 {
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

    fn reference_cover(shape: &CornerShape, inside: [f32; 2]) -> Cover {
        let from_corner = inside.map(|distance| -distance);
        let radius = shape.radius;
        let from_middle = from_corner.map(|distance| distance + radius);
        let is_continuous = shape.curve == CornerCurve::Continuous && radius > 0.0;
        let reach = if is_continuous { shape.reach() } else { radius };
        let is_near_corner = from_corner.iter().all(|distance| *distance >= -reach);
        let [(border_x, inner_x), (border_y, inner_y)] = [0, 1].map(|axis| {
            let to_opposite = 2.0 * shape.half_size[axis] - inside[axis];
            if is_opposite_deeper(
                [inside[axis], to_opposite],
                [shape.border[axis], shape.opposite[axis]],
            ) {
                let border = inner_edge(shape.opposite[axis]);
                (border, border - to_opposite)
            } else {
                let border = inner_edge(shape.border[axis]);
                (border, border - inside[axis])
            }
        });
        let border = [border_x, border_y];
        let from_inner_corner = [inner_x, inner_y];
        let past_border = -from_inner_corner[0].max(from_inner_corner[1]);
        let is_hard = shape.has_border || shape.edges == StraightEdges::Hard;
        if is_hard && past_border > 0.5 && !is_near_corner {
            return Cover {
                whole: 1.0,
                border: 0.0,
            };
        }
        let outer = if is_continuous {
            reference_continuous(from_corner, shape.half_size, [radius; 2])
        } else if radius == 0.0 {
            from_middle[0].max(from_middle[1])
        } else {
            let [x, y] = from_middle.map(|distance| distance.max(0.0));
            (x * x + y * y).sqrt() + from_middle[0].max(from_middle[1]).min(0.0) - radius
        };
        let whole = (0.5 - outer).clamp(0.0, 1.0);
        if !shape.has_border || border == [inner_edge(0.0); 2] {
            return Cover { whole, border: 0.0 };
        }
        let radii = border.map(|width| radius - width);
        let is_straight = cfg!(gpui_overlapping_borders)
            && radii.iter().any(|radius| *radius <= 0.0)
            || !is_continuous && from_middle.iter().any(|distance| *distance <= 0.0);
        let inner = if is_straight {
            past_border
        } else if is_continuous {
            let half_size = [
                shape.half_size[0] - border[0],
                shape.half_size[1] - border[1],
            ];
            -reference_continuous(from_inner_corner, half_size, radii)
        } else if past_border < 0.0 {
            -1.0
        } else if border[0] == border[1] {
            -(outer + border[0])
        } else {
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

    fn assert_matches_reference(shape: &CornerShape) {
        let reach = shape.reach();
        let [columns, rows]: [i32; 2] = std::array::from_fn(|axis| {
            let past = if shape.opposite[axis] > 0.0 {
                f32::INFINITY
            } else {
                reach.max(shape.border[axis] + 0.5)
            };
            let past = past.min(shape.half_size[axis] + 1.0);
            (past + shape.offset[axis]) as i32 + 1
        });
        let got = Corner::new(shape, everything());
        assert_eq!(got.rows.len(), rows as usize + 1);
        for row in 0..=rows {
            let inside_y = row as f32 + 0.5 - shape.offset[1];
            let cover = |column: i32| {
                reference_cover(shape, [column as f32 + 0.5 - shape.offset[0], inside_y])
            };
            let middle = cover(columns);
            let last = (0..columns).rfind(|&column| cover(column) != middle);
            let end = last.map_or(0, |last| last + 1);
            let start = (0..end)
                .find(|&column| cover(column).whole > 0.0)
                .unwrap_or(end);
            let actual = got.rows[row as usize];
            assert_eq!(
                (actual.start, actual.end),
                (start, end),
                "r={} b={:?} o={:?} off={:?} hs={:?} row={row}",
                shape.radius,
                shape.border,
                shape.opposite,
                shape.offset,
                shape.half_size
            );
            assert_eq!(actual.middle.whole.to_bits(), middle.whole.to_bits());
            assert_eq!(actual.middle.border.to_bits(), middle.border.to_bits());
            let (lw, lb) = got.covers(&actual, false);
            let (rw, rb) = got.covers(&actual, true);
            for (index, column) in (start..end).enumerate() {
                let expected = cover(column);
                assert_eq!(
                    lw[index].to_bits(),
                    expected.whole.to_bits(),
                    "lw r={} row={row} col={column}",
                    shape.radius
                );
                assert_eq!(
                    lb[index].to_bits(),
                    expected.border.to_bits(),
                    "lb r={} row={row} col={column}",
                    shape.radius
                );
                let rev = (end - start) as usize - 1 - index;
                assert_eq!(
                    rw[rev].to_bits(),
                    expected.whole.to_bits(),
                    "rw r={} row={row} col={column}",
                    shape.radius
                );
                assert_eq!(
                    rb[rev].to_bits(),
                    expected.border.to_bits(),
                    "rb r={} row={row} col={column}",
                    shape.radius
                );
            }
        }
    }

    #[test]
    fn circular_corners_match_reference_bit_for_bit() {
        for curve in [CornerCurve::Circular] {
            for edges in [StraightEdges::Hard, StraightEdges::Soft] {
                for radius in [0.0, 0.25, 0.5, 1.0, 2.0, 4.0, 8.3, 16.0, 40.7, 72.1] {
                    for (has_border, border) in [
                        (false, [0.0, 0.0]),
                        (true, [0.0, 0.0]),
                        (true, [0.5, 0.5]),
                        (true, [2.0, 2.0]),
                        (true, [3.5, 3.5]),
                        (true, [1.0, 3.0]),
                        (true, [4.0, 0.0]),
                        (true, [8.0, 8.0]),
                    ] {
                        for offset in [[0.0, 0.0], [0.25, 0.5], [0.5, 0.5], [0.9, 0.1]] {
                            assert_matches_reference(&CornerShape {
                                radius,
                                curve,
                                edges,
                                border,
                                opposite: [0.0, 0.0],
                                has_border,
                                offset,
                                half_size: [f32::INFINITY, f32::INFINITY],
                            });
                        }
                    }
                }
            }
        }
    }

    /// The first row with a corner has a free pixel and then only covered ones.
    #[test]
    fn a_box_just_before_a_pixel_line_leaves_that_pixel_free() {
        let shape = CornerShape {
            radius: 23.456793,
            curve: CornerCurve::Circular,
            edges: StraightEdges::Soft,
            border: [0.0, 0.0],
            opposite: [0.0, 0.0],
            has_border: false,
            offset: [1.0_f32.next_down(), 0.04411437],
            half_size: [f32::INFINITY, f32::INFINITY],
        };
        assert_matches_reference(&shape);
        let free = |row: &CornerRow| row.start == row.end && row.end > 0;
        assert!(Corner::new(&shape, everything()).rows.iter().any(free));
    }

    #[test]
    fn continuous_and_opposite_border_corners_match_reference_bit_for_bit() {
        for radius in [0.0, 2.0, 8.5, 20.0, 45.0] {
            for (has_border, border) in [
                (false, [0.0, 0.0]),
                (true, [0.0, 0.0]),
                (true, [2.0, 2.0]),
                (true, [1.0, 3.0]),
            ] {
                for half_size in [[f32::INFINITY, f32::INFINITY], [85.0, 55.0], [10.0, 10.0]] {
                    for offset in [[0.0, 0.0], [0.25, 0.5]] {
                        assert_matches_reference(&CornerShape {
                            radius,
                            curve: CornerCurve::Continuous,
                            edges: StraightEdges::Hard,
                            border,
                            opposite: [0.0, 0.0],
                            has_border,
                            offset,
                            half_size,
                        });
                    }
                }
            }
        }
        assert_matches_reference(&CornerShape {
            radius: 12.0,
            curve: CornerCurve::Circular,
            edges: StraightEdges::Hard,
            border: [2.0, 3.0],
            opposite: [4.0, 2.0],
            has_border: true,
            offset: [0.25, 0.5],
            half_size: [20.0, 18.0],
        });
        assert_matches_reference(&CornerShape {
            radius: 12.0,
            curve: CornerCurve::Continuous,
            edges: StraightEdges::Hard,
            border: [2.0, 2.0],
            opposite: [4.0, 4.0],
            has_border: true,
            offset: [0.0, 0.0],
            half_size: [20.0, 20.0],
        });
    }
}
