//! Filled paths.
//!
//! The shaders of the other renderers compute the winding number at every pixel from the curves
//! that its tile lists. It comes from two rays, to the left and up, whose crossings with a curve
//! count partly within half a pixel. Here every curve is crossed only once per row and once per
//! column of the tile, and adds the difference it makes to the pixels at the crossing. Adding
//! these up along the rows and down the columns gives the same winding numbers.

use std::ops::Range;

use crate::DamageRegion;
use gpui::{Bounds, PaintedPath, PathCurve, PathTile, Point, ScaledPixels};

use crate::{
    Canvas,
    blend::{self, Channels, with_four},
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
    /// Whether any curve wrote to `left` or `up` on a given tile row during `cross`.
    /// Cleared at the end of `fill_rows` so direct test calls to `fill` safely read all buffers.
    row_has_crossings: Vec<bool>,
    /// Whether `self.winding_up` is guaranteed uniform across all columns on rows before the
    /// first crossing. Reset to `false` at the end of `fill_rows` so direct test calls safely
    /// read `self.up.first_steps`.
    up_first_steps_zero: bool,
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
            if values.len() < length {
                values.clear();
                values.resize(length, 0.0);
            } else {
                values[..length].fill(0.0);
                values.truncate(length);
            }
        }
    }

    /// Adds `step` to the winding number of the pixels after a crossing. `pixel` is the index of
    /// the one it is in, `next` that of the pixel after it, and `covered` how much of the pixel
    /// is after the crossing.
    #[inline(always)]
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
            .fold(DamageRegion::default(), DamageRegion::union);
        if visible.is_empty() {
            return;
        }
        let mut fill = BackgroundPaint::new(&paint.color, &paint.bounds, visible, strips, ramps);
        let is_even_odd = paint.even_odd.as_bool();
        for tile in path.tiles() {
            let area = canvas.cut(area_of(tile));
            if area.is_empty() {
                continue;
            }
            let start = tile.curve_start as usize;
            let Some(curves) = start
                .checked_add(tile.curve_count as usize)
                .and_then(|end| path.curves().get(start..end))
            else {
                continue;
            };
            if curves.is_empty() {
                for (y, row) in canvas.rows(area) {
                    fill.fill(row, area.left, y);
                }
            } else if tile.reference.x.is_finite() && tile.reference.y.is_finite() {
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
        self.row_has_crossings.clear();
        self.row_has_crossings.resize(height, false);
        self.up_first_steps_zero = true;

        for curve in curves {
            if !curve_is_finite(curve) {
                continue;
            }
            // The backdrop is the winding of the curves that the tile doesn't list, for a ray from
            // the reference corner. Chains of such curves begin and end where a listed curve
            // does, so the endpoints between the corner and a pixel tell the difference.
            for (endpoint, step) in [(curve.p0, curve.sign), (curve.p1, -curve.sign)] {
                if endpoint.y <= tile.reference.y {
                    let column = first_center(endpoint.x).max(area.left);
                    if column < area.right {
                        self.up.first_steps[(column - area.left) as usize] += step;
                        self.up_first_steps_zero = false;
                    }
                } else if endpoint.x <= tile.reference.x {
                    let row = first_center(endpoint.y).max(area.top);
                    if row < area.bottom {
                        self.left.first_steps[(row - area.top) as usize] -= step;
                    }
                }
            }

            let row_start = first_center(curve.p0.y).max(area.top);
            let row_end = first_center(curve.p1.y).min(area.bottom);
            if row_start < row_end {
                self.cross_horizontal(curve, area, width, row_start, row_end);
            }

            let col_start = first_center(curve.p0.x.min(curve.p1.x)).max(area.left);
            let col_end = first_center(curve.p0.x.max(curve.p1.x)).min(area.right);
            if col_start < col_end {
                self.cross_vertical(curve, area, width, col_start, col_end);
            }
        }
    }

    #[inline(always)]
    fn record_left_crossing(
        &mut self,
        row_idx: usize,
        row_offset: usize,
        crossing: f32,
        sign: f32,
        area: DamageRegion,
    ) {
        if !crossing.is_finite() {
            return;
        }
        let column = crossing.floor() as i32;
        if column < area.left {
            self.left.steps[row_offset] += sign;
            self.row_has_crossings[row_idx] = true;
        } else if column < area.right {
            let pixel = row_offset + (column - area.left) as usize;
            let next = (column + 1 < area.right).then_some(pixel + 1);
            let covered = (column + 1) as f32 - crossing;
            self.left.add(pixel, next, covered, sign);
            self.row_has_crossings[row_idx] = true;
        }
    }

    fn cross_horizontal(
        &mut self,
        curve: &PathCurve,
        area: DamageRegion,
        width: usize,
        row_start: i32,
        row_end: i32,
    ) {
        let mut row_idx = (row_start - area.top) as usize;
        let mut row_offset = row_idx * width;
        let sign = curve.sign;

        if curve.a.x == 0.0 && curve.b.x == 0.0 {
            let crossing = curve.p0.x;
            let column = crossing.floor() as i32;
            if column < area.left {
                for _ in row_start..row_end {
                    self.left.steps[row_offset] += sign;
                    self.row_has_crossings[row_idx] = true;
                    row_idx += 1;
                    row_offset += width;
                }
            } else if column < area.right {
                let col_offset = (column - area.left) as usize;
                let has_next = column + 1 < area.right;
                let covered = (column + 1) as f32 - crossing;
                let closeness = 1.0 - 2.0 * (covered - 0.5).abs();
                let step_cur = sign * covered;
                let step_next = sign * (1.0 - covered);
                for _ in row_start..row_end {
                    let pixel = row_offset + col_offset;
                    self.left.steps[pixel] += step_cur;
                    if has_next {
                        self.left.steps[pixel + 1] += step_next;
                    }
                    self.left.closeness[pixel] = self.left.closeness[pixel].max(closeness);
                    self.row_has_crossings[row_idx] = true;
                    row_idx += 1;
                    row_offset += width;
                }
            }
            return;
        }

        let rows = row_start..row_end;
        if curve.a.y == 0.0 {
            self.cross_rows(curve, area, width, rows, straight_root(curve.b.y, 1.0));
        } else {
            let root = curved_root(curve.a.y, curve.b.y, 1.0);
            self.cross_rows(curve, area, width, rows, root);
        }
    }

    #[inline(always)]
    fn cross_rows(
        &mut self,
        curve: &PathCurve,
        area: DamageRegion,
        width: usize,
        rows: Range<i32>,
        root: impl Fn(f32) -> f32,
    ) {
        for y in rows {
            let t = root(curve.p0.y - (y as f32 + 0.5));
            let crossing = (curve.a.x * t + curve.b.x) * t + curve.p0.x;
            let row = (y - area.top) as usize;
            self.record_left_crossing(row, row * width, crossing, curve.sign, area);
        }
    }

    #[inline(always)]
    fn record_up_crossing(
        &mut self,
        column: usize,
        crossing: f32,
        step: f32,
        area: DamageRegion,
        width: usize,
    ) {
        if !crossing.is_finite() {
            return;
        }
        let row = crossing.floor() as i32;
        if row < area.top {
            self.up.steps[column] += step;
            self.row_has_crossings[0] = true;
        } else if row < area.bottom {
            let row_idx = (row - area.top) as usize;
            let pixel = row_idx * width + column;
            let has_next = row + 1 < area.bottom;
            let next = has_next.then_some(pixel + width);
            self.up.add(pixel, next, (row + 1) as f32 - crossing, step);
            self.row_has_crossings[row_idx] = true;
            if has_next {
                self.row_has_crossings[row_idx + 1] = true;
            }
        }
    }

    fn cross_vertical(
        &mut self,
        curve: &PathCurve,
        area: DamageRegion,
        width: usize,
        col_start: i32,
        col_end: i32,
    ) {
        let direction = if curve.p1.x > curve.p0.x { 1.0 } else { -1.0 };
        let step = -curve.sign * direction;
        let mut column = (col_start - area.left) as usize;

        if curve.a.y == 0.0 && curve.b.y == 0.0 {
            let crossing = curve.p0.y;
            let row = crossing.floor() as i32;
            if row < area.top {
                self.row_has_crossings[0] = true;
                for _ in col_start..col_end {
                    self.up.steps[column] += step;
                    column += 1;
                }
            } else if row < area.bottom {
                let row_idx = (row - area.top) as usize;
                let row_offset = row_idx * width;
                let has_next = row + 1 < area.bottom;
                let covered = (row + 1) as f32 - crossing;
                let closeness = 1.0 - 2.0 * (covered - 0.5).abs();
                let step_cur = step * covered;
                let step_next = step * (1.0 - covered);
                self.row_has_crossings[row_idx] = true;
                if has_next {
                    self.row_has_crossings[row_idx + 1] = true;
                }
                for _ in col_start..col_end {
                    let pixel = row_offset + column;
                    self.up.steps[pixel] += step_cur;
                    if has_next {
                        self.up.steps[pixel + width] += step_next;
                    }
                    self.up.closeness[pixel] = self.up.closeness[pixel].max(closeness);
                    column += 1;
                }
            }
            return;
        }

        let columns = col_start..col_end;
        if curve.a.x == 0.0 {
            let root = straight_root(curve.b.x, direction);
            self.cross_columns(curve, area, width, columns, step, root);
        } else {
            let root = curved_root(curve.a.x, curve.b.x, direction);
            self.cross_columns(curve, area, width, columns, step, root);
        }
    }

    #[inline(always)]
    fn cross_columns(
        &mut self,
        curve: &PathCurve,
        area: DamageRegion,
        width: usize,
        columns: Range<i32>,
        step: f32,
        root: impl Fn(f32) -> f32,
    ) {
        for x in columns {
            let t = root(curve.p0.x - (x as f32 + 0.5));
            let crossing = (curve.a.y * t + curve.b.y) * t + curve.p0.y;
            let column = (x - area.left) as usize;
            self.record_up_crossing(column, crossing, step, area, width);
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
        let mut up_uniform = self.up_first_steps_zero;
        self.winding_up.clear();
        if up_uniform {
            self.winding_up.resize(width, backdrop);
        } else {
            self.winding_up
                .extend(self.up.first_steps.iter().scan(backdrop, |winding, step| {
                    *winding += step;
                    Some(*winding)
                }));
        }

        match paint {
            BackgroundPaint::Solid { color, four, .. } => {
                let alpha = color[3];
                if alpha <= 0.0 {
                    self.row_has_crossings.clear();
                    self.up_first_steps_zero = false;
                    return;
                }
                let opaque_px = blend::opaque_pixel(*color);
                let colors = &four.channels;
                let channels = colors[0];
                let full_weight = blend::weight(alpha);
                let full_is_opaque = full_weight == blend::FULL;
                let full_layer = blend::Layer::weighted(channels, full_weight);
                let mut first_winding = backdrop;

                for (index, y) in (area.top..area.bottom).enumerate() {
                    first_winding += self.left.first_steps[index];
                    let row_clean = self.row_has_crossings.get(index) == Some(&false);
                    if row_clean && first_winding == 0.0 {
                        continue;
                    }

                    let row = &mut canvas.pixels_from(area.left, y)[..width];
                    if row_clean {
                        if up_uniform {
                            let cov = coverage_no_closeness::<EVEN_ODD>(first_winding, backdrop);
                            let weight = blend::weight(cov * alpha);
                            if weight == blend::FULL {
                                blend::fill(row, opaque_px);
                            } else if weight != 0 {
                                blend::blend_uniform_layer(
                                    row,
                                    blend::Layer::weighted(channels, weight),
                                );
                            }
                        } else {
                            blend_solid_clean_row::<EVEN_ODD>(
                                row,
                                first_winding,
                                &self.winding_up,
                                alpha,
                                opaque_px,
                                full_is_opaque,
                                full_layer,
                                colors,
                                channels,
                            );
                        }
                    } else {
                        up_uniform = false;
                        let pixels = index * width..(index + 1) * width;
                        blend_solid_row::<EVEN_ODD>(
                            row,
                            first_winding,
                            &self.left.steps[pixels.clone()],
                            &self.up.steps[pixels.clone()],
                            &self.left.closeness[pixels.clone()],
                            &self.up.closeness[pixels],
                            &mut self.winding_up,
                            alpha,
                            opaque_px,
                            full_is_opaque,
                            full_layer,
                            colors,
                            channels,
                        );
                    }
                }
            }
            BackgroundPaint::Varied(_) => {
                let mut first_winding = backdrop;
                for (index, y) in (area.top..area.bottom).enumerate() {
                    first_winding += self.left.first_steps[index];
                    let row_clean = self.row_has_crossings.get(index) == Some(&false);
                    if row_clean && first_winding == 0.0 {
                        continue;
                    }

                    if row_clean && up_uniform {
                        let cov = coverage_no_closeness::<EVEN_ODD>(first_winding, backdrop);
                        if cov == 0.0 {
                            continue;
                        }
                        let row = &mut canvas.pixels_from(area.left, y)[..width];
                        if cov >= 1.0 {
                            paint.fill(row, area.left, y);
                        } else {
                            paint.fill_uniform(row, area.left, y, cov);
                        }
                        continue;
                    }

                    self.coverage.resize(width, 0.0);
                    if row_clean {
                        fill_coverage_clean_row::<EVEN_ODD>(
                            &mut self.coverage,
                            first_winding,
                            &self.winding_up,
                        );
                    } else {
                        up_uniform = false;
                        let pixels = index * width..(index + 1) * width;
                        fill_coverage_row::<EVEN_ODD>(
                            &mut self.coverage,
                            first_winding,
                            &self.left.steps[pixels.clone()],
                            &self.up.steps[pixels.clone()],
                            &self.left.closeness[pixels.clone()],
                            &self.up.closeness[pixels],
                            &mut self.winding_up,
                        );
                    }
                    let row = canvas.pixels_from(area.left, y);
                    blend_covered(row, &self.coverage, paint, area.left, y);
                }
            }
        }

        self.row_has_crossings.clear();
        self.up_first_steps_zero = false;
    }
}

#[inline(always)]
fn blend_solid_chunk(
    dst: &mut [u32; 4],
    cov: [f32; 4],
    alpha: f32,
    opaque_px: u32,
    full_is_opaque: bool,
    full_layer: blend::Layer,
    colors: &[Channels; 4],
) {
    if cov == [0.0; 4] {
        return;
    }
    if cov == [1.0; 4] {
        if full_is_opaque {
            *dst = [opaque_px; 4];
        } else {
            blend::blend_four_uniform_layer(dst, full_layer);
        }
        return;
    }
    let weights = [
        blend::weight(cov[0] * alpha),
        blend::weight(cov[1] * alpha),
        blend::weight(cov[2] * alpha),
        blend::weight(cov[3] * alpha),
    ];
    if weights == [0; 4] {
        return;
    }
    if weights == [blend::FULL; 4] {
        *dst = [opaque_px; 4];
    } else {
        blend::blend_weighted(dst, colors, &blend::each_channel(weights));
    }
}

#[inline(always)]
fn blend_solid_pixel(below: &mut u32, cov: f32, alpha: f32, opaque_px: u32, channels: Channels) {
    let weight = blend::weight(cov * alpha);
    if weight == 0 {
        return;
    }
    if weight == blend::FULL {
        *below = opaque_px;
    } else {
        let mut bytes = below.to_le_bytes();
        for (byte, c) in bytes.iter_mut().zip(channels) {
            *byte = blend::mix(c, weight, *byte);
        }
        *below = u32::from_le_bytes(bytes);
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_solid_clean_row<const EVEN_ODD: bool>(
    row: &mut [u32],
    first_winding: f32,
    winding_up: &[f32],
    alpha: f32,
    opaque_px: u32,
    full_is_opaque: bool,
    full_layer: blend::Layer,
    colors: &[Channels; 4],
    channels: Channels,
) {
    let wl = [first_winding; 4];
    let (dst_blocks, dst_tail) = row.as_chunks_mut::<4>();
    let (wu_blocks, wu_tail) = winding_up.as_chunks::<4>();
    for (dst, &wu) in dst_blocks.iter_mut().zip(wu_blocks) {
        let cov = coverage_no_closeness_4::<EVEN_ODD>(wl, wu);
        blend_solid_chunk(
            dst,
            cov,
            alpha,
            opaque_px,
            full_is_opaque,
            full_layer,
            colors,
        );
    }
    for (below, &wu) in dst_tail.iter_mut().zip(wu_tail) {
        let cov = coverage_no_closeness::<EVEN_ODD>(first_winding, wu);
        blend_solid_pixel(below, cov, alpha, opaque_px, channels);
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_solid_row<const EVEN_ODD: bool>(
    row: &mut [u32],
    mut winding_left: f32,
    left_steps: &[f32],
    up_steps: &[f32],
    left_closeness: &[f32],
    up_closeness: &[f32],
    winding_up: &mut [f32],
    alpha: f32,
    opaque_px: u32,
    full_is_opaque: bool,
    full_layer: blend::Layer,
    colors: &[Channels; 4],
    channels: Channels,
) {
    let (dst_blocks, dst_tail) = row.as_chunks_mut::<4>();
    let (ls_blocks, ls_tail) = left_steps.as_chunks::<4>();
    let (us_blocks, us_tail) = up_steps.as_chunks::<4>();
    let (lc_blocks, lc_tail) = left_closeness.as_chunks::<4>();
    let (uc_blocks, uc_tail) = up_closeness.as_chunks::<4>();
    let (wu_blocks, wu_tail) = winding_up.as_chunks_mut::<4>();

    for (((((dst, ls), us), lc), uc), wu) in dst_blocks
        .iter_mut()
        .zip(ls_blocks)
        .zip(us_blocks)
        .zip(lc_blocks)
        .zip(uc_blocks)
        .zip(wu_blocks)
    {
        let wl0 = winding_left + ls[0];
        let wl1 = wl0 + ls[1];
        let wl2 = wl1 + ls[2];
        let wl3 = wl2 + ls[3];
        winding_left = wl3;
        let wl = [wl0, wl1, wl2, wl3];

        let next_wu = [wu[0] + us[0], wu[1] + us[1], wu[2] + us[2], wu[3] + us[3]];
        *wu = next_wu;

        let cov = if *lc == [0.0; 4] && *uc == [0.0; 4] {
            coverage_no_closeness_4::<EVEN_ODD>(wl, next_wu)
        } else {
            coverage_4::<EVEN_ODD>(wl, next_wu, *lc, *uc)
        };
        blend_solid_chunk(
            dst,
            cov,
            alpha,
            opaque_px,
            full_is_opaque,
            full_layer,
            colors,
        );
    }

    for (((((below, &ls), &us), &lc), &uc), wu) in dst_tail
        .iter_mut()
        .zip(ls_tail)
        .zip(us_tail)
        .zip(lc_tail)
        .zip(uc_tail)
        .zip(wu_tail)
    {
        winding_left += ls;
        *wu += us;
        let cov = coverage([winding_left, *wu], [lc, uc], EVEN_ODD);
        blend_solid_pixel(below, cov, alpha, opaque_px, channels);
    }
}

fn fill_coverage_clean_row<const EVEN_ODD: bool>(
    out: &mut [f32],
    first_winding: f32,
    winding_up: &[f32],
) {
    let wl = [first_winding; 4];
    let (out_blocks, out_tail) = out.as_chunks_mut::<4>();
    let (wu_blocks, wu_tail) = winding_up.as_chunks::<4>();
    for (dst, &wu) in out_blocks.iter_mut().zip(wu_blocks) {
        *dst = coverage_no_closeness_4::<EVEN_ODD>(wl, wu);
    }
    for (dst, &wu) in out_tail.iter_mut().zip(wu_tail) {
        *dst = coverage_no_closeness::<EVEN_ODD>(first_winding, wu);
    }
}

fn fill_coverage_row<const EVEN_ODD: bool>(
    out: &mut [f32],
    mut winding_left: f32,
    left_steps: &[f32],
    up_steps: &[f32],
    left_closeness: &[f32],
    up_closeness: &[f32],
    winding_up: &mut [f32],
) {
    let (out_blocks, out_tail) = out.as_chunks_mut::<4>();
    let (ls_blocks, ls_tail) = left_steps.as_chunks::<4>();
    let (us_blocks, us_tail) = up_steps.as_chunks::<4>();
    let (lc_blocks, lc_tail) = left_closeness.as_chunks::<4>();
    let (uc_blocks, uc_tail) = up_closeness.as_chunks::<4>();
    let (wu_blocks, wu_tail) = winding_up.as_chunks_mut::<4>();

    for (((((dst, ls), us), lc), uc), wu) in out_blocks
        .iter_mut()
        .zip(ls_blocks)
        .zip(us_blocks)
        .zip(lc_blocks)
        .zip(uc_blocks)
        .zip(wu_blocks)
    {
        let wl0 = winding_left + ls[0];
        let wl1 = wl0 + ls[1];
        let wl2 = wl1 + ls[2];
        let wl3 = wl2 + ls[3];
        winding_left = wl3;
        let wl = [wl0, wl1, wl2, wl3];

        let next_wu = [wu[0] + us[0], wu[1] + us[1], wu[2] + us[2], wu[3] + us[3]];
        *wu = next_wu;

        *dst = if *lc == [0.0; 4] && *uc == [0.0; 4] {
            coverage_no_closeness_4::<EVEN_ODD>(wl, next_wu)
        } else {
            coverage_4::<EVEN_ODD>(wl, next_wu, *lc, *uc)
        };
    }

    for (((((dst, &ls), &us), &lc), &uc), wu) in out_tail
        .iter_mut()
        .zip(ls_tail)
        .zip(us_tail)
        .zip(lc_tail)
        .zip(uc_tail)
        .zip(wu_tail)
    {
        winding_left += ls;
        *wu += us;
        *dst = coverage([winding_left, *wu], [lc, uc], EVEN_ODD);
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

#[inline(always)]
fn fold_even_odd(coverage: f32) -> f32 {
    if coverage <= 1.0 {
        coverage
    } else {
        1.0 - (1.0 - (coverage * 0.5).fract() * 2.0).abs()
    }
}

/// Trusts each ray as much as its closest crossing is close to the center of the pixel.
#[inline(always)]
fn coverage(winding: [f32; 2], closeness: [f32; 2], is_even_odd: bool) -> f32 {
    let weighted = (winding[0] * closeness[0] + winding[1] * closeness[1]).abs()
        / (closeness[0] + closeness[1]).max(1.0 / 65536.0);
    let coverage = weighted.max(winding[0].abs().min(winding[1].abs()));
    if is_even_odd {
        fold_even_odd(coverage)
    } else {
        coverage.min(1.0)
    }
}

#[inline(always)]
fn coverage_no_closeness<const EVEN_ODD: bool>(wl: f32, wu: f32) -> f32 {
    let coverage = wl.abs().min(wu.abs());
    if EVEN_ODD {
        fold_even_odd(coverage)
    } else {
        coverage.min(1.0)
    }
}

#[inline(always)]
fn coverage_no_closeness_4<const EVEN_ODD: bool>(wl: [f32; 4], wu: [f32; 4]) -> [f32; 4] {
    let raw = [
        wl[0].abs().min(wu[0].abs()),
        wl[1].abs().min(wu[1].abs()),
        wl[2].abs().min(wu[2].abs()),
        wl[3].abs().min(wu[3].abs()),
    ];
    if EVEN_ODD {
        if raw[0].max(raw[1]).max(raw[2]).max(raw[3]) <= 1.0 {
            raw
        } else {
            raw.map(fold_even_odd)
        }
    } else {
        raw.map(|c| c.min(1.0))
    }
}

#[inline(always)]
fn coverage_4<const EVEN_ODD: bool>(
    wl: [f32; 4],
    wu: [f32; 4],
    cl: [f32; 4],
    cu: [f32; 4],
) -> [f32; 4] {
    let raw: [f32; 4] = std::array::from_fn(|i| {
        let weighted = (wl[i] * cl[i] + wu[i] * cu[i]).abs() / (cl[i] + cu[i]).max(1.0 / 65536.0);
        weighted.max(wl[i].abs().min(wu[i].abs()))
    });
    if EVEN_ODD {
        if raw[0].max(raw[1]).max(raw[2]).max(raw[3]) <= 1.0 {
            raw
        } else {
            raw.map(fold_even_odd)
        }
    } else {
        raw.map(|c| c.min(1.0))
    }
}

/// The first pixel whose center isn't before `position`.
#[inline(always)]
fn first_center(position: f32) -> i32 {
    (position - 0.5).ceil() as i32
}

/// Returns what solves `a * t² + b * t + c = 0` for the root between 0 and 1 of a monotone curve,
/// given `c`.
#[inline(always)]
fn curved_root(a: f32, b: f32, direction: f32) -> impl Fn(f32) -> f32 {
    let square = b * b;
    move |c| {
        let denominator = b + direction * (square - 4.0 * a * c).max(0.0).sqrt();
        root(c, denominator)
    }
}

/// [`curved_root`] of a straight line, where only `c` differs from one crossing to the next.
#[inline(always)]
fn straight_root(b: f32, direction: f32) -> impl Fn(f32) -> f32 {
    let denominator = b + direction * (b * b).sqrt();
    move |c| root(c, denominator)
}

#[inline(always)]
fn curve_is_finite(curve: &PathCurve) -> bool {
    curve.p0.x.is_finite()
        && curve.p0.y.is_finite()
        && curve.p1.x.is_finite()
        && curve.p1.y.is_finite()
        && curve.a.x.is_finite()
        && curve.a.y.is_finite()
        && curve.b.x.is_finite()
        && curve.b.y.is_finite()
        && curve.sign.is_finite()
}

#[inline(always)]
fn root(c: f32, denominator: f32) -> f32 {
    if denominator == 0.0 || !denominator.is_finite() || !c.is_finite() {
        return 0.0;
    }
    (-2.0 * c / denominator).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straight_crossings_use_the_same_root_in_both_directions() {
        for b in [-1200., -13.75, -1., -0.125, 0., 0.125, 1., 13.75, 1200.] {
            let direction = if b > 0.0 { 1.0 } else { -1.0 };
            let solve = straight_root(b, direction);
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
        let solve = curved_root(1.0, 0.0, 1.0);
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

    #[test]
    fn zero_closeness_and_even_odd_coverage_match_reference_bit_for_bit() {
        let windings = [
            -3.0_f32, -2.25, -1.5, -1.0, -0.5, -0.0, 0.0, 0.25, 0.5, 1.0, 1.75, 2.5, 4.0,
        ];
        for even_odd in [false, true] {
            for &wl in &windings {
                for &wu in &windings {
                    let expected = {
                        let c = wl.abs().min(wu.abs());
                        if even_odd {
                            1.0 - (1.0 - (c * 0.5).fract() * 2.0).abs()
                        } else {
                            c.min(1.0)
                        }
                    };
                    let actual = if even_odd {
                        coverage_no_closeness::<true>(wl, wu)
                    } else {
                        coverage_no_closeness::<false>(wl, wu)
                    };
                    assert_eq!(
                        actual.to_bits(),
                        expected.to_bits(),
                        "wl={wl} wu={wu} even_odd={even_odd}"
                    );
                }
            }
        }
        let wl4 = [0.0_f32, 0.5, 1.0, 2.5];
        let wu4 = [1.0_f32, 0.75, 1.5, 3.0];
        let cl4 = [0.25_f32, 0.0, 0.8, 0.5];
        let cu4 = [0.5_f32, 0.5, 0.0, 0.25];
        assert_eq!(
            coverage_no_closeness_4::<true>(wl4, wu4).map(f32::to_bits),
            [0.0_f32, 0.5, 1.0, 0.5].map(f32::to_bits)
        );
        assert_eq!(
            coverage_4::<true>(wl4, wu4, cl4, cu4).map(f32::to_bits),
            std::array::from_fn::<f32, 4, _>(|i| {
                coverage([wl4[i], wu4[i]], [cl4[i], cu4[i]], true)
            })
            .map(f32::to_bits)
        );
        assert_eq!(
            coverage_4::<false>(wl4, wu4, cl4, cu4).map(f32::to_bits),
            std::array::from_fn::<f32, 4, _>(|i| {
                coverage([wl4[i], wu4[i]], [cl4[i], cu4[i]], false)
            })
            .map(f32::to_bits)
        );
        assert_eq!(
            coverage_no_closeness_4::<true>([0.0, 0.5, 1.0, 0.25], [1.0, 1.0, 1.0, 1.0])
                .map(f32::to_bits),
            [0.0_f32, 0.5, 1.0, 0.25].map(f32::to_bits)
        );
    }

    #[test]
    fn solid_fused_row_matches_reference_blend_mask_bit_for_bit() {
        let colors = [
            gpui::hsla(0.0, 0.0, 1.0, 1.0),
            gpui::hsla(0.58, 0.8, 0.5, 0.65),
            gpui::hsla(0.3, 0.9, 0.4, 0.0),
        ];
        for width in [1usize, 3, 4, 5, 13, 19, 32] {
            let height = 6;
            let area = DamageRegion {
                left: 2,
                top: 1,
                right: 2 + width as i32,
                bottom: 1 + height as i32,
            };
            let stride = width + 4;
            let mut seed_canvas = vec![0u32; stride * (height + 2)];
            for (i, px) in seed_canvas.iter_mut().enumerate() {
                *px = 0xff00_0000 | ((i as u32).wrapping_mul(2654435761) & 0x00ff_ffff);
            }
            for color in colors {
                for even_odd in [false, true] {
                    let mut paths = Paths::default();
                    paths.left.reset(width * height, height);
                    paths.up.reset(width * height, width);
                    paths.row_has_crossings = vec![false; height];
                    for r in [1usize, 2, 4] {
                        paths.row_has_crossings[r] = true;
                        paths.left.steps[r * width] = 0.75;
                        paths.left.closeness[r * width] = 0.5;
                        if width > 2 {
                            paths.left.steps[r * width + width - 1] = -0.75;
                            paths.up.steps[r * width + 1] = 1.0;
                            paths.up.closeness[r * width + 1] = 0.8;
                        }
                    }
                    paths.left.first_steps[3] = 1.0;

                    let mut ref_pixels = seed_canvas.clone();
                    let mut ref_canvas = Canvas::new(&mut ref_pixels, stride, height + 2);
                    let bg_color = blend::color(color);
                    let mut wu_ref: Vec<f32> = paths
                        .up
                        .first_steps
                        .iter()
                        .scan(0.0_f32, |w, s| {
                            *w += s;
                            Some(*w)
                        })
                        .collect();
                    let mut fw = 0.0_f32;
                    for (index, y) in (area.top..area.bottom).enumerate() {
                        fw += paths.left.first_steps[index];
                        let mut wl = fw;
                        let mut weights = Vec::with_capacity(width);
                        for x in 0..width {
                            let idx = index * width + x;
                            wl += paths.left.steps[idx];
                            wu_ref[x] += paths.up.steps[idx];
                            let c = coverage(
                                [wl, wu_ref[x]],
                                [paths.left.closeness[idx], paths.up.closeness[idx]],
                                even_odd,
                            );
                            weights.push(blend::weight(c * bg_color[3]));
                        }
                        let pixels = ref_canvas.pixels_from(area.left, y);
                        let channels = blend::channels(bg_color);
                        blend::blend_mask(pixels, channels, &weights, |weight| weight);
                    }

                    let mut opt_pixels = seed_canvas.clone();
                    let mut opt_canvas = Canvas::new(&mut opt_pixels, stride, height + 2);
                    paths.fill(
                        0.0,
                        even_odd,
                        &mut BackgroundPaint::solid(color),
                        &mut opt_canvas,
                        area,
                    );
                    assert!(paths.row_has_crossings.is_empty());
                    assert_eq!(
                        opt_pixels, ref_pixels,
                        "mismatch width={width} even_odd={even_odd} alpha={}",
                        bg_color[3]
                    );
                }
            }
        }
    }

    #[test]
    fn axis_aligned_and_linear_crossings_match_reference_bit_for_bit() {
        fn ref_root(a: f32, b: f32, direction: f32, c: f32) -> f32 {
            let denominator = b + direction * (b * b - 4.0 * a * c).max(0.0).sqrt();
            if denominator == 0.0 {
                return 0.0;
            }
            (-2.0 * c / denominator).clamp(0.0, 1.0)
        }
        fn ref_cross(tile: &PathTile, curves: &[PathCurve], area: DamageRegion) -> Paths {
            let width = (area.right - area.left) as usize;
            let height = (area.bottom - area.top) as usize;
            let mut out = Paths::default();
            out.left.reset(width * height, height);
            out.up.reset(width * height, width);
            for curve in curves {
                if !curve_is_finite(curve) {
                    continue;
                }
                for (endpoint, step) in [(curve.p0, curve.sign), (curve.p1, -curve.sign)] {
                    if endpoint.y <= tile.reference.y {
                        let column = first_center(endpoint.x).max(area.left);
                        if column < area.right {
                            out.up.first_steps[(column - area.left) as usize] += step;
                        }
                    } else if endpoint.x <= tile.reference.x {
                        let row = first_center(endpoint.y).max(area.top);
                        if row < area.bottom {
                            out.left.first_steps[(row - area.top) as usize] -= step;
                        }
                    }
                }
                let rows = first_center(curve.p0.y).max(area.top)
                    ..first_center(curve.p1.y).min(area.bottom);
                let along_y = |c| ref_root(curve.a.y, curve.b.y, 1.0, c);
                for y in rows {
                    let t = along_y(curve.p0.y - (y as f32 + 0.5));
                    let crossing = (curve.a.x * t + curve.b.x) * t + curve.p0.x;
                    let row = (y - area.top) as usize * width;
                    let column = crossing.floor() as i32;
                    if column < area.left {
                        out.left.steps[row] += curve.sign;
                    } else if column < area.right {
                        let pixel = row + (column - area.left) as usize;
                        let next = (column + 1 < area.right).then_some(pixel + 1);
                        let covered = (column + 1) as f32 - crossing;
                        out.left.add(pixel, next, covered, curve.sign);
                    }
                }
                let direction = if curve.p1.x > curve.p0.x { 1.0 } else { -1.0 };
                let step = -curve.sign * direction;
                let columns = first_center(curve.p0.x.min(curve.p1.x)).max(area.left)
                    ..first_center(curve.p0.x.max(curve.p1.x)).min(area.right);
                let along_x = |c| ref_root(curve.a.x, curve.b.x, direction, c);
                for x in columns {
                    let t = along_x(curve.p0.x - (x as f32 + 0.5));
                    let crossing = (curve.a.y * t + curve.b.y) * t + curve.p0.y;
                    let column = (x - area.left) as usize;
                    let row = crossing.floor() as i32;
                    if row < area.top {
                        out.up.steps[column] += step;
                    } else if row < area.bottom {
                        let pixel = (row - area.top) as usize * width + column;
                        let next = (row + 1 < area.bottom).then_some(pixel + width);
                        out.up.add(pixel, next, (row + 1) as f32 - crossing, step);
                    }
                }
            }
            out
        }

        let area = DamageRegion {
            left: 4,
            top: 4,
            right: 20,
            bottom: 20,
        };
        let tile = PathTile {
            paint: 0,
            curve_start: 0,
            curve_count: 7,
            backdrop: 0,
            top_left: Point::new(4.0, 4.0),
            bottom_right: Point::new(20.0, 20.0),
            reference: Point::new(4.0, 4.0),
            curves_top_left: Point::new(0.0, 0.0),
            curves_bottom_right: Point::new(24.0, 24.0),
        };
        let curves = [
            PathCurve {
                p0: Point::new(7.25, 5.0),
                p1: Point::new(7.25, 17.0),
                a: Point::new(0.0, 0.0),
                b: Point::new(0.0, 12.0),
                sign: 1.0,
                pad: 0,
            },
            PathCurve {
                p0: Point::new(1.5, 6.0),
                p1: Point::new(1.5, 14.0),
                a: Point::new(0.0, 0.0),
                b: Point::new(0.0, 8.0),
                sign: -1.0,
                pad: 0,
            },
            PathCurve {
                p0: Point::new(5.0, 9.75),
                p1: Point::new(18.0, 9.75),
                a: Point::new(0.0, 0.0),
                b: Point::new(13.0, 0.0),
                sign: 1.0,
                pad: 0,
            },
            PathCurve {
                p0: Point::new(6.0, 1.5),
                p1: Point::new(16.0, 1.5),
                a: Point::new(0.0, 0.0),
                b: Point::new(10.0, 0.0),
                sign: -1.0,
                pad: 0,
            },
            PathCurve {
                p0: Point::new(6.0, 5.0),
                p1: Point::new(19.0, 18.0),
                a: Point::new(0.0, 0.0),
                b: Point::new(13.0, 13.0),
                sign: 1.0,
                pad: 0,
            },
            PathCurve {
                p0: Point::new(18.0, 6.0),
                p1: Point::new(6.0, 18.0),
                a: Point::new(-4.0, 4.0),
                b: Point::new(-8.0, 8.0),
                sign: -1.0,
                pad: 0,
            },
            PathCurve {
                p0: Point::new(17.0, 7.0),
                p1: Point::new(5.0, 16.0),
                a: Point::new(0.0, 0.0),
                b: Point::new(-12.0, 9.0),
                sign: 1.0,
                pad: 0,
            },
        ];

        let mut opt = Paths::default();
        opt.cross(&tile, &curves, area);
        let expected = ref_cross(&tile, &curves, area);
        assert_eq!(opt.left.steps, expected.left.steps);
        assert_eq!(opt.left.closeness, expected.left.closeness);
        assert_eq!(opt.left.first_steps, expected.left.first_steps);
        assert_eq!(opt.up.steps, expected.up.steps);
        assert_eq!(opt.up.closeness, expected.up.closeness);
        assert_eq!(opt.up.first_steps, expected.up.first_steps);

        // Verify `row_has_crossings[row_idx + 1]` is set when `record_up_crossing` spills into the
        // next row (e.g. a sloped curve crossing above row 2 with no horizontal crossing on row 2),
        // and so does a horizontal line.
        let small_area = DamageRegion {
            left: 0,
            top: 0,
            right: 6,
            bottom: 4,
        };
        let spill_tile = PathTile {
            paint: 0,
            curve_start: 0,
            curve_count: 1,
            backdrop: 0,
            top_left: Point::new(0.0, 0.0),
            bottom_right: Point::new(6.0, 4.0),
            reference: Point::new(0.0, 0.0),
            curves_top_left: Point::new(0.0, 0.0),
            curves_bottom_right: Point::new(6.0, 4.0),
        };
        for slope in [0.01, 0.0] {
            let spill_curve = [PathCurve {
                p0: Point::new(1.0, 1.25),
                p1: Point::new(4.0, 1.25),
                a: Point::new(0.0, 0.0),
                b: Point::new(3.0, slope),
                sign: -1.0,
                pad: 0,
            }];
            let mut spill = Paths::default();
            spill.cross(&spill_tile, &spill_curve, small_area);
            assert!(spill.row_has_crossings[1]);
            assert!(spill.row_has_crossings[2]);
        }
    }

    #[test]
    fn coverage_rows_match_single_pixels() {
        const WIDTH: usize = 7;
        let left_steps = [0.25, 0.5, 0.0, -0.75, 1.0, 0.5, -0.5];
        let up_steps = [1.0, 0.0, 0.5, 0.25, 0.0, -0.5, 1.0];
        let left_closeness = [0.0, 0.75, 0.0, 0.5, 0.0, 0.0, 0.25];
        let up_closeness = [0.5, 0.0, 0.0, 0.25, 0.0, 0.0, 1.0];
        for closeness in [1.0, 0.0] {
            let [left_closeness, up_closeness] =
                [left_closeness, up_closeness].map(|values| values.map(|value| value * closeness));
            let [mut covered, mut winding_up] = [[0.0; WIDTH]; 2];
            fill_coverage_row::<false>(
                &mut covered,
                0.5,
                &left_steps,
                &up_steps,
                &left_closeness,
                &up_closeness,
                &mut winding_up,
            );
            let mut winding_left = 0.5;
            for x in 0..WIDTH {
                winding_left += left_steps[x];
                assert_eq!(winding_up[x], up_steps[x]);
                let winding = [winding_left, up_steps[x]];
                let expected = coverage(winding, [left_closeness[x], up_closeness[x]], false);
                assert_eq!(covered[x], expected, "pixel {x}");
            }
        }
    }

    #[test]
    fn varied_paint_clean_and_crossed_rows_match_reference() {
        use gpui::{linear_color_stop, linear_gradient, point, size};

        let width = 9usize;
        let height = 5usize;
        let area = DamageRegion {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        let bounds = Bounds::new(
            point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size(ScaledPixels(width as f32), ScaledPixels(height as f32)),
        );
        let bg = linear_gradient(
            90.0,
            linear_color_stop(gpui::hsla(0.55, 0.9, 0.55, 1.0), 0.0),
            linear_color_stop(gpui::hsla(0.75, 0.85, 0.6, 0.8), 1.0),
        );

        let setup = |paths: &mut Paths, with_clean_flags: bool| {
            paths.left.reset(width * height, height);
            paths.up.reset(width * height, width);
            paths.row_has_crossings = if with_clean_flags {
                vec![false; height]
            } else {
                Vec::new()
            };
            if with_clean_flags {
                paths.row_has_crossings[1] = true;
            }
            paths.left.steps[width + 1] = 0.6;
            paths.left.closeness[width + 1] = 0.4;
            paths.up.steps[width + 2] = 1.0;
            paths.left.first_steps[2] = 1.0;
            paths.left.first_steps[3] = -1.0;
        };

        for even_odd in [false, true] {
            let mut opt_paths = Paths::default();
            setup(&mut opt_paths, true);
            let mut opt_pixels = vec![0xff11_2233u32; width * height];
            let mut opt_canvas = Canvas::new(&mut opt_pixels, width, height);
            let mut strips = Strips::default();
            let mut ramps = Ramps::default();
            let mut paint = BackgroundPaint::new(&bg, &bounds, area, &mut strips, &mut ramps);
            opt_paths.fill(0.0, even_odd, &mut paint, &mut opt_canvas, area);

            let mut ref_paths = Paths::default();
            setup(&mut ref_paths, false);
            let mut ref_pixels = vec![0xff11_2233u32; width * height];
            let mut ref_canvas = Canvas::new(&mut ref_pixels, width, height);
            let mut strips2 = Strips::default();
            let mut ramps2 = Ramps::default();
            let mut paint2 = BackgroundPaint::new(&bg, &bounds, area, &mut strips2, &mut ramps2);
            ref_paths.fill(0.0, even_odd, &mut paint2, &mut ref_canvas, area);

            assert_eq!(opt_pixels, ref_pixels, "even_odd={even_odd}");
        }
    }

    #[test]
    fn cross_reuses_and_clears_buffers_when_tile_shrinks() {
        let mut paths = Paths::default();
        let small = DamageRegion {
            left: 0,
            top: 0,
            right: 4,
            bottom: 4,
        };
        let big = DamageRegion {
            left: 0,
            top: 0,
            right: 12,
            bottom: 12,
        };
        let tile = PathTile {
            paint: 0,
            curve_start: 0,
            curve_count: 1,
            backdrop: 0,
            top_left: Point::new(0.0, 0.0),
            bottom_right: Point::new(12.0, 12.0),
            reference: Point::new(0.0, 0.0),
            curves_top_left: Point::new(0.0, 0.0),
            curves_bottom_right: Point::new(12.0, 12.0),
        };
        let curve = [PathCurve {
            p0: Point::new(2.0, 1.0),
            p1: Point::new(2.0, 10.0),
            a: Point::new(0.0, 0.0),
            b: Point::new(0.0, 9.0),
            sign: 1.0,
            pad: 0,
        }];
        paths.cross(&tile, &curve, big);
        paths.cross(&tile, &[], small);
        assert!(paths.left.steps.iter().all(|&v| v == 0.0));
        assert!(paths.left.closeness.iter().all(|&v| v == 0.0));
        assert!(paths.up.steps.iter().all(|&v| v == 0.0));
        assert!(paths.up.closeness.iter().all(|&v| v == 0.0));
        assert_eq!(paths.left.steps.len(), 16);
        assert_eq!(paths.row_has_crossings, vec![false; 4]);
    }

    #[test]
    fn uniform_clean_rows_and_full_coverage_solid_match_reference() {
        let width = 17usize;
        let height = 8usize;
        let area = DamageRegion {
            left: 3,
            top: 2,
            right: 3 + width as i32,
            bottom: 2 + height as i32,
        };
        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size: gpui::size(ScaledPixels(32.0), ScaledPixels(32.0)),
        };
        let backgrounds = [
            gpui::Background::from(gpui::hsla(0.4, 0.7, 0.5, 1.0)),
            gpui::Background::from(gpui::hsla(0.15, 0.65, 0.45, 0.63)),
            gpui::linear_gradient(
                45.0,
                gpui::linear_color_stop(gpui::hsla(0.55, 0.7, 0.5, 1.0), 0.0),
                gpui::linear_color_stop(gpui::hsla(0.85, 0.7, 0.5, 0.7), 1.0),
            ),
        ];
        // Exercise clean uniform rows (up_first_steps_zero = true), non-zero up.first_steps guard
        // (up_first_steps_zero = false), and mixed clean/crossed rows for non-zero and even-odd.
        for up_first_nonzero in [false, true] {
            for backdrop in [0.0f32, 0.5, 1.0, 2.0] {
                for even_odd in [false, true] {
                    for (bg_idx, bg) in backgrounds.iter().enumerate() {
                        let setup = |paths: &mut Paths, allow_fast: bool| {
                            paths.left.reset(width * height, height);
                            paths.up.reset(width * height, width);
                            paths.row_has_crossings.clear();
                            paths.row_has_crossings.resize(height, !allow_fast);
                            paths.up_first_steps_zero = allow_fast && !up_first_nonzero;
                            if up_first_nonzero {
                                paths.up.first_steps[5] = 1.0;
                                paths.up.first_steps[11] = -0.5;
                            }
                            paths.left.first_steps[0] = 0.0;
                            paths.left.first_steps[1] = 1.0;
                            paths.left.first_steps[2] = -0.4;
                            paths.left.first_steps[4] = 0.4;
                            // Row 5 has crossings to verify up_uniform resets cleanly afterward.
                            paths.row_has_crossings[5] = true;
                            paths.left.steps[5 * width + 2] = 0.5;
                            paths.left.closeness[5 * width + 2] = 0.8;
                            paths.up.steps[5 * width + 6] = 1.0;
                        };
                        let mut opt = Paths::default();
                        setup(&mut opt, true);
                        let mut opt_px = vec![0xff22_4466u32; 32 * 16];
                        let mut opt_canvas = Canvas::new(&mut opt_px, 32, 16);
                        let mut s1 = Strips::default();
                        let mut r1 = Ramps::default();
                        let mut p1 = BackgroundPaint::new(bg, &bounds, area, &mut s1, &mut r1);
                        opt.fill(backdrop, even_odd, &mut p1, &mut opt_canvas, area);

                        let mut ref_p = Paths::default();
                        setup(&mut ref_p, false);
                        let mut ref_px = vec![0xff22_4466u32; 32 * 16];
                        let mut ref_canvas = Canvas::new(&mut ref_px, 32, 16);
                        let mut s2 = Strips::default();
                        let mut r2 = Ramps::default();
                        let mut p2 = BackgroundPaint::new(bg, &bounds, area, &mut s2, &mut r2);
                        ref_p.fill(backdrop, even_odd, &mut p2, &mut ref_canvas, area);

                        assert_eq!(
                            opt_px, ref_px,
                            "up_first_nonzero={up_first_nonzero} backdrop={backdrop} even_odd={even_odd} bg={bg_idx}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn non_finite_curves_and_degenerate_roots_do_not_poison_steps() {
        let mut paths = Paths::default();
        let area = DamageRegion {
            left: 0,
            top: 0,
            right: 8,
            bottom: 8,
        };
        let tile = PathTile {
            paint: 0,
            top_left: gpui::point(0.0, 0.0),
            bottom_right: gpui::point(8.0, 8.0),
            reference: gpui::point(0.0, 0.0),
            curves_top_left: gpui::point(0.0, 0.0),
            curves_bottom_right: gpui::point(8.0, 8.0),
            curve_start: 0,
            curve_count: 2,
            backdrop: 0,
        };
        let bad_curves = [
            PathCurve {
                p0: gpui::point(f32::NAN, 1.0),
                p1: gpui::point(4.0, 6.0),
                a: gpui::point(0.0, 0.0),
                b: gpui::point(1.0, 5.0),
                sign: 1.0,
                pad: 0,
            },
            PathCurve {
                p0: gpui::point(1.0, f32::NEG_INFINITY),
                p1: gpui::point(4.0, f32::INFINITY),
                a: gpui::point(0.0, 0.0),
                b: gpui::point(0.0, f32::INFINITY),
                sign: 1.0,
                pad: 0,
            },
        ];
        paths.cross(&tile, &bad_curves, area);
        assert!(paths.left.steps.iter().all(|v| v.is_finite()));
        assert!(paths.up.steps.iter().all(|v| v.is_finite()));
        assert_eq!(root(f32::NAN, 1.0), 0.0);
        assert_eq!(root(1.0, f32::INFINITY), 0.0);
        assert_eq!(root(1.0, 0.0), 0.0);
    }
}
