use std::sync::OnceLock;

use anyhow::Result;
use gpui::{Bounds, DevicePixels};
use windows::{
    Win32::Graphics::{
        Direct2D::{Common::D2D_RECT_F, ID2D1DeviceContext7, ID2D1Factory},
        DirectWrite::{
            DWRITE_FONT_METRICS1, DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE, DWRITE_GLYPH_METRICS,
            DWRITE_GLYPH_RUN, DWRITE_MATRIX, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PAINT_ELEMENT,
            DWRITE_PAINT_FEATURE_LEVEL, DWRITE_PAINT_FEATURE_LEVEL_COLR_V1,
            DWRITE_PAINT_TYPE_COLOR_GLYPH, DWRITE_PAINT_TYPE_COMPOSITE, DWRITE_PAINT_TYPE_GLYPH,
            DWRITE_PAINT_TYPE_LAYERS, DWRITE_PAINT_TYPE_NONE, DWRITE_PAINT_TYPE_SOLID_GLYPH,
            DWRITE_PAINT_TYPE_TRANSFORM, IDWriteFontFace3, IDWriteFontFace7, IDWritePaintReader,
        },
    },
    core::Interface as _,
};
use windows_numerics::{Matrix3x2, Vector2};

use super::d2d_color_glyph::{
    PaintReaderCache, create_probe_target_with, is_non_empty_rect, paint_bounds_from_rect,
    render_to_tight_bgra, shared_d2d_factory, transform_rect as transform_d2d_rect,
};
use crate::wic;

/// Renders `COLR` v1 paint-graph glyphs through Direct2D's software WIC render target.
///
/// The underlying multi-threaded `ID2D1Factory` is safe to share across threads; per-call WIC
/// objects stay strictly inside the calling thread's COM apartment guard.
pub(super) struct ColrV1Renderer {
    factory: &'static ID2D1Factory,
}

/// Returns the process-wide `COLR` v1 renderer if this Windows version supports it.
pub(super) fn renderer() -> Option<&'static ColrV1Renderer> {
    static RENDERER: OnceLock<Option<ColrV1Renderer>> = OnceLock::new();
    RENDERER.get_or_init(ColrV1Renderer::new).as_ref()
}

const IDENTITY_MATRIX: DWRITE_MATRIX = DWRITE_MATRIX {
    m11: 1.0,
    m12: 0.0,
    m21: 0.0,
    m22: 1.0,
    dx: 0.0,
    dy: 0.0,
};

const MAX_PAINT_DEPTH: usize = 32;
const MAX_PAINT_NODES: usize = 512;

impl ColrV1Renderer {
    /// Probes whether this Windows version supports `ID2D1DeviceContext7` and `COLR` v1 paint
    /// graphs on a software WIC bitmap render target.
    fn new() -> Option<Self> {
        let factory = shared_d2d_factory()?;
        // Keep `_com` first so all COM objects drop before `CoUninitialize`.
        let _com = wic::ensure_com_apartment().ok()?;
        // SAFETY: COM is initialized on this thread while the probe target lives.
        unsafe {
            let render_target = create_probe_target_with(factory)?;
            let device_context: ID2D1DeviceContext7 = render_target.cast().ok()?;
            (device_context.GetPaintFeatureLevel().0 >= DWRITE_PAINT_FEATURE_LEVEL_COLR_V1.0)
                .then_some(Self { factory })
        }
    }

    /// Creates a reusable `IDWritePaintReader` for `font_face` if it supports `COLR` v1.
    #[cfg(test)]
    pub(super) fn create_paint_reader(
        &self,
        font_face: &IDWriteFontFace3,
    ) -> Option<IDWritePaintReader> {
        let (font_face7, paint_level) = colr_v1_paint_level(font_face)?;
        // SAFETY: `font_face7` supports `paint_level`.
        unsafe {
            font_face7
                .CreatePaintReader(DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE, paint_level)
                .ok()
        }
    }

    /// Checks whether `glyph_id` has a `COLR` v1 paint tree using an existing `reader`.
    #[cfg(test)]
    pub(super) fn reader_has_paint_glyph(reader: &IDWritePaintReader, glyph_id: u16) -> bool {
        let mut root = DWRITE_PAINT_ELEMENT::default();
        let mut clip_box = D2D_RECT_F::default();
        // SAFETY: `reader` is valid and all out pointers are initialized writable structs.
        unsafe {
            reader
                .SetCurrentGlyph(
                    u32::from(glyph_id),
                    &mut root,
                    size_of::<DWRITE_PAINT_ELEMENT>() as u32,
                    &mut clip_box,
                    None,
                )
                .is_ok()
                && root.paintType != DWRITE_PAINT_TYPE_NONE
        }
    }

    /// Checks whether `glyph_id` in `font_face` has a `COLR` v1 paint tree.
    #[cfg(test)]
    pub(super) fn has_paint_glyph(&self, font_face: &IDWriteFontFace3, glyph_id: u16) -> bool {
        self.create_paint_reader(font_face)
            .is_some_and(|reader| Self::reader_has_paint_glyph(&reader, glyph_id))
    }

    /// Renders a single `COLR` v1 paint-graph glyph run into tight straight-BGRA pixels and
    /// device-pixel bounds, reusing cached apartment-local Direct2D/WIC surfaces and
    /// `paint_reader_cache` when provided.
    ///
    /// Returns `Ok(None)` when the glyph has no `COLR` v1 paint tree, has no visible ink, or
    /// exceeds the bitmap limits.
    pub(super) fn render_glyph(
        &self,
        font_face: &IDWriteFontFace3,
        glyph_run: &DWRITE_GLYPH_RUN,
        run_glyph_id: u16,
        baseline_origin: Vector2,
        paint_reader_cache: Option<&PaintReaderCache>,
    ) -> Result<Option<(Bounds<DevicePixels>, Vec<u8>)>> {
        let em_size = glyph_run.fontEmSize;
        if !em_size.is_finite()
            || em_size <= 0.0
            || !baseline_origin.X.is_finite()
            || !baseline_origin.Y.is_finite()
        {
            return Ok(None);
        }
        let Some((font_face7, paint_level)) = colr_v1_paint_level(font_face) else {
            return Ok(None);
        };

        let measure_with_reader = |reader: &IDWritePaintReader| -> Result<Option<D2D_RECT_F>> {
            // SAFETY: `reader` belongs to `font_face`, and all out pointers are valid.
            unsafe {
                let mut root = DWRITE_PAINT_ELEMENT::default();
                let mut clip_box = D2D_RECT_F::default();
                reader.SetCurrentGlyph(
                    u32::from(run_glyph_id),
                    &mut root,
                    size_of::<DWRITE_PAINT_ELEMENT>() as u32,
                    &mut clip_box,
                    None,
                )?;
                if root.paintType == DWRITE_PAINT_TYPE_NONE {
                    return Ok(None);
                }
                if is_non_empty_rect(clip_box) {
                    Ok(Some(clip_box))
                } else {
                    // No `ClipBox` in `COLR` v1 `ClipList`; compute tight upper bounds from the
                    // paint graph itself (handles glyphs with empty `glyf` outlines).
                    let mut font_metrics = DWRITE_FONT_METRICS1::default();
                    font_face.GetMetrics(&mut font_metrics);
                    if font_metrics.Base.designUnitsPerEm == 0 {
                        Ok(None)
                    } else {
                        let mut visited = 0;
                        Ok(measure_paint_node(
                            reader,
                            font_face,
                            f32::from(font_metrics.Base.designUnitsPerEm),
                            &root,
                            IDENTITY_MATRIX,
                            0,
                            &mut visited,
                        ))
                    }
                }
            }
        };

        let use_cache = paint_reader_cache.is_some();
        let em_bounds = if let Some(cache) = paint_reader_cache {
            // SAFETY: `font_face7` supports `paint_level`.
            unsafe { cache.with_reader(&font_face7, paint_level, measure_with_reader)? }
        } else {
            // SAFETY: `font_face7` supports `paint_level`.
            let reader = unsafe {
                font_face7
                    .CreatePaintReader(DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE, paint_level)?
            };
            measure_with_reader(&reader)?
        };
        let Some(em_bounds) = em_bounds else {
            return Ok(None);
        };
        let Some(target) = paint_bounds_from_rect(em_bounds, em_size, baseline_origin) else {
            return Ok(None);
        };
        render_to_tight_bgra::<ID2D1DeviceContext7>(
            self.factory,
            use_cache,
            target,
            "Direct2D COLRv1 EndDraw",
            |dc, default_brush| {
                // SAFETY: `dc`, `default_brush`, and `glyph_run` are valid for this draw call.
                unsafe {
                    dc.DrawPaintGlyphRun(
                        baseline_origin,
                        glyph_run,
                        default_brush,
                        0,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            },
        )
    }
}

/// Computes an em-space bounding box (Y-down from baseline origin) for a `COLR` v1 paint node
/// when the glyph has no `ClipBox` in its `ClipList`.
///
/// # Safety
/// `reader` must be positioned at `element`, and `font_face` must match `reader`.
unsafe fn measure_paint_node(
    reader: &IDWritePaintReader,
    font_face: &IDWriteFontFace3,
    units_per_em: f32,
    element: &DWRITE_PAINT_ELEMENT,
    transform: DWRITE_MATRIX,
    depth: usize,
    visited: &mut usize,
) -> Option<D2D_RECT_F> {
    if depth > MAX_PAINT_DEPTH || *visited >= MAX_PAINT_NODES {
        return None;
    }
    *visited += 1;

    // SAFETY: Caller guarantees `reader` is positioned at `element` and matches `font_face`.
    unsafe {
        match element.paintType {
            DWRITE_PAINT_TYPE_SOLID_GLYPH => {
                let glyph_id = u16::try_from(element.paint.solidGlyph.glyphIndex).ok()?;
                let rect = glyph_design_bounds_em(font_face, units_per_em, glyph_id)?;
                transform_rect(rect, transform)
            }
            DWRITE_PAINT_TYPE_GLYPH => {
                // Children of `PAINT_GLYPH` are clipped to this glyph's outline, so its outline
                // bounds strictly enclose everything drawn under this node.
                let glyph_id = u16::try_from(element.paint.glyph.glyphIndex).ok()?;
                let rect = glyph_design_bounds_em(font_face, units_per_em, glyph_id)?;
                transform_rect(rect, transform)
            }
            DWRITE_PAINT_TYPE_COLOR_GLYPH => {
                let clip_box = element.paint.colorGlyph.clipBox;
                if is_non_empty_rect(clip_box) {
                    return transform_rect(clip_box, transform);
                }
                measure_paint_children(
                    reader,
                    font_face,
                    units_per_em,
                    transform,
                    depth + 1,
                    visited,
                )
            }
            DWRITE_PAINT_TYPE_TRANSFORM => {
                let next_transform = multiply_matrix(transform, element.paint.transform);
                if !is_finite_matrix(next_transform) {
                    return None;
                }
                measure_paint_children(
                    reader,
                    font_face,
                    units_per_em,
                    next_transform,
                    depth + 1,
                    visited,
                )
            }
            DWRITE_PAINT_TYPE_LAYERS | DWRITE_PAINT_TYPE_COMPOSITE => measure_paint_children(
                reader,
                font_face,
                units_per_em,
                transform,
                depth + 1,
                visited,
            ),
            _ => None,
        }
    }
}

/// # Safety
/// `reader` must be positioned at a valid parent node matching `font_face`.
unsafe fn measure_paint_children(
    reader: &IDWritePaintReader,
    font_face: &IDWriteFontFace3,
    units_per_em: f32,
    transform: DWRITE_MATRIX,
    depth: usize,
    visited: &mut usize,
) -> Option<D2D_RECT_F> {
    let mut child = DWRITE_PAINT_ELEMENT::default();
    let struct_size = size_of::<DWRITE_PAINT_ELEMENT>() as u32;
    // SAFETY: `child` is a valid out pointer for `MoveToFirstChild`.
    if unsafe { reader.MoveToFirstChild(&mut child, struct_size) }.is_err() {
        return None;
    }
    let mut union: Option<D2D_RECT_F> = None;
    loop {
        if *visited >= MAX_PAINT_NODES {
            let _ = unsafe { reader.MoveToParent() };
            return None;
        }
        // SAFETY: `reader` is positioned at `child` inside the parent we entered.
        if let Some(rect) = unsafe {
            measure_paint_node(
                reader,
                font_face,
                units_per_em,
                &child,
                transform,
                depth,
                visited,
            )
        } {
            union = Some(match union {
                Some(existing) => D2D_RECT_F {
                    left: existing.left.min(rect.left),
                    top: existing.top.min(rect.top),
                    right: existing.right.max(rect.right),
                    bottom: existing.bottom.max(rect.bottom),
                },
                None => rect,
            });
        }
        child = DWRITE_PAINT_ELEMENT::default();
        // SAFETY: `child` is a valid out pointer for `MoveToNextSibling`.
        if unsafe { reader.MoveToNextSibling(&mut child, struct_size) }.is_err() {
            break;
        }
    }
    // SAFETY: Restore `reader` to the parent node we entered.
    let _ = unsafe { reader.MoveToParent() };
    union
}

fn glyph_design_bounds_em(
    font_face: &IDWriteFontFace3,
    units_per_em: f32,
    glyph_id: u16,
) -> Option<D2D_RECT_F> {
    let mut metrics = DWRITE_GLYPH_METRICS::default();
    // SAFETY: Single live glyph id and metrics struct.
    unsafe {
        font_face
            .GetDesignGlyphMetrics(&glyph_id, 1, &mut metrics, false)
            .ok()?;
    }
    let left = metrics.leftSideBearing as f32 / units_per_em;
    let right =
        (metrics.advanceWidth as i64 - i64::from(metrics.rightSideBearing)) as f32 / units_per_em;
    let top = -(i64::from(metrics.verticalOriginY) - i64::from(metrics.topSideBearing)) as f32
        / units_per_em;
    let bottom = -(i64::from(metrics.verticalOriginY) + i64::from(metrics.bottomSideBearing)
        - metrics.advanceHeight as i64) as f32
        / units_per_em;
    let rect = D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    };
    is_non_empty_rect(rect).then_some(rect)
}

fn multiply_matrix(outer: DWRITE_MATRIX, inner: DWRITE_MATRIX) -> DWRITE_MATRIX {
    DWRITE_MATRIX {
        m11: outer.m11 * inner.m11 + outer.m21 * inner.m12,
        m12: outer.m12 * inner.m11 + outer.m22 * inner.m12,
        m21: outer.m11 * inner.m21 + outer.m21 * inner.m22,
        m22: outer.m12 * inner.m21 + outer.m22 * inner.m22,
        dx: outer.m11 * inner.dx + outer.m21 * inner.dy + outer.dx,
        dy: outer.m12 * inner.dx + outer.m22 * inner.dy + outer.dy,
    }
}

fn is_finite_matrix(m: DWRITE_MATRIX) -> bool {
    m.m11.is_finite()
        && m.m12.is_finite()
        && m.m21.is_finite()
        && m.m22.is_finite()
        && m.dx.is_finite()
        && m.dy.is_finite()
}

fn transform_rect(rect: D2D_RECT_F, m: DWRITE_MATRIX) -> Option<D2D_RECT_F> {
    transform_d2d_rect(
        rect,
        Matrix3x2 {
            M11: m.m11,
            M12: m.m12,
            M21: m.m21,
            M22: m.m22,
            M31: m.dx,
            M32: m.dy,
        },
    )
}

fn colr_v1_paint_level(
    font_face: &IDWriteFontFace3,
) -> Option<(IDWriteFontFace7, DWRITE_PAINT_FEATURE_LEVEL)> {
    let font_face7 = font_face.cast::<IDWriteFontFace7>().ok()?;
    // SAFETY: `font_face7` is a valid font face borrowed from the caller.
    let paint_level =
        unsafe { font_face7.GetPaintFeatureLevel(DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE) };
    (paint_level.0 >= DWRITE_PAINT_FEATURE_LEVEL_COLR_V1.0).then_some((font_face7, paint_level))
}
