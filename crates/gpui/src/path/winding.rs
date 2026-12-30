//! Path fills by per-pixel winding.
//!
//! [`PathBuilder`](crate::PathBuilder) turns contours into closed chains of
//! monotone quadratic curves. To paint the resulting [`Path`](crate::Path), we compute the
//! winding number at each pixel on the GPU, as in Eric Lengyel's Slug: we
//! cast rays leftward and upward from the pixel and count crossings with the
//! path's curves. Crossings within the pixel contribute partial winding to
//! approximate coverage across its area. Coverage is then determined by the
//! fill rule.
//!
//! To reduce the number of curves tested against each ray, we preprocess the
//! path on the CPU, binning its curves into square cells. Each cell lists the
//! curves intersecting or near it. The cell size is chosen per path to balance
//! the cost of binning against the cost of shading (see `cell_size`).
//!
//! Curves outside a cell's list cannot contribute partial winding, so the
//! binner sums their winding contributions along a leftward ray from the
//! cell's top-left corner into a *backdrop*. For each pixel, the shader starts
//! with this backdrop and adds the contributions of the listed curves. It also
//! corrects the backdrop to account for unlisted curves' contribution between the
//! corner and the pixel.
//!
//! Neighboring cells with the same curve list and backdrop are merged into
//! rectangular [`PathTile`]s, which are uploaded to and drawn by the GPU. For
//! example, a large rectangle can become nine tiles: four corners, four edges,
//! and an interior.

use crate::{
    Bounds, PathCurve, PathTile, Point, ScaledPixels,
    buffer_retention::{BufferRetention, min_capacity_for, shrink_vec},
    point,
};
use gpui_util::collections::FxBuildHasher;
use std::{
    cell::RefCell,
    hash::BuildHasher,
    sync::{
        OnceLock,
        atomic::{AtomicU8, Ordering},
    },
};

/// A tile lists every curve within this distance of its bounds. Any other curve
/// is more than half a pixel away from the tile, so it cannot contribute partial winding.
/// The extra 1/256 covers the rasterizer snapping tile edges to its subpixel grid.
const MARGIN: f32 = 0.5 + 1.0 / 256.0;

/// `f32::min`, `max` and `clamp` without IEEE-compliant NaN handling, which costs a
/// compare and blend per call on x86-64's baseline target.
trait FastFloat {
    fn fast_min(self, other: f32) -> f32;
    fn fast_max(self, other: f32) -> f32;
    fn fast_clamp(self, min: f32, max: f32) -> f32;
}

impl FastFloat for f32 {
    #[inline(always)]
    fn fast_min(self, other: f32) -> f32 {
        if self < other { self } else { other }
    }

    #[inline(always)]
    fn fast_max(self, other: f32) -> f32 {
        if self > other { self } else { other }
    }

    #[inline(always)]
    fn fast_clamp(self, min: f32, max: f32) -> f32 {
        self.fast_max(min).fast_min(max)
    }
}

/// A path's curves binned into tiles for one display scale.
#[derive(Debug, Default)]
pub(crate) struct PathTiles {
    bounds: Bounds<ScaledPixels>,
    tiles: Vec<PathTile>,
    /// Every tile's curve list, concatenated.
    curves: Vec<PathCurve>,
    geometry_key: OnceLock<u64>,
    /// Cached `NaN` scan: `0` = unchecked, `1` = no `NaN`, `2` = contains `NaN`.
    no_nan: AtomicU8,
}

#[inline(always)]
fn f32_nan_bits(value: f32) -> u32 {
    (value.to_bits() & 0x7fff_ffff).saturating_sub(0x7f80_0000)
}

impl PartialEq for PathTiles {
    fn eq(&self, other: &Self) -> bool {
        if std::ptr::eq(self, other) && self.has_no_nan() {
            return true;
        }
        if self.tiles.len() != other.tiles.len() || self.curves.len() != other.curves.len() {
            return false;
        }
        let bounds_eq = (self.bounds.origin.x.0 == other.bounds.origin.x.0)
            & (self.bounds.origin.y.0 == other.bounds.origin.y.0)
            & (self.bounds.size.width.0 == other.bounds.size.width.0)
            & (self.bounds.size.height.0 == other.bounds.size.height.0);
        if !bounds_eq {
            return false;
        }
        for (a, b) in self.tiles.iter().zip(&other.tiles) {
            let PathTile {
                paint,
                curve_start,
                curve_count,
                backdrop,
                top_left,
                bottom_right,
                reference,
                curves_top_left,
                curves_bottom_right,
            } = a;
            let same = ((*paint ^ b.paint)
                | (*curve_start ^ b.curve_start)
                | (*curve_count ^ b.curve_count)
                | ((*backdrop as u32) ^ (b.backdrop as u32))
                == 0)
                & (top_left.x == b.top_left.x)
                & (top_left.y == b.top_left.y)
                & (bottom_right.x == b.bottom_right.x)
                & (bottom_right.y == b.bottom_right.y)
                & (reference.x == b.reference.x)
                & (reference.y == b.reference.y)
                & (curves_top_left.x == b.curves_top_left.x)
                & (curves_top_left.y == b.curves_top_left.y)
                & (curves_bottom_right.x == b.curves_bottom_right.x)
                & (curves_bottom_right.y == b.curves_bottom_right.y);
            if !same {
                return false;
            }
        }
        for (a, b) in self.curves.iter().zip(&other.curves) {
            let PathCurve {
                p0,
                p1,
                a: coeff_a,
                b: coeff_b,
                sign,
                pad,
            } = a;
            let same = (*pad == b.pad)
                & (p0.x == b.p0.x)
                & (p0.y == b.p0.y)
                & (p1.x == b.p1.x)
                & (p1.y == b.p1.y)
                & (coeff_a.x == b.a.x)
                & (coeff_a.y == b.a.y)
                & (coeff_b.x == b.b.x)
                & (coeff_b.y == b.b.y)
                & (*sign == b.sign);
            if !same {
                return false;
            }
        }
        true
    }
}

impl PathTiles {
    fn has_no_nan(&self) -> bool {
        match self.no_nan.load(Ordering::Relaxed) {
            1 => return true,
            2 => return false,
            _ => {}
        }
        let mut nan = f32_nan_bits(self.bounds.origin.x.0)
            | f32_nan_bits(self.bounds.origin.y.0)
            | f32_nan_bits(self.bounds.size.width.0)
            | f32_nan_bits(self.bounds.size.height.0);
        for tile in &self.tiles {
            let PathTile {
                paint: _,
                curve_start: _,
                curve_count: _,
                backdrop: _,
                top_left,
                bottom_right,
                reference,
                curves_top_left,
                curves_bottom_right,
            } = tile;
            nan |= f32_nan_bits(top_left.x)
                | f32_nan_bits(top_left.y)
                | f32_nan_bits(bottom_right.x)
                | f32_nan_bits(bottom_right.y)
                | f32_nan_bits(reference.x)
                | f32_nan_bits(reference.y)
                | f32_nan_bits(curves_top_left.x)
                | f32_nan_bits(curves_top_left.y)
                | f32_nan_bits(curves_bottom_right.x)
                | f32_nan_bits(curves_bottom_right.y);
        }
        for curve in &self.curves {
            let PathCurve {
                p0,
                p1,
                a,
                b,
                sign,
                pad: _,
            } = curve;
            nan |= f32_nan_bits(p0.x)
                | f32_nan_bits(p0.y)
                | f32_nan_bits(p1.x)
                | f32_nan_bits(p1.y)
                | f32_nan_bits(a.x)
                | f32_nan_bits(a.y)
                | f32_nan_bits(b.x)
                | f32_nan_bits(b.y)
                | f32_nan_bits(*sign);
        }
        let clean = nan == 0;
        self.no_nan
            .store(if clean { 1 } else { 2 }, Ordering::Relaxed);
        clean
    }
    /// What is left of a path with these bounds, if all of it is outside `mask`.
    pub(super) fn outside(
        bounds: Bounds<ScaledPixels>,
        mask: Bounds<ScaledPixels>,
    ) -> Option<Self> {
        (!bounds.dilate(ScaledPixels(MARGIN)).intersects(&mask)).then(|| Self {
            bounds,
            ..Self::default()
        })
    }

    pub(crate) fn bounds(&self) -> Bounds<ScaledPixels> {
        self.bounds
    }

    pub(crate) fn painted_bounds(&self) -> Bounds<ScaledPixels> {
        if self.tiles.is_empty() {
            return self.bounds;
        }
        self.bounds.dilate(ScaledPixels(MARGIN))
    }

    pub(crate) fn tiles(&self) -> &[PathTile] {
        &self.tiles
    }

    pub(crate) fn curves(&self) -> &[PathCurve] {
        &self.curves
    }

    pub(crate) fn geometry_key(&self) -> u64 {
        *self
            .geometry_key
            .get_or_init(|| FxBuildHasher.hash_one((&self.curves, &self.tiles)))
    }

    pub(super) fn all_visible(&self, mask: Bounds<ScaledPixels>) -> bool {
        self.tiles.iter().all(|tile| visible(tile, mask))
    }

    /// The tiles that [`Self::retain_visible`] would leave.
    pub(super) fn visible(&self, mask: Bounds<ScaledPixels>) -> Self {
        let (mut tiles, mut curves) = (Vec::new(), Vec::new());
        for tile in self.tiles.iter().filter(|tile| visible(tile, mask)) {
            tiles.push(PathTile {
                curve_start: curves.len() as u32,
                ..*tile
            });
            let start = tile.curve_start as usize;
            curves.extend_from_slice(&self.curves[start..][..tile.curve_count as usize]);
        }
        shrink_excess(&mut tiles);
        shrink_excess(&mut curves);
        Self {
            bounds: self.bounds,
            tiles,
            curves,
            geometry_key: OnceLock::new(),
            no_nan: AtomicU8::new(0),
        }
    }

    /// Drops the tiles that lie entirely outside `mask`, along with their curves.
    pub(crate) fn retain_visible(&mut self, mask: Bounds<ScaledPixels>) {
        self.geometry_key.take();
        *self.no_nan.get_mut() = 0;
        let curves = &mut self.curves;
        let mut kept = 0;
        // Tiles are in the order of their curve lists, so the lists only move down.
        self.tiles.retain_mut(|tile| {
            let keep = visible(tile, mask);
            if keep {
                let start = tile.curve_start as usize;
                let count = tile.curve_count as usize;
                if start != kept {
                    curves.copy_within(start..start + count, kept);
                    tile.curve_start = kept as u32;
                }
                kept += count;
            }
            keep
        });
        curves.truncate(kept);
        shrink_excess(&mut self.tiles);
        shrink_excess(&mut self.curves);
    }
}

fn shrink_excess<T>(vec: &mut Vec<T>) {
    if vec.is_empty() {
        *vec = Vec::new();
    } else if vec.capacity() > vec.len().saturating_add(vec.len() / 2) {
        vec.shrink_to_fit();
    }
}

fn visible(tile: &PathTile, mask: Bounds<ScaledPixels>) -> bool {
    tile.top_left.x < mask.right().0
        && tile.top_left.y < mask.bottom().0
        && tile.bottom_right.x > mask.origin.x.0
        && tile.bottom_right.y > mask.origin.y.0
}

/// The rasterizer snaps tile edges to its subpixel grid, so it can shade a
/// pixel just outside a tile. Dilate the curves box by more than the largest
/// snapping error so trimmed pixels outside the box aren't wrongly filled.
const BOX_MARGIN: f32 = MARGIN + 1.0 / 16.0;

pub(super) fn bin(curves: &[PathCurve], even_odd: bool, scale: f32) -> PathTiles {
    debug_assert!(scale > 0.0 && scale.is_finite(), "invalid scale {scale}");
    #[cfg(test)]
    BINNED_PATHS.set(BINNED_PATHS.get() + 1);
    if curves.is_empty() {
        return PathTiles::default();
    }
    BINNER.with_borrow_mut(|binner| {
        let (min, max, length) = binner.scale(curves, scale);
        let input_used = binner.input.len();
        let Some(grid) = Grid::covering(min, max, curves.len(), length) else {
            log::warn!("path spanning {min:?} to {max:?} device pixels overflows; skipping");
            binner.shrink_buffers(input_used, 0, 0, 0, 0, 0, 0, 0);
            return PathTiles::default();
        };
        let device = |p: Point<f32>| point(ScaledPixels(p.x), ScaledPixels(p.y));
        if grid.rows == 1 && grid.columns == 1 {
            let (tiles, curves) = binner.bin_single_cell(&grid, even_odd);
            let keys_used = binner.keys_used;
            binner.shrink_buffers(input_used, 0, 1, 1, keys_used, 0, 0, 0);
            return PathTiles {
                bounds: Bounds::from_corners(device(min), device(max)),
                tiles,
                curves,
                geometry_key: OnceLock::new(),
                no_nan: AtomicU8::new(0),
            };
        }
        let presort = grid.should_presort(curves.len(), length);
        let spans_used = if presort {
            binner.list_curves::<true>(&grid)
        } else {
            binner.list_curves::<false>(&grid)
        };
        let cell_ends_used = binner.cell_ends.len();
        let steps_used = binner.steps.len();
        let keys_used = binner.keys_used;
        let (tiles, curves, row_runs_used, out_tiles_used, out_curves_used) = if presort {
            binner.merge_cells::<true>(&grid, even_odd)
        } else {
            binner.merge_cells::<false>(&grid, even_odd)
        };
        binner.shrink_buffers(
            input_used,
            spans_used,
            cell_ends_used,
            steps_used,
            keys_used,
            row_runs_used,
            out_tiles_used,
            out_curves_used,
        );
        PathTiles {
            bounds: Bounds::from_corners(device(min), device(max)),
            tiles,
            curves,
            geometry_key: OnceLock::new(),
            no_nan: AtomicU8::new(0),
        }
    })
}

// Even with u32::MAX curves, the area and listing cost fit comfortably
// in f32 up to this extent. Keep the original rounding for those paths.
const MAX_F32_EXTENT: f32 = u32::MAX as f32;

/// Picks the power-of-two cell size that minimizes the estimated time spent
/// binning and shading. Smaller cells list each curve in more cells, which
/// costs CPU time. Larger cells make the shader evaluate each listed curve at
/// more pixels, which costs GPU time.
///
/// We estimate the binning and shading time by the following cost model,
/// expressed in terms of shader evaluations of one curve at one pixel:
///
/// ```text
/// cost = listings * (LISTING_CPU_COST + area) + empty_cells * EMPTY_CELL_CPU_COST
/// ```
fn cell_size<T>(curves: T, length: T, size: Point<f32>) -> f32
where
    T: Copy
        + From<f32>
        + PartialOrd
        + std::ops::Add<Output = T>
        + std::ops::Sub<Output = T>
        + std::ops::Mul<Output = T>
        + std::ops::Div<Output = T>,
{
    // The CPU time of a listing and an empty cell, in shader evaluations,
    // measured about 634 and 207 on a desktop (RX 6600) and 68 and 21 on an
    // integrated GPU (HD 4600). Of the values in between, these lost the least
    // on either machine, measuring CPU and GPU time on realistic paths. Walking
    // a cell that lists curves has no cost: giving it one made dashed lines use
    // larger cells, which cost far more GPU time than it saved on the CPU.
    const LISTING_CPU_COST: f32 = 320.0;
    const EMPTY_CELL_CPU_COST: f32 = 95.0;
    // Smaller cells save GPU time, but on realistic paths they measured
    // costing more CPU time than they saved, on both machines.
    const MIN_CELL_SIZE: f32 = 16.0;
    // Limits the grid's memory and walking time when the estimate undercounts
    // empty cells, as when most curves crowd into a few cells of a large path.
    const MAX_GRID_CELLS: f32 = 4096.0;

    let grid_cells = |cell_size: f32| {
        ((size.x / cell_size).floor() + 1.0) * ((size.y / cell_size).floor() + 1.0)
    };
    let extent = size.x.fast_max(size.y);
    let mut cell_size = MIN_CELL_SIZE;
    while grid_cells(cell_size) > MAX_GRID_CELLS {
        cell_size *= 2.0;
    }
    let mut best = (T::from(f32::INFINITY), cell_size);
    loop {
        let listings = if cell_size >= extent {
            curves
        } else {
            // Since curves are monotone, each crosses about `(w + h) / cell_size` grid lines.
            curves + length / T::from(cell_size)
        };
        let area = T::from(cell_size.fast_min(size.x)) * T::from(cell_size.fast_min(size.y))
            / T::from(2.0);
        let cells = T::from(grid_cells(cell_size));
        let empty_cells = if cells > listings {
            cells - listings
        } else {
            T::from(0.0)
        };
        let cost = listings * (T::from(LISTING_CPU_COST) + area)
            + empty_cells * T::from(EMPTY_CELL_CPU_COST);
        if cost < best.0 {
            best = (cost, cell_size);
        }
        let next = cell_size * 2.0;
        if cell_size >= extent || !next.is_finite() {
            return best.1;
        }
        cell_size = next;
    }
}

fn fills(winding: i32, even_odd: bool) -> bool {
    if even_odd {
        winding % 2 != 0
    } else {
        winding != 0
    }
}

#[derive(Clone, Copy)]
struct CurveSummary {
    p0_x: f32,
    p0_y: f32,
    p1_x: f32,
    p1_y: f32,
    step: i32,
}

impl CurveSummary {
    #[inline(always)]
    fn from_curve(curve: &PathCurve) -> Self {
        Self {
            p0_x: curve.p0.x,
            p0_y: curve.p0.y,
            p1_x: curve.p1.x,
            p1_y: curve.p1.y,
            step: curve.step(),
        }
    }
}

#[derive(Default)]
struct Binner {
    /// The path's curves, scaled into device pixels.
    input: Vec<PathCurve>,
    /// Presorted copies of `input` (in ascending `min_x` order) when `PRESORT` is active,
    /// keeping `input` intact while making `find_spans`, `Measure`, and tile emission sequential.
    sorted_input: Vec<PathCurve>,
    /// Compact 20-byte endpoint/step summaries indexed identically to the active curve buffer.
    summaries: Vec<CurveSummary>,
    spans: Vec<Span>,
    /// Per cell, where its list ends in `keys`. Reused while binning, as in a
    /// counting sort: `find_spans` stores each cell's count here, and
    /// `fill_cells` turns the counts into starts and advances them as it
    /// fills each list.
    cell_ends: Vec<usize>,
    /// Per cell, the winding steps of curves crossing its row's top to its
    /// left, other than those it lists.
    steps: Vec<i32>,
    /// Each cell's listings: a curve's leftmost x above its index.
    keys: Vec<u64>,
    /// Number of active entries in `keys` for the current bin call.
    keys_used: usize,
    /// Number of cells with at least one listed curve, used to size `tiles` without repeated growth.
    non_empty_cells: usize,
    /// The current row's runs.
    runs: Vec<Run>,
    /// The previous row's runs, whose tiles the current row can extend down.
    above: Vec<Run>,
    /// Reusable output staging for small multi-cell paths to avoid over-allocation + `shrink_to_fit`.
    out_tiles: Vec<PathTile>,
    out_curves: Vec<PathCurve>,
    retention: BinnerRetention,
}

#[derive(Default)]
struct BinnerRetention {
    input: BufferRetention,
    sorted_input: BufferRetention,
    summaries: BufferRetention,
    spans: BufferRetention,
    cell_ends: BufferRetention,
    steps: BufferRetention,
    keys: BufferRetention,
    runs: BufferRetention,
    above: BufferRetention,
    out_tiles: BufferRetention,
    out_curves: BufferRetention,
}

thread_local! {
    static BINNER: RefCell<Binner> = Default::default();
}

#[cfg(test)]
thread_local! {
    /// How many paths the current test has binned.
    pub(crate) static BINNED_PATHS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A curve's run of consecutive cells within a row.
struct Span {
    cell: u32,
    count: u32,
    key: u64,
}

impl Binner {
    fn scale(&mut self, curves: &[PathCurve], scale: f32) -> (Point<f32>, Point<f32>, f64) {
        let mut min = point(f32::INFINITY, f32::INFINITY);
        let mut max = point(f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut length = 0.0;
        let mut wide_length = 0.0;
        self.input.clear();
        self.input.extend(curves.iter().map(|curve| {
            let curve = curve.scaled(scale);
            // The extents of a monotone curve can be computed from its endpoints.
            min.x = min.x.fast_min(curve.min_x());
            max.x = max.x.fast_max(curve.max_x());
            min.y = min.y.fast_min(curve.p0.y);
            max.y = max.y.fast_max(curve.p1.y);
            let width = curve.max_x() - curve.min_x();
            if width > MAX_F32_EXTENT || curve.p1.y - curve.p0.y > MAX_F32_EXTENT {
                wide_length += f64::from(width) + (f64::from(curve.p1.y) - f64::from(curve.p0.y));
            } else {
                length += width + curve.p1.y - curve.p0.y;
            }
            curve
        }));
        let length = f64::from(length) + wide_length;
        (min, max, length)
    }

    fn bin_single_cell(&mut self, grid: &Grid, even_odd: bool) -> (Vec<PathTile>, Vec<PathCurve>) {
        let len = self.input.len();
        self.keys.clear();
        self.keys.extend(
            self.input
                .iter()
                .enumerate()
                .map(|(index, curve)| curve.key(index)),
        );
        self.keys_used = len;
        if len <= 16 {
            for i in 1..len {
                let key = self.keys[i];
                let mut j = i;
                while j > 0 && self.keys[j - 1] > key {
                    self.keys[j] = self.keys[j - 1];
                    j -= 1;
                }
                self.keys[j] = key;
            }
        } else {
            self.keys.sort_unstable();
        }
        let cell = grid.cell(0, 0);
        let mut measure = Measure::new(cell, 0);
        let mut curves = Vec::with_capacity(len);
        for &key in &self.keys {
            let curve = &self.input[key as u32 as usize];
            measure.add_curve(curve);
            curves.push(*curve);
        }
        let Some((top_left, bottom_right)) = measure.quad(even_odd) else {
            return (Vec::new(), Vec::new());
        };
        let tiles = vec![PathTile {
            paint: 0,
            curve_start: 0,
            curve_count: len as u32,
            top_left,
            bottom_right,
            reference: cell.top_left(),
            backdrop: 0,
            curves_top_left: point(measure.min.x - BOX_MARGIN, measure.min.y - BOX_MARGIN),
            curves_bottom_right: point(measure.max.x + BOX_MARGIN, measure.max.y + BOX_MARGIN),
        }];
        (tiles, curves)
    }

    fn list_curves<const PRESORT: bool>(&mut self, grid: &Grid) -> usize {
        let cells = grid.rows * grid.columns;
        debug_assert!(cells <= u32::MAX as usize);
        self.cell_ends.clear();
        self.steps.clear();
        self.steps.resize(cells, 0);
        if cells == 1 {
            self.keys.clear();
            self.keys.extend(
                self.input
                    .iter()
                    .enumerate()
                    .map(|(index, curve)| curve.key(index)),
            );
            self.keys_used = self.input.len();
            self.non_empty_cells = 1;
            self.summaries.clear();
            self.summaries
                .extend(self.input.iter().map(CurveSummary::from_curve));
            // A single cell lists every curve and has no backdrop steps.
            self.cell_ends.push(self.input.len());
            0
        } else {
            self.cell_ends.resize(cells, 0);
            if PRESORT {
                // Sort once by leftmost x, then materialize `sorted_input` & `summaries` in that
                // sequential order so `find_spans`, `Measure`, and tile emission read sequentially.
                self.keys.clear();
                self.keys.extend(
                    self.input
                        .iter()
                        .enumerate()
                        .map(|(index, curve)| curve.key(index)),
                );
                self.keys.sort_unstable();
                self.sorted_input.clear();
                self.sorted_input.reserve(self.input.len());
                self.summaries.clear();
                self.summaries.reserve(self.input.len());
                for &key in &self.keys {
                    let curve = self.input[key as u32 as usize];
                    self.sorted_input.push(curve);
                    self.summaries.push(CurveSummary::from_curve(&curve));
                }
            } else {
                self.summaries.clear();
                self.summaries.reserve(self.input.len());
                self.summaries
                    .extend(self.input.iter().map(CurveSummary::from_curve));
            }
            self.find_spans::<PRESORT>(grid);
            self.fill_cells();
            self.spans.len()
        }
    }

    fn find_spans<const PRESORT: bool>(&mut self, grid: &Grid) {
        #[inline(always)]
        #[expect(clippy::too_many_arguments)]
        fn push_span(
            spans: &mut Vec<Span>,
            cell_ends: &mut [usize],
            steps: &mut [i32],
            columns: usize,
            row: usize,
            first: usize,
            last: usize,
            key: u64,
            crosses_top: bool,
            step: i32,
        ) {
            let cell = row * columns + first;
            let count = last + 1 - first;
            spans.push(Span {
                cell: cell as u32,
                count: count as u32,
                key,
            });
            if count == 1 {
                cell_ends[cell] += 1;
            } else {
                for listings in &mut cell_ends[cell..cell + count] {
                    *listings += 1;
                }
            }
            // If this curve contributes to cell backdrops, record its contribution
            // in the first cell to the right of its span.
            if crosses_top && last + 1 < columns {
                steps[cell + count] += step;
            }
        }

        self.spans.clear();
        let active_curves = if PRESORT {
            &self.sorted_input
        } else {
            &self.input
        };
        let cell_ends = self.cell_ends.as_mut_slice();
        let steps = self.steps.as_mut_slice();
        let columns = grid.columns;
        for (index, curve) in active_curves.iter().enumerate() {
            let min_x = curve.min_x();
            let max_x = curve.max_x();
            let key = u64::from(ordered_bits(min_x)) << 32 | index as u64;
            let first_row = grid.row_of(curve.p0.y - MARGIN);
            let last_row = grid.row_of(curve.p1.y + MARGIN);
            if first_row == last_row {
                let first = grid.column_of(min_x - MARGIN);
                let last = grid.column_of(max_x + MARGIN);
                let row_top = grid.y(first_row);
                push_span(
                    &mut self.spans,
                    cell_ends,
                    steps,
                    columns,
                    first_row,
                    first,
                    last,
                    key,
                    curve.crosses(row_top),
                    curve.step(),
                );
                continue;
            }
            let step = curve.step();
            let mut row_top = grid.y(first_row);
            if curve.a.y == 0.0 && curve.a.x == 0.0 {
                if curve.b.y == 0.0 {
                    let first = grid.column_of(min_x - MARGIN);
                    let last = grid.column_of(max_x + MARGIN);
                    for row in first_row..=last_row {
                        push_span(
                            &mut self.spans,
                            cell_ends,
                            steps,
                            columns,
                            row,
                            first,
                            last,
                            key,
                            false,
                            step,
                        );
                    }
                    continue;
                }
                let slope = f64::from(curve.b.x) / f64::from(curve.b.y);
                let p0_x = f64::from(curve.p0.x);
                let p0_y = f64::from(curve.p0.y);
                for row in first_row..=last_row {
                    let row_bottom = grid.y(row + 1);
                    let top = (row_top - MARGIN).fast_max(curve.p0.y);
                    let bottom = (row_bottom + MARGIN).fast_min(curve.p1.y);
                    let x_top = if top <= curve.p0.y {
                        curve.p0.x
                    } else {
                        (p0_x + (f64::from(top) - p0_y) * slope) as f32
                    };
                    let x_bottom = if bottom >= curve.p1.y {
                        curve.p1.x
                    } else {
                        (p0_x + (f64::from(bottom) - p0_y) * slope) as f32
                    };
                    let low = x_top.fast_min(x_bottom).fast_max(min_x);
                    let high = x_top.fast_max(x_bottom).fast_min(max_x);
                    push_span(
                        &mut self.spans,
                        cell_ends,
                        steps,
                        columns,
                        row,
                        grid.column_of(low - MARGIN),
                        grid.column_of(high + MARGIN),
                        key,
                        curve.crosses(row_top),
                        step,
                    );
                    row_top = row_bottom;
                }
            } else {
                for row in first_row..=last_row {
                    let row_bottom = grid.y(row + 1);
                    let top = (row_top - MARGIN).fast_max(curve.p0.y);
                    let bottom = (row_bottom + MARGIN).fast_min(curve.p1.y);
                    let x_top = if top <= curve.p0.y {
                        curve.p0.x
                    } else {
                        curve.x_at_y(top)
                    };
                    let x_bottom = if bottom >= curve.p1.y {
                        curve.p1.x
                    } else {
                        curve.x_at_y(bottom)
                    };
                    let low = x_top.fast_min(x_bottom).fast_max(min_x);
                    let high = x_top.fast_max(x_bottom).fast_min(max_x);
                    push_span(
                        &mut self.spans,
                        cell_ends,
                        steps,
                        columns,
                        row,
                        grid.column_of(low - MARGIN),
                        grid.column_of(high + MARGIN),
                        key,
                        curve.crosses(row_top),
                        step,
                    );
                    row_top = row_bottom;
                }
            }
        }
    }

    fn fill_cells(&mut self) {
        let mut total = 0;
        let mut non_empty = 0;
        for end in self.cell_ends.iter_mut() {
            let count = *end;
            non_empty += usize::from(count > 0);
            *end = total;
            total += count;
        }
        self.keys_used = total;
        self.non_empty_cells = non_empty;
        if self.keys.len() < total {
            self.keys.resize(total, 0);
        }
        let cell_ends = self.cell_ends.as_mut_slice();
        let keys = &mut self.keys[..total];
        for span in &self.spans {
            let key = span.key;
            let cell = span.cell as usize;
            let count = span.count as usize;
            if count == 1 {
                let cursor = &mut cell_ends[cell];
                let pos = *cursor;
                *cursor = pos + 1;
                keys[pos] = key;
            } else {
                for cursor in &mut cell_ends[cell..cell + count] {
                    let pos = *cursor;
                    *cursor = pos + 1;
                    keys[pos] = key;
                }
            }
        }
    }

    fn merge_cells<const PRESORT: bool>(
        &mut self,
        grid: &Grid,
        even_odd: bool,
    ) -> (Vec<PathTile>, Vec<PathCurve>, usize, usize, usize) {
        let Binner {
            input,
            sorted_input,
            summaries,
            steps,
            cell_ends,
            keys,
            keys_used,
            non_empty_cells,
            runs,
            above,
            out_tiles,
            out_curves,
            retention,
            ..
        } = self;
        let active_curves: &[PathCurve] = if PRESORT { sorted_input } else { input };
        let keys = &mut keys[..*keys_used];
        // For small multi-cell paths (like UI icons), stage output in reusable scratch buffers
        // and copy out exact-sized Vecs so we never allocate over-sized buffers then shrink_to_fit.
        const SMALL_OUTPUT_KEYS: usize = 512;
        let stage_small = keys.len() <= SMALL_OUTPUT_KEYS;
        let mut owned_tiles = Vec::new();
        let mut owned_curves = Vec::new();
        let (tiles, curves): (&mut Vec<PathTile>, &mut Vec<PathCurve>) = if stage_small {
            out_tiles.clear();
            out_curves.clear();
            (out_tiles, out_curves)
        } else {
            let tile_capacity = (*non_empty_cells).clamp(1, grid.rows * grid.columns);
            owned_tiles.reserve_exact(tile_capacity);
            // Each listing is copied at most once.
            owned_curves.reserve_exact(keys.len());
            (&mut owned_tiles, &mut owned_curves)
        };
        // An inverted box marks tiles with no curves. Keep even that box
        // finite on wide grids without changing ordinary geometry keys.
        let empty = if grid.cell_size > MAX_F32_EXTENT {
            f32::MAX
        } else {
            f32::INFINITY
        };
        let mut peak_row_runs = 0;
        above.clear();
        let mut cell_start = 0;
        let mut row_top = grid.y(0);
        for row in 0..grid.rows {
            let row_bottom = grid.y(row + 1);
            runs.clear();
            let mut backdrop = 0;
            let row_base = row * grid.columns;
            for column in 0..grid.columns {
                let index = row_base + column;
                backdrop += steps[index];
                let cell_end = cell_ends[index];
                let list = (cell_start, cell_end);
                cell_start = cell_end;

                if list.0 == list.1 {
                    if !fills(backdrop, even_odd) {
                        continue;
                    }
                    let right = grid.x(column + 1);
                    if let Some(last) = runs.last_mut()
                        && last.end == column
                        && last.backdrop == backdrop
                        && last.list.0 == last.list.1
                    {
                        last.end = column + 1;
                        last.bottom_right.x = last.bottom_right.x.fast_max(right);
                        continue;
                    }
                    let left = grid.x(column);
                    runs.push(Run {
                        start: column,
                        end: column + 1,
                        backdrop,
                        list,
                        top_left: point(left, row_top),
                        bottom_right: point(right, row_bottom),
                        curves_min: point(empty, empty),
                        curves_max: point(-empty, -empty),
                        tile: 0,
                    });
                    continue;
                }

                if !PRESORT {
                    let slice = &mut keys[list.0..list.1];
                    if slice.len() <= 16 {
                        for i in 1..slice.len() {
                            let key = slice[i];
                            let mut j = i;
                            while j > 0 && slice[j - 1] > key {
                                slice[j] = slice[j - 1];
                                j -= 1;
                            }
                            slice[j] = key;
                        }
                    } else {
                        slice.sort_unstable();
                    }
                }
                let cell = Cell {
                    left: grid.x(column),
                    top: row_top,
                    right: grid.x(column + 1),
                    bottom: row_bottom,
                };
                let mut measure = Measure::new(cell, backdrop);
                for &key in &keys[list.0..list.1] {
                    measure.add_summary(&summaries[key as u32 as usize]);
                }
                let Some((top_left, bottom_right)) = measure.quad(even_odd) else {
                    continue;
                };
                let run = Run {
                    start: column,
                    end: column + 1,
                    backdrop,
                    list,
                    top_left,
                    bottom_right,
                    curves_min: measure.min,
                    curves_max: measure.max,
                    tile: 0,
                };
                match runs.last_mut() {
                    Some(last) if last.end == run.start && last.shades_like(&run, keys) => {
                        last.end = run.end;
                        extend_quad(&mut last.top_left, &mut last.bottom_right, &run);
                    }
                    _ => runs.push(run),
                }
            }

            // Both rows' runs are in column order.
            let mut above_runs = above.iter().peekable();
            for run in runs.iter_mut() {
                while above_runs
                    .next_if(|other| other.start < run.start)
                    .is_some()
                {}
                let matching = above_runs.next_if(|other| {
                    other.start == run.start && other.end == run.end && other.shades_like(run, keys)
                });
                run.tile = match matching {
                    Some(above_run) => {
                        if let Some(tile) = tiles.get_mut(above_run.tile) {
                            extend_quad(&mut tile.top_left, &mut tile.bottom_right, run);
                        }
                        above_run.tile
                    }
                    None => {
                        let curve_start = curves.len();
                        let list_slice = &keys[run.list.0..run.list.1];
                        let (curves_top_left, curves_bottom_right) = if list_slice.is_empty() {
                            (point(empty, empty), point(-empty, -empty))
                        } else {
                            curves.extend(
                                list_slice
                                    .iter()
                                    .map(|&key| active_curves[key as u32 as usize]),
                            );
                            (
                                point(run.curves_min.x - BOX_MARGIN, run.curves_min.y - BOX_MARGIN),
                                point(run.curves_max.x + BOX_MARGIN, run.curves_max.y + BOX_MARGIN),
                            )
                        };
                        tiles.push(PathTile {
                            paint: 0,
                            curve_start: curve_start as u32,
                            curve_count: (curves.len() - curve_start) as u32,
                            top_left: run.top_left,
                            bottom_right: run.bottom_right,
                            reference: point(grid.x(run.start), row_top),
                            backdrop: run.backdrop,
                            curves_top_left,
                            curves_bottom_right,
                        });
                        tiles.len() - 1
                    }
                };
            }
            peak_row_runs = peak_row_runs.max(runs.len());
            std::mem::swap(above, runs);
            row_top = row_bottom;
        }
        if grid.rows % 2 == 1 {
            std::mem::swap(&mut retention.above, &mut retention.runs);
        }
        let (tiles, curves, out_tiles_used, out_curves_used) = if stage_small {
            let result_tiles = Vec::from(tiles.as_slice());
            let result_curves = Vec::from(curves.as_slice());
            let tiles_used = tiles.len();
            let curves_used = curves.len();
            tiles.clear();
            curves.clear();
            (result_tiles, result_curves, tiles_used, curves_used)
        } else {
            shrink_excess(&mut owned_tiles);
            shrink_excess(&mut owned_curves);
            (owned_tiles, owned_curves, 0, 0)
        };
        (
            tiles,
            curves,
            peak_row_runs,
            out_tiles_used,
            out_curves_used,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn shrink_buffers(
        &mut self,
        input_used: usize,
        spans_used: usize,
        cell_ends_used: usize,
        steps_used: usize,
        keys_used: usize,
        row_runs_used: usize,
        out_tiles_used: usize,
        out_curves_used: usize,
    ) {
        let sorted_used = self.sorted_input.len();
        let summaries_used = self.summaries.len();
        self.input.clear();
        self.sorted_input.clear();
        self.summaries.clear();
        self.spans.clear();
        self.cell_ends.clear();
        self.steps.clear();
        self.runs.clear();
        self.above.clear();
        self.out_tiles.clear();
        self.out_curves.clear();
        shrink_vec(&mut self.input, &mut self.retention.input, input_used);
        shrink_vec(
            &mut self.sorted_input,
            &mut self.retention.sorted_input,
            sorted_used,
        );
        shrink_vec(
            &mut self.summaries,
            &mut self.retention.summaries,
            summaries_used,
        );
        shrink_vec(&mut self.spans, &mut self.retention.spans, spans_used);
        shrink_vec(
            &mut self.cell_ends,
            &mut self.retention.cell_ends,
            cell_ends_used,
        );
        shrink_vec(&mut self.steps, &mut self.retention.steps, steps_used);
        // Keep `keys` initialized across calls so `fill_cells` avoids re-zeroing it;
        // still shrink capacity after sustained low usage.
        if let Some(target) = self.retention.keys.shrink_target(
            keys_used,
            self.keys.capacity(),
            min_capacity_for::<u64>(),
        ) {
            self.keys.clear();
            self.keys.shrink_to(target);
        }
        shrink_vec(&mut self.runs, &mut self.retention.runs, row_runs_used);
        shrink_vec(&mut self.above, &mut self.retention.above, row_runs_used);
        shrink_vec(
            &mut self.out_tiles,
            &mut self.retention.out_tiles,
            out_tiles_used,
        );
        shrink_vec(
            &mut self.out_curves,
            &mut self.retention.out_curves,
            out_curves_used,
        );
    }
}

/// Maps finite floats to integers in the same order.
fn ordered_bits(x: f32) -> u32 {
    let bits = x.to_bits();
    if bits >> 31 == 1 {
        !bits
    } else {
        bits | 1 << 31
    }
}

/// Consecutive cells in a row, over columns `start..end`, that would be
/// shaded identically.
#[derive(Clone, Copy)]
struct Run {
    start: usize,
    end: usize,
    backdrop: i32,
    /// The cells' list, as a range of `keys`.
    list: (usize, usize),
    top_left: Point<f32>,
    bottom_right: Point<f32>,
    curves_min: Point<f32>,
    curves_max: Point<f32>,
    tile: usize,
}

impl Run {
    /// Whether the two have the same backdrop and list the same curves.
    #[inline(always)]
    fn shades_like(&self, other: &Run, keys: &[u64]) -> bool {
        let len = self.list.1 - self.list.0;
        if self.backdrop != other.backdrop || len != other.list.1 - other.list.0 {
            return false;
        }
        if len == 0 {
            return true;
        }
        let a = &keys[self.list.0..self.list.1];
        let b = &keys[other.list.0..other.list.1];
        if len <= 4 {
            return a.iter().zip(b).all(|(x, y)| x == y);
        }
        a == b
    }
}

/// Grows a quad to cover a run's quad.
fn extend_quad(top_left: &mut Point<f32>, bottom_right: &mut Point<f32>, run: &Run) {
    top_left.x = top_left.x.fast_min(run.top_left.x);
    top_left.y = top_left.y.fast_min(run.top_left.y);
    bottom_right.x = bottom_right.x.fast_max(run.bottom_right.x);
    bottom_right.y = bottom_right.y.fast_max(run.bottom_right.y);
}

struct Grid {
    cell_size: f32,
    left_f64: f64,
    top_f64: f64,
    cell_size_f64: f64,
    inv_cell_size: f64,
    columns: usize,
    rows: usize,
}

impl Grid {
    fn should_presort(&self, curves: usize, length: f64) -> bool {
        const MIN_AVERAGE_CELLS: usize = 4;
        // Первая ячейка учитывается без пересечения границы. Остальные
        // оцениваем по средней длине монотонной кривой в координатах сетки.
        self.rows * self.columns >= MIN_AVERAGE_CELLS
            // Сумма шагов в любой перестановке должна помещаться в i32.
            && i32::try_from(curves).is_ok()
            && length >= (MIN_AVERAGE_CELLS - 1) as f64 * self.cell_size_f64 * curves as f64
    }

    fn covering(min: Point<f32>, max: Point<f32>, curves: usize, length: f64) -> Option<Self> {
        let left = (min.x - MARGIN).floor();
        let top = (min.y - MARGIN).floor();
        let size = point(max.x + MARGIN - left, max.y + MARGIN - top);
        if !(size.x.is_finite() && size.y.is_finite()) {
            return None;
        }
        // Preserve f32 rounding at cost ties for ordinary paths.
        let cell_size = if size.x.fast_max(size.y) > MAX_F32_EXTENT {
            cell_size(curves as f64, length, size)
        } else {
            cell_size(curves as f32, length as f32, size)
        };
        if !cell_size.is_finite() {
            return None;
        }
        let cell_size_f64 = f64::from(cell_size);
        Some(Self {
            cell_size,
            left_f64: f64::from(left),
            top_f64: f64::from(top),
            cell_size_f64,
            inv_cell_size: 1.0 / cell_size_f64,
            columns: (size.x / cell_size) as usize + 1,
            rows: (size.y / cell_size) as usize + 1,
        })
    }

    #[inline(always)]
    fn column_of(&self, x: f32) -> usize {
        let column = (f64::from(x) - self.left_f64) * self.inv_cell_size;
        (column as usize).min(self.columns - 1)
    }

    #[inline(always)]
    fn row_of(&self, y: f32) -> usize {
        let row = (f64::from(y) - self.top_f64) * self.inv_cell_size;
        (row as usize).min(self.rows - 1)
    }

    // The offset can overflow f32 even when adding the origin brings
    // the edge back in range. The power-of-two step scales the index exactly.
    // The last cell can extend past f32::MAX even when the path fits.
    #[inline(always)]
    fn x(&self, column: usize) -> f32 {
        let offset = column as f64 * self.cell_size_f64;
        ((self.left_f64 + offset) as f32).fast_min(f32::MAX)
    }

    #[inline(always)]
    fn y(&self, row: usize) -> f32 {
        let offset = row as f64 * self.cell_size_f64;
        ((self.top_f64 + offset) as f32).fast_min(f32::MAX)
    }

    fn cell(&self, column: usize, row: usize) -> Cell {
        Cell {
            left: self.x(column),
            top: self.y(row),
            right: self.x(column + 1),
            bottom: self.y(row + 1),
        }
    }
}

#[derive(Clone, Copy)]
struct Cell {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Cell {
    fn top_left(self) -> Point<f32> {
        point(self.left, self.top)
    }
}

/// Accumulates the bounds and windings of a cell's curves, to trim its quad.
struct Measure {
    cell: Cell,
    backdrop: i32,
    min: Point<f32>,
    max: Point<f32>,
    /// Left of and above every curve, no correction applies, so the winding
    /// is the backdrop. Right of every curve, it is the backdrop plus the
    /// curves crossing the cell's top; below every curve, the backdrop
    /// corrected for the endpoints beside the cell's left edge.
    right_winding: i32,
    bottom_winding: i32,
}

impl Measure {
    fn new(cell: Cell, backdrop: i32) -> Self {
        Self {
            cell,
            backdrop,
            min: point(f32::INFINITY, f32::INFINITY),
            max: point(f32::NEG_INFINITY, f32::NEG_INFINITY),
            right_winding: backdrop,
            bottom_winding: backdrop,
        }
    }

    #[inline(always)]
    fn add_summary(&mut self, curve: &CurveSummary) {
        let cell = self.cell;
        let step = curve.step;
        let min_x = curve.p0_x.fast_min(curve.p1_x);
        let max_x = curve.p0_x.fast_max(curve.p1_x);
        self.min.x = self.min.x.fast_min(min_x);
        self.max.x = self.max.x.fast_max(max_x);
        self.min.y = self.min.y.fast_min(curve.p0_y);
        self.max.y = self.max.y.fast_max(curve.p1_y);
        let crosses_top = (curve.p0_y <= cell.top) & (cell.top < curve.p1_y);
        let p0_below_left = (curve.p0_x <= cell.left) & (curve.p0_y > cell.top);
        let p1_below_left = (curve.p1_x <= cell.left) & (curve.p1_y > cell.top);
        self.right_winding += if crosses_top { step } else { 0 };
        self.bottom_winding +=
            if p1_below_left { step } else { 0 } - if p0_below_left { step } else { 0 };
    }

    #[inline(always)]
    fn add_curve(&mut self, curve: &PathCurve) {
        self.add_summary(&CurveSummary::from_curve(curve));
    }

    /// The top-left and bottom-right corners of the quad to shade, if any:
    /// the cell, trimmed to within `MARGIN` of the curves on each side where
    /// the winding beyond them leaves pixels unfilled.
    #[inline(always)]
    fn quad(&self, even_odd: bool) -> Option<(Point<f32>, Point<f32>)> {
        let cell = self.cell;
        let clamp_x = |x: f32| x.fast_clamp(cell.left, cell.right);
        let clamp_y = |y: f32| y.fast_clamp(cell.top, cell.bottom);
        let unfilled = !fills(self.backdrop, even_odd);
        let left = if unfilled {
            clamp_x(self.min.x - MARGIN)
        } else {
            cell.left
        };
        let top = if unfilled {
            clamp_y(self.min.y - MARGIN)
        } else {
            cell.top
        };
        let right = if fills(self.right_winding, even_odd) {
            cell.right
        } else {
            clamp_x(self.max.x + MARGIN)
        };
        let bottom = if fills(self.bottom_winding, even_odd) {
            cell.bottom
        } else {
            clamp_y(self.max.y + MARGIN)
        };
        (left < right && top < bottom).then(|| (point(left, top), point(right, bottom)))
    }
}

impl PathCurve {
    fn scaled(&self, scale: f32) -> Self {
        let scale_point = |p: Point<f32>| point(p.x * scale, p.y * scale);
        Self {
            p0: scale_point(self.p0),
            p1: scale_point(self.p1),
            a: scale_point(self.a),
            b: scale_point(self.b),
            sign: self.sign,
            pad: 0,
        }
    }

    // The shader exits early on leftmost x. Break ties by input order.
    fn key(&self, index: usize) -> u64 {
        u64::from(ordered_bits(self.min_x())) << 32 | index as u64
    }

    fn min_x(&self) -> f32 {
        self.p0.x.fast_min(self.p1.x)
    }

    fn max_x(&self) -> f32 {
        self.p0.x.fast_max(self.p1.x)
    }

    fn step(&self) -> i32 {
        if self.sign < 0.0 { -1 } else { 1 }
    }

    /// Whether the curve crosses the horizontal line at `y`. It's half-open,
    /// so where two curves meet on the line, exactly one of them crosses it.
    fn crosses(&self, y: f32) -> bool {
        self.p0.y <= y && y < self.p1.y
    }

    /// Each endpoint with the step the shader corrects for it.
    #[cfg(test)]
    fn endpoints(&self) -> [(Point<f32>, i32); 2] {
        [(self.p0, self.step()), (self.p1, -self.step())]
    }

    fn x_at_y(&self, y: f32) -> f32 {
        if self.a.y == 0.0 {
            if self.b.y == 0.0 {
                return self.p0.x;
            }
            let t = ((y - self.p0.y) / self.b.y).fast_clamp(0.0, 1.0);
            return (self.a.x * t + self.b.x) * t + self.p0.x;
        }
        let t = monotone_quadratic_root(self.a.y, self.b.y, self.p0.y - y, 1.0);
        (self.a.x * t + self.b.x) * t + self.p0.x
    }
}

/// Solves a*t^2 + b*t + c = 0 for the root in [0, 1] on a monotone piece.
fn monotone_quadratic_root(a: f32, b: f32, c: f32, direction: f32) -> f32 {
    let discriminant = (b * b - 4.0 * a * c).fast_max(0.0);
    let denominator = b + direction * discriminant.sqrt();
    if denominator == 0.0 {
        return 0.0;
    }
    (-2.0 * c / denominator).fast_clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ContentMask, PaintedPath, Path, PathBuilder, Pixels, Scene, black, path::Outline, px, size,
    };
    use gpui_util::collections::FxHashMap;

    #[test]
    fn presorted_spans_match_locally_sorted_cells() {
        let mut outline = Outline::default();
        // Повторяющиеся X принадлежат кривым с разным наклоном, поэтому
        // перестановка кривых с равными X заметна в выходных списках.
        for (index, x) in [8.0, -6.0, 8.0, 2.0, -6.0, 5.0, -2.0, 2.0]
            .into_iter()
            .enumerate()
        {
            let end = x + 112.0 + index as f32;
            outline.move_to(point(x, -10.0));
            outline.curve_to(point(end, 102.0), point(x + 36.0, 54.0));
            outline.line_to(point(end + 3.0, 102.0));
            outline.curve_to(point(x + 3.0, -10.0), point(x + 39.0, 54.0));
            outline.close();
        }
        let curves = outline.into_curves().expect("допустимые кривые");
        let mut local = Binner::default();
        let (min, max, length) = local.scale(&curves, 1.0);
        let grid = Grid::covering(min, max, curves.len(), length).expect("сетка для контура");
        assert!(grid.rows > 1 && grid.columns > 1);
        assert!(grid.should_presort(curves.len(), length));

        // bin очищает рабочие буферы. Проверяем порядок до их очистки.
        let span_count = local.list_curves::<true>(&grid);
        assert!(span_count > 1);
        assert!(
            local
                .spans
                .windows(2)
                .all(|pair| pair[0].key <= pair[1].key)
        );
        assert_eq!(local.list_curves::<false>(&grid), span_count);
        assert!(local.spans.windows(2).any(|pair| pair[0].key > pair[1].key));

        for even_odd in [false, true] {
            let actual = bin(&curves, even_odd, 1.0);
            let (tiles, curves, _, _, _) = local.merge_cells::<false>(&grid, even_odd);
            assert!(!tiles.is_empty() && !curves.is_empty());
            assert_eq!(actual.tiles(), tiles.as_slice());
            assert_eq!(actual.curves(), curves.as_slice());
        }
    }

    #[test]
    fn single_cell_lists_all_curves_in_shader_order() {
        let path = square(-5., 1., 5., 11.);
        let tiles = path.bin(1.);
        let mut expected = path.data.curves.to_vec();
        expected.sort_by(|a, b| a.min_x().total_cmp(&b.min_x()));
        assert_eq!(tiles.tiles().len(), 1);
        assert_eq!(tiles.tiles.capacity(), 1);
        assert_eq!(tiles.tiles()[0].backdrop, 0);
        assert_eq!(tiles.curves(), expected);
    }

    /// A rectangle spanning many cells is four edge strips, four corners and
    /// one interior, however many cells it covers.
    #[test]
    fn rectangle_is_nine_tiles() {
        let path = square(100., 40., 900., 600.);
        assert_eq!(path.bin(1.25).tiles().len(), 9);
    }

    /// A path far larger than the window is binned coarsely, and painting it
    /// keeps only the tiles its clip shows.
    #[test]
    fn huge_path_paints_only_visible_tiles() {
        let path = square(-20000., -20000., 20000., 20000.);
        let tile_count = path.bin(1.5).tiles().len();
        assert!(tile_count < 10_000, "{tile_count} tiles");

        let mask = Bounds {
            origin: point(px(300.), px(200.)),
            size: size(px(120.), px(90.)),
        };
        let mut scene = Scene::default();
        scene.insert_primitive(PaintedPath::new(
            path,
            1.5,
            ContentMask { bounds: mask },
            black().into(),
        ));
        scene.finish();
        let painted: usize = scene.paths.iter().map(PaintedPath::tile_count).sum();
        assert!(painted > 0 && painted < 20, "{painted} tiles");
    }

    /// A chart much wider than its clip uploads only the curves of the tiles
    /// that are left, and those tiles still find their own curves.
    #[test]
    fn clipped_path_keeps_only_visible_curves() {
        let points: Vec<Point<Pixels>> = (0..4000)
            .map(|i| point(px(i as f32 * 10.), px(if i % 2 == 0 { 0. } else { 100. })))
            .collect();
        let mut builder = PathBuilder::fill();
        builder.add_polygon(&points, true);
        let path = builder.build().unwrap();

        let all = path.bin(1.);
        let mut visible = path.bin(1.);
        let full_key = visible.geometry_key();
        assert_eq!(visible, all);
        visible.retain_visible(Bounds {
            origin: point(ScaledPixels(1000.), ScaledPixels(0.)),
            size: size(ScaledPixels(400.), ScaledPixels(100.)),
        });
        assert_ne!(visible.geometry_key(), full_key);
        assert!(!visible.tiles().is_empty());
        for tile in visible.tiles() {
            let original = all
                .tiles()
                .iter()
                .find(|original| original.reference == tile.reference)
                .unwrap();
            let list = |tiles: &PathTiles, tile: &PathTile| {
                let start = tile.curve_start as usize;
                tiles.curves()[start..start + tile.curve_count as usize].to_vec()
            };
            assert_eq!(list(&visible, tile), list(&all, original));
        }
        let listed: u32 = visible.tiles().iter().map(|tile| tile.curve_count).sum();
        assert_eq!(
            visible.curves().len(),
            listed as usize,
            "of {} curves in the whole path",
            all.curves().len()
        );
    }

    #[test]
    fn large_finite_path_keeps_finite_tiles() {
        let mut builder = PathBuilder::fill();
        builder.add_polygon(
            &[
                point(px(0.0), px(0.51)),
                point(px(2.0e38), px(0.51)),
                point(px(2.0e38), px(0.52)),
            ],
            true,
        );
        let check = |tiles: &PathTiles| {
            assert!(!tiles.tiles().is_empty());
            for tile in tiles.tiles() {
                for p in [
                    tile.top_left,
                    tile.bottom_right,
                    tile.reference,
                    tile.curves_top_left,
                    tile.curves_bottom_right,
                ] {
                    assert!(p.x.is_finite() && p.y.is_finite());
                }
            }
            for curve in tiles.curves() {
                for p in [curve.p0, curve.p1, curve.a, curve.b] {
                    assert!(p.x.is_finite() && p.y.is_finite());
                }
                assert!(curve.sign.is_finite());
            }
        };
        let triangle = builder.build().unwrap().bin(1.0);
        check(&triangle);
        assert_eq!((triangle.tiles().len(), triangle.curves().len()), (2, 5));

        let rectangles = [
            square(-1.69e38, -1.69e38, 1.69e38, 1.69e38),
            square(-1.69e38, -1.0e38, 1.69e38, 1.0e38),
            square(0.0, 0.0, 3.38e38, 3.38e38),
            square(0.0, -1.0e38, 3.38e38, 1.0e38),
            square(-1.0e38, 0.0, 1.0e38, 3.38e38),
        ]
        .map(|path| path.bin(1.0));
        assert_eq!(
            rectangles
                .each_ref()
                .map(|b| (b.tiles().len(), b.curves().len())),
            [(9, 12); 5]
        );
        for (tiles, backdrop) in rectangles.iter().zip([-1, -1, 0, 0, 0]) {
            check(tiles);
            assert!(tiles.tiles().iter().any(|tile| {
                tile.top_left.x <= 5.0
                    && tile.top_left.y <= 5.0
                    && tile.bottom_right.x > 5.0
                    && tile.bottom_right.y > 5.0
                    && tile.backdrop == backdrop
            }));
            assert!(
                tiles
                    .tiles()
                    .iter()
                    .any(|tile| tile.curve_count == 0 && tile.backdrop == -1)
            );
        }

        for (min, max) in [
            (point(-f32::MAX, 0.0), point(f32::MAX, 1.0)),
            (point(0.0, -f32::MAX), point(1.0, f32::MAX)),
        ] {
            let grid = Grid::covering(point(0.0, 0.0), max, 3, 3.4e38).unwrap();
            assert!(grid.x(grid.columns).is_finite() && grid.y(grid.rows).is_finite());
            assert!(Grid::covering(min, max, 3, 3.4e38).is_none());
        }
    }

    /// A path whose size overflows, at some scale or at any, is skipped.
    #[test]
    fn overflowing_paths_are_skipped() {
        let radius = f32::MAX / 4.0;
        let path = square(-radius, -radius, radius, radius);
        assert!(!path.bin(1.0).tiles().is_empty());
        assert!(path.bin(4.0).tiles().is_empty());
        let radius = f32::MAX * 0.75;
        let path = square(-radius, -radius, radius, radius);
        assert!(path.bin(1.0).tiles().is_empty());
    }

    /// A non-finite point fails the whole path. Dropping only its segments
    /// would leave its contour open.
    #[test]
    fn non_finite_point_fails_path() {
        // Built directly, since lyon asserts its points are finite in debug
        // builds.
        let mut outline = Outline::default();
        outline.move_to(point(0., 0.));
        outline.line_to(point(10., 0.));
        outline.line_to(point(10., 10.));
        outline.move_to(point(20., 0.));
        outline.line_to(point(f32::NAN, 5.));
        outline.line_to(point(30., 10.));
        assert!(outline.into_curves().is_err());
    }

    #[test]
    fn distant_contour_keeps_partial_pixels_across_grid_edges() {
        let far = -33_554_368.0;
        let mut builder = PathBuilder::fill();
        for (lo, hi) in [(far, far + 8.), (63.75, 72.)] {
            builder.add_polygon(
                &[
                    point(px(lo), px(lo)),
                    point(px(hi), px(lo)),
                    point(px(hi), px(hi)),
                    point(px(lo), px(hi)),
                ],
                true,
            );
        }

        let tiles = builder.build().unwrap().bin(1.);
        for (x, y) in [(63.5, 65.5), (65.5, 63.5)] {
            assert!(
                tiles.tiles().iter().any(|tile| {
                    tile.top_left.x <= x
                        && tile.top_left.y <= y
                        && tile.bottom_right.x > x
                        && tile.bottom_right.y > y
                }),
                "missing partial pixel at ({x}, {y})"
            );
        }
    }

    /// The shader's backdrop corrections need curves that meet to share
    /// bit-identical endpoints. A break shows up as streaks, not as a
    /// failure, so check it directly.
    #[test]
    fn endpoints_balance() {
        let mut curved_fill = PathBuilder::fill();
        curved_fill.move_to(point(px(450.3), px(280.7)));
        curved_fill.curve_to(point(px(530.3), px(230.7)), point(px(450.3), px(230.7)));
        curved_fill.arc_to(
            point(px(30.), px(30.)),
            px(0.),
            false,
            false,
            point(px(590.3), px(230.7)),
        );
        curved_fill.close();

        let mut stroke = PathBuilder::stroke(px(2.));
        stroke.move_to(point(px(80.3), px(500.7)));
        stroke.cubic_bezier_to(
            point(px(900.), px(250.)),
            point(px(300.), px(50.)),
            point(px(700.), px(800.)),
        );

        let mut dashed = PathBuilder::stroke(px(3.)).dash_array(&[px(9.), px(4.)]);
        dashed.move_to(point(px(50.3), px(10.7)));
        dashed.arc_to(
            point(px(40.), px(40.)),
            px(0.),
            false,
            true,
            point(px(90.3), px(50.7)),
        );

        for (name, builder) in [
            ("curved fill", curved_fill),
            ("stroke", stroke),
            ("dashed stroke", dashed),
        ] {
            let (curves, _) = builder.outline().unwrap();
            let mut balance = FxHashMap::<(u32, u32), i32>::default();
            for curve in &curves {
                for (endpoint, step) in curve.endpoints() {
                    *balance
                        .entry((endpoint.x.to_bits(), endpoint.y.to_bits()))
                        .or_default() += step;
                }
            }
            assert!(!balance.is_empty(), "{name} produced no curves");
            for ((x, y), sum) in balance {
                assert_eq!(
                    sum,
                    0,
                    "{name}: endpoints at ({}, {}) do not balance",
                    f32::from_bits(x),
                    f32::from_bits(y),
                );
            }
        }
    }

    fn square(left: f32, top: f32, right: f32, bottom: f32) -> Path {
        let mut builder = PathBuilder::fill();
        let corners = [(left, top), (right, top), (right, bottom), (left, bottom)];
        let points: Vec<Point<Pixels>> =
            corners.iter().map(|&(x, y)| point(px(x), px(y))).collect();
        builder.add_polygon(&points, true);
        builder.build().unwrap()
    }

    #[test]
    fn binner_scratch_buffers_shrink_after_sustained_low_usage() {
        BINNER.with_borrow_mut(|binner| *binner = Binner::default());

        let mut complex = PathBuilder::fill();
        let segments = 3_000;
        let radius = 400.0;
        let center = 500.0;
        let mut points = Vec::with_capacity(segments);
        for index in 0..segments {
            let angle = std::f32::consts::TAU * (index as f32) / (segments as f32);
            let wobble = if index % 2 == 0 { 1.0 } else { 0.4 };
            points.push(point(
                px(center + radius * wobble * angle.cos()),
                px(center + radius * wobble * angle.sin()),
            ));
        }
        complex.add_polygon(&points, true);
        let complex = complex.build().unwrap();
        let _ = bin(&complex.data.curves, false, 1.0);

        let (peak_input, peak_spans, peak_keys) = BINNER.with_borrow(|binner| {
            (
                binner.input.capacity(),
                binner.spans.capacity(),
                binner.keys.capacity(),
            )
        });
        assert!(
            peak_input * size_of::<PathCurve>() > 16 * 1024,
            "expected input bytes > 16 KiB, got {}",
            peak_input * size_of::<PathCurve>()
        );
        assert!(
            peak_spans * size_of::<Span>() > 16 * 1024,
            "expected spans bytes > 16 KiB, got {}",
            peak_spans * size_of::<Span>()
        );
        assert!(
            peak_keys * size_of::<u64>() > 16 * 1024,
            "expected keys bytes > 16 KiB, got {}",
            peak_keys * size_of::<u64>()
        );

        let tiny = square(0.0, 0.0, 8.0, 8.0);
        // First 63 simple bins must retain peak capacity.
        for _ in 0..63 {
            let _ = bin(&tiny.data.curves, false, 1.0);
        }
        assert_eq!(
            BINNER.with_borrow(|binner| binner.input.capacity()),
            peak_input
        );
        assert_eq!(
            BINNER.with_borrow(|binner| binner.spans.capacity()),
            peak_spans
        );
        assert_eq!(
            BINNER.with_borrow(|binner| binner.keys.capacity()),
            peak_keys
        );

        // The 64th simple bin crosses the hysteresis window and shrinks oversized scratch buffers.
        let _ = bin(&tiny.data.curves, false, 1.0);
        let (shrunk_input, shrunk_spans, shrunk_keys) = BINNER.with_borrow(|binner| {
            (
                binner.input.capacity(),
                binner.spans.capacity(),
                binner.keys.capacity(),
            )
        });
        assert!(
            shrunk_input < peak_input / 4,
            "expected input capacity < {}, got {shrunk_input}",
            peak_input / 4
        );
        assert!(
            shrunk_spans < peak_spans / 4,
            "expected spans capacity < {}, got {shrunk_spans}",
            peak_spans / 4
        );
        assert!(
            shrunk_keys < peak_keys / 4,
            "expected keys capacity < {}, got {shrunk_keys}",
            peak_keys / 4
        );
    }

    #[test]
    fn binner_runs_buffer_shrinks_across_odd_row_swaps() {
        BINNER.with_borrow_mut(|binner| {
            *binner = Binner::default();
            binner.runs.reserve(1024);
        });
        let (peak_runs, initial_above) =
            BINNER.with_borrow(|binner| (binner.runs.capacity(), binner.above.capacity()));
        assert!(
            peak_runs * size_of::<Run>() > 16 * 1024,
            "expected runs bytes > 16 KiB, got {}",
            peak_runs * size_of::<Run>()
        );
        assert_eq!(initial_above, 0);

        let tiny = square(0.0, 0.0, 8.0, 8.0);
        for _ in 0..63 {
            let _ = bin(&tiny.data.curves, false, 1.0);
        }
        let retained_runs =
            BINNER.with_borrow(|binner| binner.runs.capacity().max(binner.above.capacity()));
        assert_eq!(retained_runs, peak_runs);

        let _ = bin(&tiny.data.curves, false, 1.0);
        let shrunk_runs =
            BINNER.with_borrow(|binner| binner.runs.capacity().max(binner.above.capacity()));
        assert!(
            shrunk_runs < peak_runs / 4,
            "expected runs capacity < {}, got {shrunk_runs}",
            peak_runs / 4
        );
    }

    #[test]
    fn merged_path_tiles_release_excess_capacity() {
        let rect = square(100.0, 40.0, 900.0, 600.0);
        let tiles = rect.bin(1.25);
        assert_eq!(tiles.tiles.len(), 9);
        assert_eq!(tiles.tiles.capacity(), tiles.tiles.len());
        assert_eq!(tiles.curves.capacity(), tiles.curves.len());
    }

    #[test]
    fn retain_visible_releases_excess_capacity_when_clipped() {
        let points: Vec<Point<Pixels>> = (0..4000)
            .map(|i| point(px(i as f32 * 10.), px(if i % 2 == 0 { 0. } else { 100. })))
            .collect();
        let mut builder = PathBuilder::fill();
        builder.add_polygon(&points, true);
        let chart = builder.build().unwrap();

        let mut partial = chart.bin(1.0);
        partial.retain_visible(Bounds {
            origin: point(ScaledPixels(1000.), ScaledPixels(0.)),
            size: size(ScaledPixels(400.), ScaledPixels(100.)),
        });
        assert!(!partial.tiles.is_empty());
        assert!(!partial.curves.is_empty());
        assert_eq!(partial.tiles.capacity(), partial.tiles.len());
        assert_eq!(partial.curves.capacity(), partial.curves.len());

        let mut offscreen = chart.bin(1.0);
        offscreen.retain_visible(Bounds {
            origin: point(ScaledPixels(99_000.), ScaledPixels(99_000.)),
            size: size(ScaledPixels(100.), ScaledPixels(100.)),
        });
        assert!(offscreen.tiles.is_empty());
        assert!(offscreen.curves.is_empty());
        assert_eq!(offscreen.tiles.capacity(), 0);
        assert_eq!(offscreen.curves.capacity(), 0);

        let rect = square(100.0, 40.0, 900.0, 600.0);
        let mut interior = rect.bin(1.25);
        interior.retain_visible(Bounds {
            origin: point(ScaledPixels(350.), ScaledPixels(250.)),
            size: size(ScaledPixels(100.), ScaledPixels(100.)),
        });
        assert_eq!(interior.tiles.len(), 1);
        assert!(interior.curves.is_empty());
        assert_eq!(interior.tiles.capacity(), 1);
        assert_eq!(interior.curves.capacity(), 0);
    }

    /// Reference scalar binner matching the pre-optimization algorithm for parity tests.
    fn reference_bin(curves: &[PathCurve], even_odd: bool, scale: f32) -> PathTiles {
        if curves.is_empty() {
            return PathTiles::default();
        }
        let mut input = Vec::with_capacity(curves.len());
        let mut min = point(f32::INFINITY, f32::INFINITY);
        let mut max = point(f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut length = 0.0f32;
        let mut wide_length = 0.0f64;
        for curve in curves {
            let curve = curve.scaled(scale);
            min.x = min.x.fast_min(curve.min_x());
            max.x = max.x.fast_max(curve.max_x());
            min.y = min.y.fast_min(curve.p0.y);
            max.y = max.y.fast_max(curve.p1.y);
            let width = curve.max_x() - curve.min_x();
            if width > MAX_F32_EXTENT || curve.p1.y - curve.p0.y > MAX_F32_EXTENT {
                wide_length += f64::from(width) + (f64::from(curve.p1.y) - f64::from(curve.p0.y));
            } else {
                length += width + curve.p1.y - curve.p0.y;
            }
            input.push(curve);
        }
        let length = f64::from(length) + wide_length;
        let Some(grid) = Grid::covering(min, max, curves.len(), length) else {
            return PathTiles::default();
        };
        let cells = grid.rows * grid.columns;
        let mut cell_lists: Vec<Vec<u64>> = vec![Vec::new(); cells];
        let mut steps = vec![0i32; cells];
        if cells == 1 {
            for (index, curve) in input.iter().enumerate() {
                cell_lists[0].push(curve.key(index));
            }
        } else {
            for (index, curve) in input.iter().enumerate() {
                let key = curve.key(index);
                let first_row = (((f64::from(curve.p0.y - MARGIN) - grid.top_f64)
                    / grid.cell_size_f64) as usize)
                    .min(grid.rows - 1);
                let last_row = (((f64::from(curve.p1.y + MARGIN) - grid.top_f64)
                    / grid.cell_size_f64) as usize)
                    .min(grid.rows - 1);
                for row in first_row..=last_row {
                    let row_top = grid.y(row);
                    let row_bottom = grid.y(row + 1);
                    let top = (row_top - MARGIN).fast_max(curve.p0.y);
                    let bottom = (row_bottom + MARGIN).fast_min(curve.p1.y);
                    let x_top = if top <= curve.p0.y {
                        curve.p0.x
                    } else {
                        curve.x_at_y(top)
                    };
                    let x_bottom = if bottom >= curve.p1.y {
                        curve.p1.x
                    } else {
                        curve.x_at_y(bottom)
                    };
                    let low = x_top.fast_min(x_bottom).fast_max(curve.min_x());
                    let high = x_top.fast_max(x_bottom).fast_min(curve.max_x());
                    let first = (((f64::from(low - MARGIN) - grid.left_f64) / grid.cell_size_f64)
                        as usize)
                        .min(grid.columns - 1);
                    let last = (((f64::from(high + MARGIN) - grid.left_f64) / grid.cell_size_f64)
                        as usize)
                        .min(grid.columns - 1);
                    let cell = row * grid.columns + first;
                    let count = last + 1 - first;
                    for list in &mut cell_lists[cell..cell + count] {
                        list.push(key);
                    }
                    if curve.crosses(row_top) && last + 1 < grid.columns {
                        steps[cell + count] += curve.step();
                    }
                }
            }
        }
        let empty = if grid.cell_size > MAX_F32_EXTENT {
            f32::MAX
        } else {
            f32::INFINITY
        };
        let mut tiles: Vec<PathTile> = Vec::new();
        let mut out_curves: Vec<PathCurve> = Vec::new();
        let mut above: Vec<(usize, usize, i32, Vec<u64>, Point<f32>, Point<f32>, usize)> =
            Vec::new();
        for row in 0..grid.rows {
            let mut runs: Vec<(usize, usize, i32, Vec<u64>, Point<f32>, Point<f32>, usize)> =
                Vec::new();
            let mut backdrop = 0;
            for column in 0..grid.columns {
                let index = row * grid.columns + column;
                backdrop += steps[index];
                let mut list = std::mem::take(&mut cell_lists[index]);
                list.sort_unstable();
                let cell = grid.cell(column, row);
                let (top_left, bottom_right) = if list.is_empty() {
                    if !fills(backdrop, even_odd) {
                        continue;
                    }
                    (cell.top_left(), point(cell.right, cell.bottom))
                } else {
                    let mut min_c = point(f32::INFINITY, f32::INFINITY);
                    let mut max_c = point(f32::NEG_INFINITY, f32::NEG_INFINITY);
                    let mut right_w = backdrop;
                    let mut bottom_w = backdrop;
                    for &key in &list {
                        let c = &input[key as u32 as usize];
                        min_c.x = min_c.x.fast_min(c.min_x());
                        max_c.x = max_c.x.fast_max(c.max_x());
                        min_c.y = min_c.y.fast_min(c.p0.y);
                        max_c.y = max_c.y.fast_max(c.p1.y);
                        if c.crosses(cell.top) {
                            right_w += c.step();
                        }
                        if c.p0.x <= cell.left && c.p0.y > cell.top {
                            bottom_w -= c.step();
                        }
                        if c.p1.x <= cell.left && c.p1.y > cell.top {
                            bottom_w += c.step();
                        }
                    }
                    let clamp_x = |x: f32| x.fast_clamp(cell.left, cell.right);
                    let clamp_y = |y: f32| y.fast_clamp(cell.top, cell.bottom);
                    let unfilled = !fills(backdrop, even_odd);
                    let left = if unfilled {
                        clamp_x(min_c.x - MARGIN)
                    } else {
                        cell.left
                    };
                    let top = if unfilled {
                        clamp_y(min_c.y - MARGIN)
                    } else {
                        cell.top
                    };
                    let right = if fills(right_w, even_odd) {
                        cell.right
                    } else {
                        clamp_x(max_c.x + MARGIN)
                    };
                    let bottom = if fills(bottom_w, even_odd) {
                        cell.bottom
                    } else {
                        clamp_y(max_c.y + MARGIN)
                    };
                    if !(left < right && top < bottom) {
                        continue;
                    }
                    (point(left, top), point(right, bottom))
                };
                if let Some(last) = runs.last_mut()
                    && last.1 == column
                    && last.2 == backdrop
                    && last.3 == list
                {
                    last.1 = column + 1;
                    last.4.x = last.4.x.fast_min(top_left.x);
                    last.4.y = last.4.y.fast_min(top_left.y);
                    last.5.x = last.5.x.fast_max(bottom_right.x);
                    last.5.y = last.5.y.fast_max(bottom_right.y);
                } else {
                    runs.push((
                        column,
                        column + 1,
                        backdrop,
                        list,
                        top_left,
                        bottom_right,
                        0,
                    ));
                }
            }
            let mut above_iter = above.iter().peekable();
            for run in &mut runs {
                while above_iter.next_if(|o| o.0 < run.0).is_some() {}
                let matching = above_iter
                    .next_if(|o| o.0 == run.0 && o.1 == run.1 && o.2 == run.2 && o.3 == run.3);
                run.6 = match matching {
                    Some(above_run) => {
                        let tile = &mut tiles[above_run.6];
                        tile.top_left.x = tile.top_left.x.fast_min(run.4.x);
                        tile.top_left.y = tile.top_left.y.fast_min(run.4.y);
                        tile.bottom_right.x = tile.bottom_right.x.fast_max(run.5.x);
                        tile.bottom_right.y = tile.bottom_right.y.fast_max(run.5.y);
                        above_run.6
                    }
                    None => {
                        let curve_start = out_curves.len();
                        let (mut cmin, mut cmax) = (point(empty, empty), point(-empty, -empty));
                        for &key in &run.3 {
                            let c = input[key as u32 as usize];
                            out_curves.push(c);
                            cmin.x = cmin.x.fast_min(c.min_x() - BOX_MARGIN);
                            cmin.y = cmin.y.fast_min(c.p0.y - BOX_MARGIN);
                            cmax.x = cmax.x.fast_max(c.max_x() + BOX_MARGIN);
                            cmax.y = cmax.y.fast_max(c.p1.y + BOX_MARGIN);
                        }
                        tiles.push(PathTile {
                            paint: 0,
                            curve_start: curve_start as u32,
                            curve_count: (out_curves.len() - curve_start) as u32,
                            top_left: run.4,
                            bottom_right: run.5,
                            reference: point(grid.x(run.0), grid.y(row)),
                            backdrop: run.2,
                            curves_top_left: cmin,
                            curves_bottom_right: cmax,
                        });
                        tiles.len() - 1
                    }
                };
            }
            above = runs;
        }
        let device = |p: Point<f32>| point(ScaledPixels(p.x), ScaledPixels(p.y));
        PathTiles {
            bounds: Bounds::from_corners(device(min), device(max)),
            tiles,
            curves: out_curves,
            geometry_key: OnceLock::new(),
            no_nan: AtomicU8::new(0),
        }
    }

    #[test]
    fn optimized_binner_matches_reference_across_shapes_and_scales() {
        let mut paths: Vec<(&str, Path)> = Vec::new();

        // Single-cell small polygon (<= 16 curves) and larger single-cell polygon (> 16 curves).
        paths.push(("single-cell-square", square(1.0, 2.0, 10.0, 11.0)));
        let mut dense_tiny = PathBuilder::fill();
        let tiny_ring: Vec<_> = (0..24)
            .map(|i| {
                let a = std::f32::consts::TAU * i as f32 / 24.0;
                point(px(6.0 + 4.0 * a.cos()), px(6.0 + 4.0 * a.sin()))
            })
            .collect();
        dense_tiny.add_polygon(&tiny_ring, true);
        paths.push(("single-cell-24gon", dense_tiny.build().unwrap()));

        // Small multi-cell star (hits small-path staging at 2x).
        let mut star = PathBuilder::fill();
        star.move_to(point(px(10.), px(2.)));
        for (x, y) in [
            (12., 8.),
            (18., 8.),
            (13., 12.),
            (15., 18.),
            (10., 14.),
            (5., 18.),
            (7., 12.),
            (2., 8.),
            (8., 8.),
        ] {
            star.line_to(point(px(x), px(y)));
        }
        star.close();
        paths.push(("star", star.build().unwrap()));

        // Presorted diagonal ribbons (long multi-row straight lines).
        let mut diagonals = PathBuilder::fill();
        for index in 0..48 {
            let x = (index as f32) * 3.5 - 20.0;
            let end_x = x + 120.0 + ((index * 7) % 17) as f32 * 0.5;
            diagonals.add_polygon(
                &[
                    point(px(x), px(-6.)),
                    point(px(end_x), px(108.)),
                    point(px(end_x + 2.), px(108.)),
                    point(px(x + 2.), px(-6.)),
                ],
                true,
            );
        }
        paths.push(("diagonals", diagonals.build().unwrap()));

        // Sparse islands + big enclosing frame (empty unfilled cells AND empty filled interior runs).
        let mut sparse_with_frame = PathBuilder::fill();
        sparse_with_frame.add_polygon(
            &[
                point(px(-20.), px(-20.)),
                point(px(420.), px(-20.)),
                point(px(420.), px(260.)),
                point(px(-20.), px(260.)),
            ],
            true,
        );
        for slot in 0..24 {
            let x = (slot % 6) as f32 * 64.0 + 8.0;
            let y = (slot / 6) as f32 * 56.0 + 8.0;
            sparse_with_frame.add_polygon(
                &[
                    point(px(x), px(y)),
                    point(px(x + 7.), px(y + 1.)),
                    point(px(x + 6.), px(y + 6.)),
                    point(px(x - 1.), px(y + 5.)),
                ],
                true,
            );
        }
        paths.push(("sparse-with-frame", sparse_with_frame.build().unwrap()));

        // Curved + cubic + arc path spanning many cells with holes.
        let mut curved = PathBuilder::fill();
        curved.move_to(point(px(10.), px(10.)));
        curved.curve_to(point(px(180.), px(40.)), point(px(90.), px(-30.)));
        curved.cubic_bezier_to(
            point(px(210.), px(190.)),
            point(px(240.), px(90.)),
            point(px(120.), px(150.)),
        );
        curved.arc_to(
            point(px(60.), px(40.)),
            px(25.),
            false,
            true,
            point(px(20.), px(140.)),
        );
        curved.close();
        curved.add_polygon(
            &[
                point(px(60.), px(60.)),
                point(px(130.), px(60.)),
                point(px(130.), px(120.)),
                point(px(60.), px(120.)),
            ],
            true,
        );
        paths.push(("curved-with-hole", curved.build().unwrap()));

        // Seeded randomized contours (straight + quadratic + horizontal/vertical degeneracies).
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_f32 = |lo: f32, hi: f32| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let unit = ((seed >> 40) as f32) / ((1u32 << 24) as f32);
            lo + (hi - lo) * unit
        };
        let mut random_paths = Vec::new();
        for case in 0..32 {
            let mut b = PathBuilder::fill();
            let contours = 1 + (case % 5);
            let span = match case % 4 {
                0 => 14.0,
                1 => 48.0,
                2 => 220.0,
                _ => 600.0,
            };
            for _ in 0..contours {
                let cx = next_f32(-span, span);
                let cy = next_f32(-span, span);
                let r = next_f32(3.0, span * 0.45);
                let verts = 3 + (case % 6);
                b.move_to(point(px(cx + r), px(cy)));
                for v in 1..verts {
                    let a = std::f32::consts::TAU * v as f32 / verts as f32;
                    let to = point(px(cx + r * a.cos()), px(cy + r * a.sin()));
                    if (case + v) % 3 == 0 {
                        let ctrl = point(
                            px(cx + r * 1.2 * (a - 0.3).cos()),
                            px(cy + r * 1.2 * (a - 0.3).sin()),
                        );
                        b.curve_to(to, ctrl);
                    } else {
                        b.line_to(to);
                    }
                }
                b.close();
            }
            random_paths.push(b.build().unwrap());
        }

        for scale in [0.5f32, 1.0, 1.25, 2.0, 3.0] {
            for even_odd in [false, true] {
                for (name, path) in &paths {
                    let actual = bin(&path.data.curves, even_odd, scale);
                    let expected = reference_bin(&path.data.curves, even_odd, scale);
                    assert_eq!(actual, expected, "{name} scale={scale} even_odd={even_odd}");
                }
                for (idx, path) in random_paths.iter().enumerate() {
                    let actual = bin(&path.data.curves, even_odd, scale);
                    let expected = reference_bin(&path.data.curves, even_odd, scale);
                    assert_eq!(
                        actual, expected,
                        "random[{idx}] scale={scale} even_odd={even_odd}"
                    );
                }
            }
        }
    }

    #[test]
    fn path_tiles_eq_handles_ptr_eq_nan_and_signed_zero() {
        let normal = bin(&square(1.0, 2.0, 10.0, 11.0).data.curves, false, 1.0);
        assert_eq!(normal, normal);
        assert_eq!(normal.no_nan.load(Ordering::Relaxed), 1);
        assert_eq!(normal, normal);

        let mut neg_zero = bin(&square(0.0, 0.0, 10.0, 10.0).data.curves, false, 1.0);
        let pos_zero = bin(&square(0.0, 0.0, 10.0, 10.0).data.curves, false, 1.0);
        neg_zero.bounds.origin.x = ScaledPixels(-0.0);
        assert_eq!(neg_zero, pos_zero);

        let mut nan_bounds = bin(&square(1.0, 2.0, 10.0, 11.0).data.curves, false, 1.0);
        nan_bounds.bounds.origin.x = ScaledPixels(f32::NAN);
        assert_ne!(nan_bounds, nan_bounds);
        assert_eq!(nan_bounds.no_nan.load(Ordering::Relaxed), 2);

        let mut nan_curve = bin(&square(1.0, 2.0, 10.0, 11.0).data.curves, false, 1.0);
        nan_curve.curves[0].sign = f32::NAN;
        assert_ne!(nan_curve, nan_curve);
        assert_eq!(nan_curve.no_nan.load(Ordering::Relaxed), 2);
    }
}
