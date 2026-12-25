//! Filled paths.
//!
//! The shaders of the other renderers compute the winding number at every pixel from the curves
//! that its tile lists. It comes from two rays, to the left and up, whose crossings with a curve
//! count partly within half a pixel. Here every curve is crossed only once per row and once per
//! column of the tile, and adds the difference it makes to the pixels at the crossing. Adding
//! these up along the rows and down the columns gives the same winding numbers.

use crate::DamageRegion;
use gpui::{Bounds, PaintedPath, PathCurve, PathTile, Point, ScaledPixels};

use crate::{
    Canvas,
    blend::{self, with_four},
    gradient::Ramps,
    paint::{BackgroundPaint, Paint, Strips},
    renderer::covered,
};

/// Draws paths, and keeps the memory for a tile.
#[derive(Default)]
pub(crate) struct Paths {
    /// Of the ray to the left.
    left: Crossings,
    /// Of the ray up.
    up: Crossings,
    /// The winding number along the ray up, for each column of the current row.
    winding_up: Vec<f32>,
    coverage: Vec<f32>,
    weights: Vec<u16>,
}

/// The crossings of the rays in one direction, row by row for each pixel.
#[derive(Default)]
struct Crossings {
    /// How much the winding number differs from that of the pixel before.
    steps: Vec<f32>,
    /// How close the closest crossing is: 1 at the center of the pixel and 0 at its edge.
    closeness: Vec<f32>,
    /// How much the winding number at the first pixel differs from that of the row or column
    /// before.
    first_steps: Vec<f32>,
}

impl Crossings {
    fn reset(&mut self, pixels: usize, lines: usize) {
        for (values, length) in [
            (&mut self.steps, pixels),
            (&mut self.closeness, pixels),
            (&mut self.first_steps, lines),
        ] {
            values.clear();
            values.resize(length, 0.0);
        }
    }

    /// Adds `step` to the winding number of the pixels after a crossing. `pixel` is the index of
    /// the one it is in, `next` that of the pixel after it, and `covered` how much of the pixel
    /// is after the crossing.
    fn add(&mut self, pixel: usize, next: Option<usize>, covered: f32, step: f32) {
        self.steps[pixel] += step * covered;
        if let Some(next) = next {
            self.steps[next] += step * (1.0 - covered);
        }
        let closeness = 1.0 - 2.0 * (covered - 0.5).abs();
        self.closeness[pixel] = self.closeness[pixel].max(closeness);
    }
}

impl Paths {
    pub(crate) fn draw(
        &mut self,
        path: &PaintedPath,
        strips: &mut Strips,
        ramps: &mut Ramps,
        canvas: &mut Canvas<'_>,
        region: DamageRegion,
    ) {
        let paint = path.paint();
        let area_of = |tile: &PathTile| {
            let corner = |point: Point<f32>| point.map(ScaledPixels);
            let bounds = Bounds::from_corners(corner(tile.top_left), corner(tile.bottom_right));
            covered(&bounds, &paint.content_mask, region)
        };
        let visible = path
            .tiles()
            .iter()
            .map(area_of)
            .filter(|area| !area.is_empty())
            .reduce(|one, other| DamageRegion {
                left: one.left.min(other.left),
                top: one.top.min(other.top),
                right: one.right.max(other.right),
                bottom: one.bottom.max(other.bottom),
            });
        let Some(visible) = visible else {
            return;
        };
        let mut fill = BackgroundPaint::new(&paint.color, &paint.bounds, visible, strips, ramps);
        let is_even_odd = paint.even_odd.as_bool();
        for tile in path.tiles() {
            let area = canvas.cut(area_of(tile));
            if area.is_empty() {
                continue;
            }
            let curves = &path.curves()[tile.curve_start as usize..][..tile.curve_count as usize];
            if curves.is_empty() {
                for (y, row) in canvas.rows(area) {
                    fill.fill(row, area.left, y);
                }
            } else {
                self.cross(tile, curves, area);
                self.fill(tile.backdrop as f32, is_even_odd, &mut fill, canvas, area);
            }
        }
    }

    /// Finds the crossings of all rays with `curves`.
    fn cross(&mut self, tile: &PathTile, curves: &[PathCurve], area: DamageRegion) {
        let width = (area.right - area.left) as usize;
        let height = (area.bottom - area.top) as usize;
        self.left.reset(width * height, height);
        self.up.reset(width * height, width);
        for curve in curves {
            // The backdrop is the winding of the curves that the tile doesn't list, for a ray from
            // the reference corner. Chains of such curves begin and end where a listed curve
            // does, so the endpoints between the corner and a pixel tell the difference.
            for (endpoint, step) in [(curve.p0, curve.sign), (curve.p1, -curve.sign)] {
                if endpoint.y <= tile.reference.y {
                    let column = first_center(endpoint.x).max(area.left);
                    if column < area.right {
                        self.up.first_steps[(column - area.left) as usize] += step;
                    }
                } else if endpoint.x <= tile.reference.x {
                    let row = first_center(endpoint.y).max(area.top);
                    if row < area.bottom {
                        self.left.first_steps[(row - area.top) as usize] -= step;
                    }
                }
            }

            let rows =
                first_center(curve.p0.y).max(area.top)..first_center(curve.p1.y).min(area.bottom);
            let along_y = roots(curve.a.y, curve.b.y, 1.0);
            for y in rows {
                let t = along_y(curve.p0.y - (y as f32 + 0.5));
                let crossing = (curve.a.x * t + curve.b.x) * t + curve.p0.x;
                let row = (y - area.top) as usize * width;
                let column = crossing.floor() as i32;
                if column < area.left {
                    self.left.steps[row] += curve.sign;
                } else if column < area.right {
                    let pixel = row + (column - area.left) as usize;
                    let next = (column + 1 < area.right).then_some(pixel + 1);
                    let covered = (column + 1) as f32 - crossing;
                    self.left.add(pixel, next, covered, curve.sign);
                }
            }

            let direction = if curve.p1.x > curve.p0.x { 1.0 } else { -1.0 };
            let step = -curve.sign * direction;
            let columns = first_center(curve.p0.x.min(curve.p1.x)).max(area.left)
                ..first_center(curve.p0.x.max(curve.p1.x)).min(area.right);
            let along_x = roots(curve.a.x, curve.b.x, direction);
            for x in columns {
                let t = along_x(curve.p0.x - (x as f32 + 0.5));
                let crossing = (curve.a.y * t + curve.b.y) * t + curve.p0.y;
                let column = (x - area.left) as usize;
                let row = crossing.floor() as i32;
                if row < area.top {
                    self.up.steps[column] += step;
                } else if row < area.bottom {
                    let pixel = (row - area.top) as usize * width + column;
                    let next = (row + 1 < area.bottom).then_some(pixel + width);
                    self.up.add(pixel, next, (row + 1) as f32 - crossing, step);
                }
            }
        }
    }

    fn fill(
        &mut self,
        backdrop: f32,
        is_even_odd: bool,
        paint: &mut BackgroundPaint<'_>,
        canvas: &mut Canvas<'_>,
        area: DamageRegion,
    ) {
        if is_even_odd {
            self.fill_rows::<true>(backdrop, paint, canvas, area);
        } else {
            self.fill_rows::<false>(backdrop, paint, canvas, area);
        }
    }

    fn fill_rows<const EVEN_ODD: bool>(
        &mut self,
        backdrop: f32,
        paint: &mut BackgroundPaint<'_>,
        canvas: &mut Canvas<'_>,
        area: DamageRegion,
    ) {
        let width = (area.right - area.left) as usize;
        self.winding_up.clear();
        self.winding_up
            .extend(self.up.first_steps.iter().scan(backdrop, |winding, step| {
                *winding += step;
                Some(*winding)
            }));
        let mut first_winding = backdrop;
        for (index, y) in (area.top..area.bottom).enumerate() {
            first_winding += self.left.first_steps[index];
            let pixels = index * width..(index + 1) * width;
            let mut winding_left = first_winding;
            let left = &mut self.left.steps[pixels.clone()];
            for step in left.iter_mut() {
                winding_left += *step;
                *step = winding_left;
            }
            let up = &self.up.steps[pixels.clone()];
            let left_closeness = &self.left.closeness[pixels.clone()];
            let up_closeness = &self.up.closeness[pixels];
            let coverage = self.winding_up.iter_mut().enumerate().map(|(x, winding)| {
                *winding += up[x];
                coverage(
                    [left[x], *winding],
                    [left_closeness[x], up_closeness[x]],
                    EVEN_ODD,
                )
            });
            let row = canvas.pixels_from(area.left, y);
            match paint {
                BackgroundPaint::Solid { color, .. } => {
                    self.weights.clear();
                    self.weights
                        .extend(coverage.map(|value| blend::weight(value * color[3])));
                    blend::blend_mask(row, *color, &self.weights);
                }
                BackgroundPaint::Varied(_) => {
                    self.coverage.clear();
                    self.coverage.extend(coverage);
                    blend_covered(row, &self.coverage, paint, area.left, y);
                }
            }
        }
    }
}

/// Blends `paint` over a row by how much of each pixel is covered.
fn blend_covered(
    row: &mut [u32],
    coverage: &[f32],
    paint: &mut BackgroundPaint<'_>,
    left: i32,
    y: i32,
) {
    let mut first = 0;
    while first < coverage.len() {
        let rest = &coverage[first..];
        let full = rest.iter().take_while(|&&coverage| coverage >= 1.0).count();
        let x = left + first as i32;
        if full > 0 {
            paint.fill(&mut row[first..first + full], x, y);
            first += full;
            continue;
        }
        let coverage = blend::four_or_fewer(rest);
        if coverage != [0.0; 4] {
            with_four(row, first, |pixels| paint.cover(pixels, x, y, &coverage));
        }
        first += 4;
    }
}

/// Trusts each ray as much as its closest crossing is close to the center of the pixel.
fn coverage(winding: [f32; 2], closeness: [f32; 2], is_even_odd: bool) -> f32 {
    let weighted = (winding[0] * closeness[0] + winding[1] * closeness[1]).abs()
        / (closeness[0] + closeness[1]).max(1.0 / 65536.0);
    let coverage = weighted.max(winding[0].abs().min(winding[1].abs()));
    if is_even_odd {
        1.0 - (1.0 - (coverage * 0.5).fract() * 2.0).abs()
    } else {
        coverage.min(1.0)
    }
}

/// The first pixel whose center isn't before `position`.
fn first_center(position: f32) -> i32 {
    (position - 0.5).ceil() as i32
}

/// Solves `a * t² + b * t + c = 0` for the root between 0 and 1 of a monotone curve.
fn roots(a: f32, b: f32, direction: f32) -> impl Fn(f32) -> f32 {
    let square = b * b;
    let linear = if a == 0.0 {
        b + direction * square.sqrt()
    } else {
        0.0
    };
    move |c| {
        let denominator = if a == 0.0 {
            linear
        } else {
            b + direction * (square - 4.0 * a * c).max(0.0).sqrt()
        };
        if denominator == 0.0 {
            return 0.0;
        }
        (-2.0 * c / denominator).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straight_crossings_use_the_same_root_in_both_directions() {
        for b in [-1200., -13.75, -1., -0.125, 0., 0.125, 1., 13.75, 1200.] {
            let direction = if b > 0.0 { 1.0 } else { -1.0 };
            let solve = roots(0., b, direction);
            for offset in -1..=513 {
                let fraction = offset as f32 / 512.;
                let expected = if b == 0.0 {
                    0.0
                } else {
                    fraction.clamp(0.0, 1.0)
                };
                assert_eq!(solve(-fraction * b), expected);
            }
        }
        let solve = roots(1.0, 0.0, 1.0);
        assert_eq!(solve(-0.25), 0.5);
        assert_eq!(solve(-0.0625), 0.25);
    }

    #[test]
    fn path_rows_carry_vertical_winding_and_restart_horizontal_winding() {
        let area = DamageRegion {
            left: 1,
            top: 0,
            right: 6,
            bottom: 2,
        };
        let mut paths = Paths::default();
        for even_odd in [true, false] {
            paths.left.reset(10, 2);
            paths.up.reset(10, 5);
            paths
                .left
                .steps
                .copy_from_slice(&[0., 1., 1., -1., 0., 1., 0., -1., 0., 1.]);
            paths
                .up
                .steps
                .copy_from_slice(&[0., 1., 2., 1., 1., 1., 0., 0., 0., 0.]);
            let mut pixels = [0; 14];
            paths.fill(
                0.,
                even_odd,
                &mut BackgroundPaint::solid(gpui::white()),
                &mut Canvas::new(&mut pixels, 7, 2),
                area,
            );
            let white = u32::MAX;
            let center = if even_odd { 0 } else { white };
            assert_eq!(
                pixels,
                [
                    0, 0, white, center, white, white, 0, 0, white, white, 0, 0, white, 0
                ]
            );
        }
    }
}
