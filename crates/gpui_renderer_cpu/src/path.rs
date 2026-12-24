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
    blend::{self, Color, Wash, with_four},
    paint::{BackgroundPaint, Paint},
    renderer::covered,
    shape::{ceil, floor},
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
        let mut fill = BackgroundPaint::new(&paint.color, &paint.bounds, visible);
        let is_even_odd = paint.even_odd.as_bool();
        for tile in path.tiles() {
            let area = area_of(tile);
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
            if curve.a.y == 0.0 {
                let inv_by = if curve.b.y == 0.0 {
                    0.0
                } else {
                    1.0 / curve.b.y
                };
                for y in rows {
                    let t = (((y as f32 + 0.5) - curve.p0.y) * inv_by).clamp(0.0, 1.0);
                    let crossing = (curve.a.x * t + curve.b.x) * t + curve.p0.x;
                    let row = (y - area.top) as usize * width;
                    let column = floor(crossing);
                    if column < area.left {
                        self.left.steps[row] += curve.sign;
                    } else if column < area.right {
                        let pixel = row + (column - area.left) as usize;
                        let next = (column + 1 < area.right).then_some(pixel + 1);
                        let covered = (column + 1) as f32 - crossing;
                        self.left.add(pixel, next, covered, curve.sign);
                    }
                }
            } else {
                for y in rows {
                    let t = root(curve.a.y, curve.b.y, curve.p0.y - (y as f32 + 0.5), 1.0);
                    let crossing = (curve.a.x * t + curve.b.x) * t + curve.p0.x;
                    let row = (y - area.top) as usize * width;
                    let column = floor(crossing);
                    if column < area.left {
                        self.left.steps[row] += curve.sign;
                    } else if column < area.right {
                        let pixel = row + (column - area.left) as usize;
                        let next = (column + 1 < area.right).then_some(pixel + 1);
                        let covered = (column + 1) as f32 - crossing;
                        self.left.add(pixel, next, covered, curve.sign);
                    }
                }
            }

            let direction = if curve.p1.x > curve.p0.x { 1.0 } else { -1.0 };
            let step = -curve.sign * direction;
            let columns = first_center(curve.p0.x.min(curve.p1.x)).max(area.left)
                ..first_center(curve.p0.x.max(curve.p1.x)).min(area.right);
            if curve.a.x == 0.0 {
                let inv_bx = if curve.b.x == 0.0 {
                    0.0
                } else {
                    1.0 / curve.b.x
                };
                for x in columns {
                    let t = (((x as f32 + 0.5) - curve.p0.x) * inv_bx).clamp(0.0, 1.0);
                    let crossing = (curve.a.y * t + curve.b.y) * t + curve.p0.y;
                    let column = (x - area.left) as usize;
                    let row = floor(crossing);
                    if row < area.top {
                        self.up.steps[column] += step;
                    } else if row < area.bottom {
                        let pixel = (row - area.top) as usize * width + column;
                        let next = (row + 1 < area.bottom).then_some(pixel + width);
                        self.up.add(pixel, next, (row + 1) as f32 - crossing, step);
                    }
                }
            } else {
                for x in columns {
                    let t = root(
                        curve.a.x,
                        curve.b.x,
                        curve.p0.x - (x as f32 + 0.5),
                        direction,
                    );
                    let crossing = (curve.a.y * t + curve.b.y) * t + curve.p0.y;
                    let column = (x - area.left) as usize;
                    let row = floor(crossing);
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
    }

    fn fill(
        &mut self,
        backdrop: f32,
        is_even_odd: bool,
        paint: &mut BackgroundPaint,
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
        match paint {
            BackgroundPaint::Solid { color, wash, .. } => {
                if is_even_odd {
                    self.fill_solid::<true>(backdrop, *color, wash, canvas, area, width);
                } else {
                    self.fill_solid::<false>(backdrop, *color, wash, canvas, area, width);
                }
            }
            BackgroundPaint::Varied(_) => {
                let mut first_winding = backdrop;
                for (index, y) in (area.top..area.bottom).enumerate() {
                    first_winding += self.left.first_steps[index];
                    let start = index * width;
                    let end = start + width;
                    let left_steps = &self.left.steps[start..end];
                    let up_steps = &self.up.steps[start..end];
                    let left_close = &self.left.closeness[start..end];
                    let up_close = &self.up.closeness[start..end];
                    let mut winding_left = first_winding;
                    self.coverage.clear();
                    self.coverage.reserve(width);
                    for ((((left_step, up_step), left_closeness), up_closeness), winding_up) in
                        left_steps
                            .iter()
                            .zip(up_steps)
                            .zip(left_close)
                            .zip(up_close)
                            .zip(&mut self.winding_up)
                    {
                        winding_left += *left_step;
                        *winding_up += *up_step;
                        self.coverage.push(if is_even_odd {
                            coverage::<true>(
                                [winding_left, *winding_up],
                                [*left_closeness, *up_closeness],
                            )
                        } else {
                            coverage::<false>(
                                [winding_left, *winding_up],
                                [*left_closeness, *up_closeness],
                            )
                        });
                    }
                    let row = canvas.pixels_from(area.left, y);
                    blend_covered(row, &self.coverage, paint, area.left, y);
                }
            }
        }
    }

    fn fill_solid<const EVEN_ODD: bool>(
        &mut self,
        backdrop: f32,
        color: Color,
        wash: &Wash,
        canvas: &mut Canvas<'_>,
        area: DamageRegion,
        width: usize,
    ) {
        let alpha = color[3];
        let full_weight = blend::weight(alpha);
        if full_weight == 0 {
            return;
        }
        let mut first_winding = backdrop;
        if self.weights.len() < width {
            self.weights.resize(width, 0);
        }
        for (index, y) in (area.top..area.bottom).enumerate() {
            first_winding += self.left.first_steps[index];
            let start = index * width;
            let end = start + width;
            let left_steps = &self.left.steps[start..end];
            let up_steps = &self.up.steps[start..end];
            let left_close = &self.left.closeness[start..end];
            let up_close = &self.up.closeness[start..end];
            let weights = &mut self.weights[..width];
            let mut winding_left = first_winding;
            let mut any = false;
            let mut all_full = true;
            for (((((left_step, up_step), left_closeness), up_closeness), winding_up), slot) in
                left_steps
                    .iter()
                    .zip(up_steps)
                    .zip(left_close)
                    .zip(up_close)
                    .zip(&mut self.winding_up)
                    .zip(weights.iter_mut())
            {
                winding_left += *left_step;
                *winding_up += *up_step;
                let cov = coverage::<EVEN_ODD>(
                    [winding_left, *winding_up],
                    [*left_closeness, *up_closeness],
                );
                let weight = if cov == 0.0 {
                    0
                } else if cov >= 1.0 {
                    full_weight
                } else {
                    blend::weight(cov * alpha)
                };
                any |= weight != 0;
                all_full &= weight == full_weight;
                *slot = weight;
            }
            if !any {
                continue;
            }
            let row = canvas.pixels_from(area.left, y);
            if all_full && alpha >= 1.0 {
                wash.blend(&mut row[..width]);
            } else {
                blend_solid_weights(
                    &mut row[..width],
                    color,
                    (alpha >= 1.0).then_some(wash),
                    full_weight,
                    weights,
                );
            }
        }
    }
}

/// Blends a solid path row, routing opaque interior spans through [`Wash::blend`] and skipping
/// uncovered spans while preserving bit-exact [`blend::blend_mask`] rounding for translucent fills.
fn blend_solid_weights(
    row: &mut [u32],
    color: Color,
    opaque_wash: Option<&Wash>,
    full_weight: u16,
    weights: &[u16],
) {
    let mut index = 0;
    while index < weights.len() {
        let rest = &weights[index..];
        let zero = rest.iter().take_while(|&&w| w == 0).count();
        index += zero;
        if index >= weights.len() {
            break;
        }
        let rest = &weights[index..];
        if let Some(wash) = opaque_wash {
            let full = rest.iter().take_while(|&&w| w == full_weight).count();
            if full >= 4 {
                wash.blend(&mut row[index..index + full]);
                index += full;
                continue;
            }
            let partial = rest
                .iter()
                .take_while(|&&w| w != 0 && w != full_weight)
                .count()
                .max(full);
            blend::blend_mask(&mut row[index..], color, &weights[index..index + partial]);
            index += partial;
        } else {
            let nonzero = rest.iter().take_while(|&&w| w != 0).count();
            blend::blend_mask(&mut row[index..], color, &weights[index..index + nonzero]);
            index += nonzero;
        }
    }
}

/// Blends `paint` over a row by how much of each pixel is covered.
fn blend_covered(
    row: &mut [u32],
    coverage: &[f32],
    paint: &mut BackgroundPaint,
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
#[inline(always)]
fn coverage<const EVEN_ODD: bool>(winding: [f32; 2], closeness: [f32; 2]) -> f32 {
    let min_winding = winding[0].abs().min(winding[1].abs());
    let sum = closeness[0] + closeness[1];
    let coverage = if sum == 0.0 {
        min_winding
    } else {
        let weighted =
            (winding[0] * closeness[0] + winding[1] * closeness[1]).abs() / sum.max(1.0 / 65536.0);
        weighted.max(min_winding)
    };
    if EVEN_ODD {
        if coverage <= 1.0 {
            coverage
        } else {
            let half = coverage * 0.5;
            let frac = if half < 16_777_216.0 {
                half - (half as u32) as f32
            } else {
                half.fract()
            };
            1.0 - (1.0 - frac * 2.0).abs()
        }
    } else {
        coverage.min(1.0)
    }
}

/// The first pixel whose center isn't before `position`.
#[inline(always)]
fn first_center(position: f32) -> i32 {
    ceil(position - 0.5)
}

/// Solves `a * t² + b * t + c = 0` for the root between 0 and 1 of a monotone curve.
fn root(a: f32, b: f32, c: f32, direction: f32) -> f32 {
    let discriminant = (b * b - 4.0 * a * c).max(0.0);
    let denominator = b + direction * discriminant.sqrt();
    if denominator == 0.0 {
        return 0.0;
    }
    (-2.0 * c / denominator).clamp(0.0, 1.0)
}
