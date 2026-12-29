use std::{
    cell::RefCell,
    marker::PhantomData,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result};
use gpui::{Bounds, DevicePixels, Point, bounds, point, size};
use parking_lot::Mutex;
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
                },
                D2D1_ANTIALIAS_MODE_ALIASED, D2D1_FACTORY_TYPE_MULTI_THREADED,
                D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
                D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE,
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Brush, ID2D1Factory,
                ID2D1RenderTarget,
            },
            DirectWrite::{
                DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE, DWRITE_PAINT_FEATURE_LEVEL,
                IDWriteFontFace7, IDWritePaintReader,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmap,
                IWICBitmapSource, IWICImagingFactory, WICBitmapCacheOnLoad,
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

const MIN_CACHED_SURFACE_DIM: u32 = 64;
const MAX_CACHED_SURFACE_DIM: u32 = 256;

static SURFACE_CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Returns the process-wide multi-threaded `ID2D1Factory` shared by `COLR` v1 and `SVG `
/// software color glyph renderers.
pub(super) fn shared_d2d_factory() -> Option<&'static ID2D1Factory> {
    static FACTORY: OnceLock<Option<ID2D1Factory>> = OnceLock::new();
    FACTORY
        .get_or_init(|| {
            // SAFETY: `D2D1_FACTORY_TYPE_MULTI_THREADED` creates a thread-safe factory.
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None).ok() }
        })
        .as_ref()
}

/// Reusable DirectWrite `IDWritePaintReader` cache held by `DirectWriteComponents` across `COLR`
/// v1 glyph renders and released on idle/hidden cache trims.
#[derive(Default)]
pub(super) struct PaintReaderCache {
    cached: Mutex<Option<(IDWriteFontFace7, IDWritePaintReader)>>,
}

impl PaintReaderCache {
    pub(super) fn clear(&self) {
        *self.cached.lock() = None;
    }

    #[cfg(test)]
    pub(super) fn is_cached(&self) -> bool {
        self.cached.lock().is_some()
    }

    /// Runs `f` with a reusable `IDWritePaintReader` for `font_face7`, creating one on miss.
    ///
    /// # Safety
    /// `font_face7` must support `paint_level`.
    pub(super) unsafe fn with_reader<R>(
        &self,
        font_face7: &IDWriteFontFace7,
        paint_level: DWRITE_PAINT_FEATURE_LEVEL,
        f: impl FnOnce(&IDWritePaintReader) -> Result<R>,
    ) -> Result<R> {
        let mut guard = self.cached.lock();
        let same_face = guard
            .as_ref()
            .is_some_and(|(cached_face, _)| cached_face.as_raw() == font_face7.as_raw());
        if !same_face {
            let reader = unsafe {
                font_face7
                    .CreatePaintReader(DWRITE_GLYPH_IMAGE_FORMATS_COLR_PAINT_TREE, paint_level)?
            };
            *guard = Some((font_face7.clone(), reader));
        }
        let reader = &guard.as_ref().expect("just initialized").1;
        f(reader)
    }
}

/// Scopes thread-local WIC/Direct2D surface reuse to a GPUI-owned COM apartment (such as the UI
/// thread between `OleInitialize` and `OleUninitialize`). Dropping the outermost guard releases
/// both thread-local caches before the caller uninitializes COM.
pub(crate) struct OwnedComApartmentCache {
    _not_send: PhantomData<*const ()>,
}

impl OwnedComApartmentCache {
    pub(crate) fn enter() -> Self {
        wic::enter_owned_com_apartment();
        Self {
            _not_send: PhantomData,
        }
    }
}

impl Drop for OwnedComApartmentCache {
    fn drop(&mut self) {
        if wic::will_exit_owned_com_apartment() {
            let _ = THREAD_D2D_SURFACE.try_with(|slot| {
                if let Ok(mut guard) = slot.try_borrow_mut() {
                    *guard = None;
                }
            });
        }
        wic::exit_owned_com_apartment();
    }
}

struct CachedD2dSurface {
    brush: ID2D1Brush,
    render_target: ID2D1RenderTarget,
    bitmap: IWICBitmap,
    width: u32,
    height: u32,
    generation: u64,
}

thread_local! {
    static THREAD_D2D_SURFACE: RefCell<Option<CachedD2dSurface>> = const { RefCell::new(None) };
}

/// Drops any thread-local cached Direct2D/WIC surface and WIC factory on this thread and
/// invalidates cached entries on other threads so they release on next use.
pub(super) fn clear_cached_surfaces() {
    SURFACE_CACHE_GENERATION.fetch_add(1, Ordering::AcqRel);
    let _ = THREAD_D2D_SURFACE.try_with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            *guard = None;
        }
    });
    wic::clear_cached_factory();
}

#[cfg(test)]
pub(super) fn has_cached_surface_on_current_thread() -> bool {
    THREAD_D2D_SURFACE
        .try_with(|slot| slot.try_borrow().is_ok_and(|guard| guard.is_some()))
        .unwrap_or(false)
}

/// Ensures `slot` holds a cached software WIC bitmap render target of at least `(min_w, min_h)`
/// inside the calling thread's GPUI-owned COM apartment.
///
/// # Safety
/// `wic_factory` must belong to the calling thread's GPUI-owned COM apartment.
unsafe fn ensure_thread_surface<'a>(
    slot: &'a mut Option<CachedD2dSurface>,
    factory: &ID2D1Factory,
    wic_factory: &IWICImagingFactory,
    generation: u64,
    min_w: u32,
    min_h: u32,
) -> Result<&'a CachedD2dSurface> {
    let needs_alloc = slot.as_ref().is_none_or(|surface| {
        surface.generation != generation || surface.width < min_w || surface.height < min_h
    });
    if needs_alloc {
        let (prev_w, prev_h) = slot.as_ref().map_or((0, 0), |surface| {
            if surface.generation == generation {
                (surface.width, surface.height)
            } else {
                (0, 0)
            }
        });
        let width = prev_w
            .max(min_w)
            .next_power_of_two()
            .clamp(MIN_CACHED_SURFACE_DIM, MAX_CACHED_SURFACE_DIM);
        let height = prev_h
            .max(min_h)
            .next_power_of_two()
            .clamp(MIN_CACHED_SURFACE_DIM, MAX_CACHED_SURFACE_DIM);
        // Drop any stale surface before allocating a new one so COM objects release promptly.
        *slot = None;
        let bitmap = unsafe {
            wic_factory.CreateBitmap(
                width,
                height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )?
        };
        let render_target =
            unsafe { factory.CreateWicBitmapRenderTarget(&bitmap, &RENDER_TARGET_PROPERTIES)? };
        unsafe { render_target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE) };
        let brush: ID2D1Brush = unsafe {
            render_target
                .CreateSolidColorBrush(&DEFAULT_FILL_COLOR, None)?
                .cast()?
        };
        *slot = Some(CachedD2dSurface {
            brush,
            render_target,
            bitmap,
            width,
            height,
            generation,
        });
    }
    Ok(slot.as_ref().expect("just initialized"))
}

/// Runs `f` with a Direct2D device context `C` and default brush, reusing the thread-local
/// surface when `use_cache` is true inside a GPUI-owned COM apartment.
pub(super) fn with_probe_context<C: Interface, R>(
    factory: &ID2D1Factory,
    use_cache: bool,
    f: impl FnOnce(&C, &ID2D1Brush) -> Result<Option<R>>,
) -> Result<Option<R>> {
    let can_cache = use_cache && wic::in_owned_com_apartment();
    let mut f = Some(f);
    wic::with_wic_factory(|wic_factory| {
        if can_cache {
            let generation = SURFACE_CACHE_GENERATION.load(Ordering::Acquire);
            let cached_result = THREAD_D2D_SURFACE.try_with(|slot| {
                let Ok(mut guard) = slot.try_borrow_mut() else {
                    return Ok(None);
                };
                // SAFETY: `wic_factory` belongs to this thread's GPUI-owned COM apartment.
                let surface = unsafe {
                    ensure_thread_surface(
                        &mut guard,
                        factory,
                        wic_factory,
                        generation,
                        MIN_CACHED_SURFACE_DIM,
                        MIN_CACHED_SURFACE_DIM,
                    )?
                };
                let dc: C = surface.render_target.cast()?;
                let f = f.take().expect("probe closure only runs once");
                f(&dc, &surface.brush).map(Some)
            });
            match cached_result {
                Ok(Ok(Some(result))) => return Ok(result),
                Ok(Err(error)) => return Err(error),
                Ok(Ok(None)) | Err(_) => {}
            }
        }

        let Some(f) = f.take() else {
            return Ok(None);
        };
        // SAFETY: `wic::with_wic_factory` guarantees COM is initialized and `wic_factory` belongs
        // to this thread's apartment.
        let bitmap = unsafe {
            wic_factory.CreateBitmap(1, 1, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?
        };
        let render_target =
            unsafe { factory.CreateWicBitmapRenderTarget(&bitmap, &RENDER_TARGET_PROPERTIES)? };
        let dc: C = render_target.cast()?;
        let default_brush: ID2D1Brush = unsafe {
            render_target
                .CreateSolidColorBrush(&DEFAULT_FILL_COLOR, None)?
                .cast()?
        };
        f(&dc, &default_brush)
    })
}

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

/// Renders into a software `32bppPBGRA` WIC bitmap covering `target`, trims transparent outer
/// borders, and converts the result to straight BGRA.
pub(super) fn render_to_tight_bgra<C: Interface>(
    factory: &ID2D1Factory,
    use_cache: bool,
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

    let can_cache = use_cache
        && wic::in_owned_com_apartment()
        && width <= MAX_CACHED_SURFACE_DIM
        && height <= MAX_CACHED_SURFACE_DIM;
    let translate =
        Matrix3x2::translation(-(target.origin.x.0 as f32), -(target.origin.y.0 as f32));

    wic::with_wic_factory(|wic_factory| {
        if can_cache {
            let generation = SURFACE_CACHE_GENERATION.load(Ordering::Acquire);
            let mut draw = Some(draw);
            let cached_result = THREAD_D2D_SURFACE.try_with(|slot| {
                let Ok(mut guard) = slot.try_borrow_mut() else {
                    return Ok(None);
                };
                // SAFETY: `wic_factory` belongs to this thread's GPUI-owned COM apartment.
                let surface = unsafe {
                    ensure_thread_surface(
                        &mut guard,
                        factory,
                        wic_factory,
                        generation,
                        width,
                        height,
                    )?
                };
                let device_context: C = surface.render_target.cast()?;
                let clip_rect = D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: width as f32,
                    bottom: height as f32,
                };
                let draw_fn = draw.take().expect("draw closure only runs once");
                let end_result = unsafe {
                    surface.render_target.BeginDraw();
                    surface.render_target.SetTransform(&Matrix3x2::identity());
                    surface
                        .render_target
                        .PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED);
                    surface.render_target.Clear(Some(&TRANSPARENT));
                    surface.render_target.SetTransform(&translate);
                    draw_fn(&device_context, &surface.brush);
                    surface.render_target.PopAxisAlignedClip();
                    surface.render_target.EndDraw(None, None)
                };
                if let Err(error) = end_result {
                    // Discard the cached target in case Direct2D invalidated it.
                    *guard = None;
                    return Err(error).context(context_label);
                }
                let result = unsafe { extract_tight_straight_bgra(&surface.bitmap, target)? };
                Ok(Some(result))
            });
            match cached_result {
                Ok(Ok(Some(result))) => return Ok(result),
                Ok(Err(error)) => return Err(error),
                Ok(Ok(None)) | Err(_) => {
                    if let Some(draw_fn) = draw.take() {
                        return unsafe {
                            render_uncached_to_tight_bgra(
                                factory,
                                wic_factory,
                                target,
                                translate,
                                context_label,
                                draw_fn,
                            )
                        };
                    }
                    return Ok(None);
                }
            }
        }

        // SAFETY: `wic::with_wic_factory` guarantees COM is initialized for this call.
        unsafe {
            render_uncached_to_tight_bgra(
                factory,
                wic_factory,
                target,
                translate,
                context_label,
                draw,
            )
        }
    })
}

unsafe fn render_uncached_to_tight_bgra<C: Interface>(
    factory: &ID2D1Factory,
    wic_factory: &IWICImagingFactory,
    target: Bounds<DevicePixels>,
    translate: Matrix3x2,
    context_label: &'static str,
    draw: impl FnOnce(&C, &ID2D1Brush),
) -> Result<Option<(Bounds<DevicePixels>, Vec<u8>)>> {
    let width = target.size.width.0 as u32;
    let height = target.size.height.0 as u32;
    // SAFETY: Caller guarantees COM is initialized and `wic_factory` belongs to this thread's
    // apartment. `factory` is multi-threaded, and the temporary WIC bitmap / render target /
    // brush remain local to this call.
    unsafe {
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
        render_target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        render_target.BeginDraw();
        render_target.Clear(Some(&TRANSPARENT));
        render_target.SetTransform(&translate);
        draw(&device_context, &default_brush);
        render_target.EndDraw(None, None).context(context_label)?;

        extract_tight_straight_bgra(&bitmap, target)
    }
}

/// Copies `(0, 0, target.size.width, target.size.height)` from a `32bppPBGRA` `IWICBitmap` via
/// `CopyPixels`, trims transparent outer rows/columns, and converts premultiplied BGRA to
/// straight BGRA.
///
/// # Safety
/// `bitmap` must be a valid `32bppPBGRA` WIC bitmap with dimensions at least `target.size`, and
/// COM must be initialized on the calling thread.
unsafe fn extract_tight_straight_bgra(
    bitmap: &IWICBitmap,
    target: Bounds<DevicePixels>,
) -> Result<Option<(Bounds<DevicePixels>, Vec<u8>)>> {
    let width = target.size.width.0 as u32;
    let height = target.size.height.0 as u32;
    let source: IWICBitmapSource = bitmap.cast()?;
    // SAFETY: `bitmap` has at least `(width, height)` `32bppPBGRA` pixels in this apartment.
    let frame = unsafe { wic::copy_pbgra_frame(&source, width, height, MAX_BITMAP_GLYPH_BYTES)? };
    let Some((trimmed_bounds, mut pixels)) =
        trim_transparent_bgra(target.origin, width, height, frame.pbgra)
    else {
        return Ok(None);
    };
    premultiplied_to_straight_bgra(&mut pixels);
    Ok(Some((trimmed_bounds, pixels)))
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

/// Trims fully transparent (`alpha == 0`) outer border rows and columns from a BGRA bitmap, returning updated tight bounds and pixels.
pub(super) fn trim_transparent_bgra(
    origin: Point<DevicePixels>,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
) -> Option<(Bounds<DevicePixels>, Vec<u8>)> {
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let stride = width_usize.checked_mul(4)?;
    let required = stride.checked_mul(height_usize)?;
    if width_usize == 0 || height_usize == 0 || bgra.len() < required {
        return None;
    }

    let mut min_x = width_usize;
    let mut min_y = height_usize;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;

    for (y, row) in bgra[..required].chunks_exact(stride).enumerate() {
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
        return Some((trimmed_bounds, bgra));
    }

    let dst_stride = trim_w.checked_mul(4)?;
    let dst_len = dst_stride.checked_mul(trim_h)?;
    let mut trimmed = Vec::with_capacity(dst_len);
    let src_x = min_x.checked_mul(4)?;
    for y in min_y..=max_y {
        let row_start = y.checked_mul(stride)?;
        let start = row_start.checked_add(src_x)?;
        let end = start.checked_add(dst_stride)?;
        trimmed.extend_from_slice(&bgra[start..end]);
    }
    Some((trimmed_bounds, trimmed))
}
