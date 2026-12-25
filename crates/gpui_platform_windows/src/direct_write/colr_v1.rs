use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use gpui::{Bounds, DevicePixels, bounds, point, size};
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
                },
                D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
                D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                D2D1CreateFactory, ID2D1DeviceContext7, ID2D1Factory,
            },
            DirectWrite::{
                DWRITE_FONT_METRICS1, DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE,
                DWRITE_GLYPH_METRICS, DWRITE_GLYPH_RUN, DWRITE_MATRIX,
                DWRITE_MEASURING_MODE_NATURAL, DWRITE_PAINT_ELEMENT, DWRITE_PAINT_FEATURE_LEVEL,
                DWRITE_PAINT_FEATURE_LEVEL_COLR_V1, DWRITE_PAINT_TYPE_COLOR_GLYPH,
                DWRITE_PAINT_TYPE_COMPOSITE, DWRITE_PAINT_TYPE_GLYPH, DWRITE_PAINT_TYPE_LAYERS,
                DWRITE_PAINT_TYPE_NONE, DWRITE_PAINT_TYPE_SOLID_GLYPH, DWRITE_PAINT_TYPE_TRANSFORM,
                IDWriteFontFace3, IDWriteFontFace7, IDWritePaintReader,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
                WICBitmapCacheOnLoad,
            },
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::Interface as _,
};
use windows_numerics::{Matrix3x2, Vector2};

use super::{
    MAX_BITMAP_GLYPH_BYTES, MAX_BITMAP_GLYPH_DIM, MAX_BITMAP_GLYPH_ORIGIN,
    premultiplied_to_straight_bgra,
};
use crate::wic;

const RENDER_TARGET_PROPERTIES: D2D1_RENDER_TARGET_PROPERTIES = D2D1_RENDER_TARGET_PROPERTIES {
    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    pixelFormat: D2D1_PIXEL_FORMAT {
        format: DXGI_FORMAT_B8G8R8A8_UNORM,
        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
    },
    dpiX: 96.0,
    dpiY: 96.0,
    usage: D2D1_RENDER_TARGET_USAGE_NONE,
    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
};

const DEFAULT_FILL_COLOR: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

const TRANSPARENT: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 0.0,
};

/// Renders `COLR` v1 paint-graph glyphs through Direct2D's software WIC render target.
///
/// The underlying multi-threaded `ID2D1Factory` is safe to share across threads; per-call WIC
/// objects stay strictly inside the calling thread's COM apartment guard.
pub(super) struct ColrV1Renderer {
    factory: ID2D1Factory,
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
        // Keep `_com` first so all COM objects drop before `CoUninitialize`.
        let _com = wic::ensure_com_apartment().ok()?;
        // SAFETY: `D2D1CreateFactory` with `MULTI_THREADED` creates a thread-safe factory.
        // Local WIC/D2D1 objects remain inside this apartment and drop before `_com`.
        unsafe {
            let factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None).ok()?;
            let wic_factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
            let bitmap = wic_factory
                .CreateBitmap(1, 1, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)
                .ok()?;
            let render_target = factory
                .CreateWicBitmapRenderTarget(&bitmap, &RENDER_TARGET_PROPERTIES)
                .ok()?;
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
    /// device-pixel bounds.
    ///
    /// Returns `Ok(None)` when the glyph has no `COLR` v1 paint tree, has no visible ink, or
    /// exceeds the bitmap limits.
    pub(super) fn render_glyph(
        &self,
        font_face: &IDWriteFontFace3,
        glyph_run: &DWRITE_GLYPH_RUN,
        run_glyph_id: u16,
        baseline_origin: Vector2,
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

        // SAFETY: `font_face7` supports `paint_level`, and all out pointers are valid.
        let em_bounds = unsafe {
            let reader = font_face7
                .CreatePaintReader(DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE, paint_level)?;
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
                Some(clip_box)
            } else {
                // No `ClipBox` in `COLR` v1 `ClipList`; compute tight upper bounds from the
                // paint graph itself (handles glyphs with empty `glyf` outlines).
                let mut font_metrics = DWRITE_FONT_METRICS1::default();
                font_face.GetMetrics(&mut font_metrics);
                if font_metrics.Base.designUnitsPerEm == 0 {
                    None
                } else {
                    let mut visited = 0;
                    measure_paint_node(
                        &reader,
                        font_face,
                        f32::from(font_metrics.Base.designUnitsPerEm),
                        &root,
                        IDENTITY_MATRIX,
                        0,
                        &mut visited,
                    )
                }
            }
        };
        let Some(em_bounds) = em_bounds else {
            return Ok(None);
        };
        let Some(target) = paint_bounds_from_rect(em_bounds, em_size, baseline_origin) else {
            return Ok(None);
        };
        let width = target.size.width.0 as u32;
        let height = target.size.height.0 as u32;
        let Some(byte_len) = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return Ok(None);
        };
        if byte_len > MAX_BITMAP_GLYPH_BYTES {
            return Ok(None);
        }

        // Keep `_com` first so all local COM objects drop before `CoUninitialize`.
        let _com = wic::ensure_com_apartment()?;
        // SAFETY: COM is initialized on this thread for the duration of this call. `self.factory`
        // is multi-threaded, and the WIC bitmap / render target / brush remain local to this call.
        unsafe {
            let wic_factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let bitmap = wic_factory.CreateBitmap(
                width,
                height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )?;
            let render_target = self
                .factory
                .CreateWicBitmapRenderTarget(&bitmap, &RENDER_TARGET_PROPERTIES)?;
            let dc: ID2D1DeviceContext7 = render_target.cast()?;
            let default_brush = dc.CreateSolidColorBrush(&DEFAULT_FILL_COLOR, None)?;
            let translate =
                Matrix3x2::translation(-(target.origin.x.0 as f32), -(target.origin.y.0 as f32));
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            dc.BeginDraw();
            dc.Clear(Some(&TRANSPARENT));
            dc.SetTransform(&translate);
            dc.DrawPaintGlyphRun(
                baseline_origin,
                glyph_run,
                &default_brush,
                0,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            dc.EndDraw(None, None).context("Direct2D COLRv1 EndDraw")?;

            let frame =
                wic::copy_pbgra_frame(&bitmap.cast()?, width, height, MAX_BITMAP_GLYPH_BYTES)?;
            let Some((tight_bounds, mut pixels)) =
                trim_transparent_pbgra(target.origin, width, height, frame.pbgra)
            else {
                return Ok(None);
            };
            premultiplied_to_straight_bgra(&mut pixels);
            Ok(Some((tight_bounds, pixels)))
        }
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
    let corners = [
        (rect.left, rect.top),
        (rect.right, rect.top),
        (rect.left, rect.bottom),
        (rect.right, rect.bottom),
    ];
    let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
    let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (x, y) in corners {
        let tx = m.m11 * x + m.m21 * y + m.dx;
        let ty = m.m12 * x + m.m22 * y + m.dy;
        if !tx.is_finite() || !ty.is_finite() {
            return None;
        }
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    let transformed = D2D_RECT_F {
        left: min_x,
        top: min_y,
        right: max_x,
        bottom: max_y,
    };
    is_non_empty_rect(transformed).then_some(transformed)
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

fn is_non_empty_rect(rect: D2D_RECT_F) -> bool {
    rect.left.is_finite()
        && rect.top.is_finite()
        && rect.right.is_finite()
        && rect.bottom.is_finite()
        && rect.right > rect.left
        && rect.bottom > rect.top
}

/// Converts an em-space DirectWrite / Direct2D rectangle into an integer pixel target expanded by
/// 1 pixel for anti-aliased edges, rejecting empty, non-finite, oversized, or overflowing bounds.
pub(super) fn paint_bounds_from_rect(
    rect: D2D_RECT_F,
    em_size: f32,
    baseline_origin: Vector2,
) -> Option<Bounds<DevicePixels>> {
    if !is_non_empty_rect(rect) || !em_size.is_finite() || em_size <= 0.0 {
        return None;
    }
    let left = (rect.left * em_size + baseline_origin.X).floor() - 1.0;
    let top = (rect.top * em_size + baseline_origin.Y).floor() - 1.0;
    let right = (rect.right * em_size + baseline_origin.X).ceil() + 1.0;
    let bottom = (rect.bottom * em_size + baseline_origin.Y).ceil() + 1.0;
    if !left.is_finite() || !top.is_finite() || !right.is_finite() || !bottom.is_finite() {
        return None;
    }
    let origins = -MAX_BITMAP_GLYPH_ORIGIN..=MAX_BITMAP_GLYPH_ORIGIN;
    if !origins.contains(&left)
        || !origins.contains(&top)
        || !origins.contains(&right)
        || !origins.contains(&bottom)
    {
        return None;
    }
    let width = right - left;
    let height = bottom - top;
    if width < 1.0
        || height < 1.0
        || width > MAX_BITMAP_GLYPH_DIM as f32
        || height > MAX_BITMAP_GLYPH_DIM as f32
    {
        return None;
    }
    let origin_x = left as i32;
    let origin_y = top as i32;
    let width_px = width as i32;
    let height_px = height as i32;
    origin_x.checked_add(width_px)?;
    origin_y.checked_add(height_px)?;
    Some(bounds(
        point(DevicePixels(origin_x), DevicePixels(origin_y)),
        size(DevicePixels(width_px), DevicePixels(height_px)),
    ))
}

/// Trims fully transparent (`alpha == 0`) outer border rows and columns from a premultiplied BGRA
/// bitmap, returning updated tight bounds and pixels.
pub(super) fn trim_transparent_pbgra(
    origin: gpui::Point<DevicePixels>,
    width: u32,
    height: u32,
    pbgra: Vec<u8>,
) -> Option<(Bounds<DevicePixels>, Vec<u8>)> {
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let stride = width_usize.checked_mul(4)?;
    let required = stride.checked_mul(height_usize)?;
    if width_usize == 0 || height_usize == 0 || pbgra.len() < required {
        return None;
    }

    let mut min_x = width_usize;
    let mut min_y = height_usize;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;

    for (y, row) in pbgra[..required].chunks_exact(stride).enumerate() {
        let (pixels, _) = row.as_chunks::<4>();
        for (x, pixel) in pixels.iter().enumerate() {
            if pixel[3] != 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                found = true;
            }
        }
    }
    if !found {
        return None;
    }

    let trim_w = max_x.checked_sub(min_x)?.checked_add(1)?;
    let trim_h = max_y.checked_sub(min_y)?.checked_add(1)?;
    let new_x = origin.x.0.checked_add(i32::try_from(min_x).ok()?)?;
    let new_y = origin.y.0.checked_add(i32::try_from(min_y).ok()?)?;
    let new_w = i32::try_from(trim_w).ok()?;
    let new_h = i32::try_from(trim_h).ok()?;
    new_x.checked_add(new_w)?;
    new_y.checked_add(new_h)?;

    let trimmed_bounds = bounds(
        point(DevicePixels(new_x), DevicePixels(new_y)),
        size(DevicePixels(new_w), DevicePixels(new_h)),
    );
    if trim_w == width_usize && trim_h == height_usize {
        return Some((trimmed_bounds, pbgra));
    }

    let dst_stride = trim_w.checked_mul(4)?;
    let dst_len = dst_stride.checked_mul(trim_h)?;
    let mut trimmed = Vec::with_capacity(dst_len);
    let src_x = min_x.checked_mul(4)?;
    for y in min_y..=max_y {
        let row_start = y.checked_mul(stride)?;
        let start = row_start.checked_add(src_x)?;
        let end = start.checked_add(dst_stride)?;
        trimmed.extend_from_slice(&pbgra[start..end]);
    }
    Some((trimmed_bounds, trimmed))
}
