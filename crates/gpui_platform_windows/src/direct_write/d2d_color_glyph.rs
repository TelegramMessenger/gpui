use anyhow::{Context as _, Result};
use gpui::{Bounds, DevicePixels, Point, bounds, point, size};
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
                D2D1CreateFactory, ID2D1Brush, ID2D1Factory, ID2D1RenderTarget,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
                WICBitmapCacheOnLoad,
            },
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::Interface,
};
use windows_numerics::{Matrix3x2, Vector2};

use super::{
    MAX_BITMAP_GLYPH_BYTES, MAX_BITMAP_GLYPH_DIM, MAX_BITMAP_GLYPH_ORIGIN,
    premultiplied_to_straight_bgra,
};
use crate::wic;

pub(super) const RENDER_TARGET_PROPERTIES: D2D1_RENDER_TARGET_PROPERTIES =
    D2D1_RENDER_TARGET_PROPERTIES {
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

pub(super) const DEFAULT_FILL_COLOR: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

pub(super) const TRANSPARENT: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 0.0,
};

/// Creates a 1x1 software WIC render target on an existing `factory` for capability probing or
/// geometry measurement.
///
/// # Safety
/// Must be called while COM is initialized on the calling thread.
pub(super) unsafe fn create_probe_target_with(factory: &ID2D1Factory) -> Option<ID2D1RenderTarget> {
    // SAFETY: Caller keeps COM initialized for the returned render target.
    unsafe {
        let wic_factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let bitmap = wic_factory
            .CreateBitmap(1, 1, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)
            .ok()?;
        factory
            .CreateWicBitmapRenderTarget(&bitmap, &RENDER_TARGET_PROPERTIES)
            .ok()
    }
}

/// Creates a multi-threaded `ID2D1Factory` and a 1x1 software WIC render target for capability
/// probing or geometry measurement.
///
/// The caller must hold an active COM apartment guard for the lifetime of the returned render
/// target.
///
/// # Safety
/// Must be called while COM is initialized on the calling thread.
pub(super) unsafe fn create_probe_target() -> Option<(ID2D1Factory, ID2D1RenderTarget)> {
    // SAFETY: `D2D1CreateFactory` with `MULTI_THREADED` creates a thread-safe factory.
    // Caller keeps COM initialized for the returned render target.
    unsafe {
        let factory: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None).ok()?;
        let render_target = create_probe_target_with(&factory)?;
        Some((factory, render_target))
    }
}

/// Renders into a software `32bppPBGRA` WIC bitmap covering `target`, trims transparent outer
/// borders, and converts the result to straight BGRA.
pub(super) fn render_to_tight_bgra<C: Interface>(
    factory: &ID2D1Factory,
    target: Bounds<DevicePixels>,
    context_label: &'static str,
    draw: impl FnOnce(&C, &ID2D1Brush),
) -> Result<Option<(Bounds<DevicePixels>, Vec<u8>)>> {
    let width = u32::try_from(target.size.width.0).ok();
    let height = u32::try_from(target.size.height.0).ok();
    let (Some(width), Some(height)) = (width, height) else {
        return Ok(None);
    };
    if width == 0 || height == 0 || width > MAX_BITMAP_GLYPH_DIM || height > MAX_BITMAP_GLYPH_DIM {
        return Ok(None);
    }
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
    // SAFETY: COM is initialized on this thread for the duration of this call. `factory` is
    // multi-threaded, and the WIC bitmap / render target / brush remain local to this call.
    unsafe {
        let wic_factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = wic_factory.CreateBitmap(
            width,
            height,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapCacheOnLoad,
        )?;
        let render_target =
            factory.CreateWicBitmapRenderTarget(&bitmap, &RENDER_TARGET_PROPERTIES)?;
        let device_context: C = render_target.cast()?;
        let default_brush: ID2D1Brush = render_target
            .CreateSolidColorBrush(&DEFAULT_FILL_COLOR, None)?
            .cast()?;
        let translate =
            Matrix3x2::translation(-(target.origin.x.0 as f32), -(target.origin.y.0 as f32));
        render_target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        render_target.BeginDraw();
        render_target.Clear(Some(&TRANSPARENT));
        render_target.SetTransform(&translate);
        draw(&device_context, &default_brush);
        render_target.EndDraw(None, None).context(context_label)?;

        let frame = wic::copy_pbgra_frame(&bitmap.cast()?, width, height, MAX_BITMAP_GLYPH_BYTES)?;
        let Some((tight_bounds, mut pixels)) =
            trim_transparent_pbgra(target.origin, width, height, frame.pbgra)
        else {
            return Ok(None);
        };
        premultiplied_to_straight_bgra(&mut pixels);
        Ok(Some((tight_bounds, pixels)))
    }
}

pub(super) fn is_non_empty_rect(rect: D2D_RECT_F) -> bool {
    rect.left.is_finite()
        && rect.top.is_finite()
        && rect.right.is_finite()
        && rect.bottom.is_finite()
        && rect.right > rect.left
        && rect.bottom > rect.top
}

pub(super) fn transform_rect(rect: D2D_RECT_F, m: Matrix3x2) -> Option<D2D_RECT_F> {
    if !is_non_empty_rect(rect) {
        return None;
    }
    let corners = [
        (rect.left, rect.top),
        (rect.right, rect.top),
        (rect.left, rect.bottom),
        (rect.right, rect.bottom),
    ];
    let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
    let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (x, y) in corners {
        let tx = m.M11 * x + m.M21 * y + m.M31;
        let ty = m.M12 * x + m.M22 * y + m.M32;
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

/// Converts a pixel-space Direct2D rectangle into an integer pixel target expanded by 1 pixel
/// for anti-aliased edges, rejecting empty, non-finite, oversized, or overflowing bounds.
pub(super) fn pixel_bounds_from_rect(rect: D2D_RECT_F) -> Option<Bounds<DevicePixels>> {
    if !is_non_empty_rect(rect) {
        return None;
    }
    let left = rect.left.floor() - 1.0;
    let top = rect.top.floor() - 1.0;
    let right = rect.right.ceil() + 1.0;
    let bottom = rect.bottom.ceil() + 1.0;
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

/// Converts an em-space DirectWrite / Direct2D rectangle into an integer pixel target expanded by
/// 1 pixel for anti-aliased edges, rejecting empty, non-finite, oversized, or overflowing bounds.
pub(super) fn paint_bounds_from_rect(
    rect: D2D_RECT_F,
    em_size: f32,
    baseline_origin: Vector2,
) -> Option<Bounds<DevicePixels>> {
    if !is_non_empty_rect(rect)
        || !em_size.is_finite()
        || em_size <= 0.0
        || !baseline_origin.X.is_finite()
        || !baseline_origin.Y.is_finite()
    {
        return None;
    }
    pixel_bounds_from_rect(D2D_RECT_F {
        left: rect.left * em_size + baseline_origin.X,
        top: rect.top * em_size + baseline_origin.Y,
        right: rect.right * em_size + baseline_origin.X,
        bottom: rect.bottom * em_size + baseline_origin.Y,
    })
}

/// Trims fully transparent (`alpha == 0`) outer border rows and columns from a premultiplied BGRA
/// bitmap, returning updated tight bounds and pixels.
pub(super) fn trim_transparent_pbgra(
    origin: Point<DevicePixels>,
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
