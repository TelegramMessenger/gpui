use anyhow::{Context as _, Result, ensure};
use gpui::ImageDecodeLimits;
use std::{
    cell::{Cell, RefCell},
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatGif, GUID_ContainerFormatPng,
            GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppPBGRA, IWICBitmapFrameDecode,
            IWICBitmapSource, IWICImagingFactory, IWICMetadataQueryReader, IWICPixelFormatInfo,
            WICBitmapCacheOnLoad, WICBitmapEncoderNoCache, WICBitmapInterpolationModeFant,
            WICBitmapInterpolationModeHighQualityCubic, WICBitmapTransformFlipHorizontal,
            WICBitmapTransformFlipVertical, WICBitmapTransformOptions, WICBitmapTransformRotate0,
            WICBitmapTransformRotate90, WICBitmapTransformRotate180, WICBitmapTransformRotate270,
            WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand, WICRect,
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
            StructuredStorage::PROPVARIANT,
        },
        UI::Shell::{IStream_Read, IStream_Reset, IStream_Size, SHCreateMemStream},
    },
    core::{Interface as _, PCWSTR, w},
};

use crate::util::ComApartment;

static WIC_CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

struct CachedWicFactory {
    factory: IWICImagingFactory,
    generation: u64,
}

thread_local! {
    static OWNED_COM_APARTMENT_DEPTH: Cell<usize> = const { Cell::new(0) };
    static CACHED_WIC_FACTORY: RefCell<Option<CachedWicFactory>> = const { RefCell::new(None) };
}

/// Returns whether the calling thread is inside a GPUI-owned COM apartment where thread-local
/// WIC/Direct2D caches may reuse objects without holding extra COM apartment guards.
pub(crate) fn in_owned_com_apartment() -> bool {
    OWNED_COM_APARTMENT_DEPTH
        .try_with(|depth| depth.get() > 0)
        .unwrap_or(false)
}

pub(crate) fn enter_owned_com_apartment() {
    let _ = OWNED_COM_APARTMENT_DEPTH.try_with(|depth| {
        depth.set(depth.get().saturating_add(1));
    });
}

/// Returns whether exiting the current GPUI-owned COM apartment scope drops the depth to zero.
pub(crate) fn will_exit_owned_com_apartment() -> bool {
    OWNED_COM_APARTMENT_DEPTH
        .try_with(|depth| depth.get() == 1)
        .unwrap_or(true)
}

/// Exits one GPUI-owned COM apartment scope on this thread, releasing the cached WIC factory when
/// the outermost owned scope ends.
pub(crate) fn exit_owned_com_apartment() {
    let exited_outermost = OWNED_COM_APARTMENT_DEPTH
        .try_with(|depth| {
            let next = depth.get().saturating_sub(1);
            depth.set(next);
            next == 0
        })
        .unwrap_or(true);
    if exited_outermost {
        let _ = CACHED_WIC_FACTORY.try_with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut() {
                *guard = None;
            }
        });
    }
}

/// Drops any cached thread-local `IWICImagingFactory` on this thread and invalidates caches on
/// other threads so they release on next use.
pub(crate) fn clear_cached_factory() {
    WIC_CACHE_GENERATION.fetch_add(1, Ordering::AcqRel);
    let _ = CACHED_WIC_FACTORY.try_with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            *guard = None;
        }
    });
}

#[cfg(test)]
pub(crate) fn has_cached_factory_on_current_thread() -> bool {
    CACHED_WIC_FACTORY
        .try_with(|slot| slot.try_borrow().is_ok_and(|guard| guard.is_some()))
        .unwrap_or(false)
}

/// Runs `f` with an `IWICImagingFactory` on the calling thread.
///
/// Inside a GPUI-owned COM apartment (such as the UI thread between `OleInitialize` and
/// `OleUninitialize`), the factory is reused from thread-local storage without holding an extra
/// `ComApartment` guard. On all other threads, a temporary local factory is created and dropped
/// before returning so worker threads never retain extra COM guards.
pub(crate) fn with_wic_factory<R>(f: impl FnOnce(&IWICImagingFactory) -> Result<R>) -> Result<R> {
    if in_owned_com_apartment() {
        let generation = WIC_CACHE_GENERATION.load(Ordering::Acquire);
        let cached = CACHED_WIC_FACTORY.try_with(|slot| -> Result<Option<IWICImagingFactory>> {
            let Ok(mut guard) = slot.try_borrow_mut() else {
                return Ok(None);
            };
            let needs_init = guard
                .as_ref()
                .is_none_or(|entry| entry.generation != generation);
            if needs_init {
                *guard = None;
                // SAFETY: The enclosing GPUI-owned COM apartment stays initialized until it exits
                // and drops `CACHED_WIC_FACTORY`.
                let factory: IWICImagingFactory = unsafe {
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?
                };
                *guard = Some(CachedWicFactory {
                    factory,
                    generation,
                });
            }
            Ok(Some(
                guard.as_ref().expect("just initialized").factory.clone(),
            ))
        });

        if let Ok(Ok(Some(factory))) = cached {
            return f(&factory);
        }
    }

    // Keep `_com` first so the temporary factory drops before `CoUninitialize`.
    let _com = ensure_com_apartment()?;
    // SAFETY: COM is initialized on this thread for the duration of this call.
    let factory: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
    f(&factory)
}

/// The first frame of an image, in straight BGRA.
pub(crate) struct Frame {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl Frame {
    fn validated_layout(&self) -> Result<(u32, usize)> {
        ensure!(
            self.width > 0 && self.height > 0,
            "clipboard image has empty dimensions"
        );
        let stride = self
            .width
            .checked_mul(4)
            .context("clipboard image stride overflow")?;
        let required = u64::from(stride)
            .checked_mul(u64::from(self.height))
            .context("clipboard image byte size overflow")?;
        let required = usize::try_from(required).context("clipboard image byte size overflow")?;
        ensure!(
            self.bgra.len() >= required,
            "clipboard image buffer is shorter than its dimensions"
        );
        Ok((stride, required))
    }
}

/// An image decoded or scaled in premultiplied BGRA.
pub(crate) struct PremultipliedFrame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pbgra: Vec<u8>,
}

pub(crate) fn ensure_com_apartment() -> Result<Option<ComApartment>> {
    // Use STA so uninitializing on return never tears down the process-wide MTA that WinRT
    // `FactoryCache` statics (such as `GlobalizationPreferences::Languages`) may be using.
    match ComApartment::new(COINIT_APARTMENTTHREADED) {
        Ok(apartment) => Ok(Some(apartment)),
        Err(error) if error.code() == RPC_E_CHANGED_MODE => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Decodes the first frame of a color glyph image (`PNG`, `JPEG`, `TIFF`) as premultiplied BGRA,
/// optionally scaling it to `target_size` in premultiplied space so transparent edges avoid halos.
pub(crate) fn decode_first_frame_pbgra(
    bytes: &[u8],
    target_size: Option<(u32, u32)>,
    max_bytes: u64,
    max_dim: u32,
) -> Result<PremultipliedFrame> {
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= max_bytes && u32::try_from(bytes.len()).is_ok(),
        "invalid glyph bitmap length"
    );

    with_wic_factory(|factory| {
        // SAFETY: `with_wic_factory` guarantees COM is initialized and `factory` belongs to this
        // thread's apartment. `SHCreateMemStream` copies the bounded input, and the stream
        // outlives its decoder.
        unsafe {
            let input =
                SHCreateMemStream(Some(bytes)).context("creating WIC glyph input stream")?;
            let decoder = factory.CreateDecoderFromStream(
                &input,
                ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height)?;
            let info: IWICPixelFormatInfo = factory
                .CreateComponentInfo(&frame.GetPixelFormat()?)?
                .cast()?;
            let pixel_bytes = info.GetBitsPerPixel()?.div_ceil(8).max(4);
            ensure!(
                width > 0
                    && height > 0
                    && width <= max_dim
                    && height <= max_dim
                    && u64::from(width) * u64::from(height) <= max_bytes / u64::from(pixel_bytes),
                "glyph bitmap exceeds the decode limit"
            );

            let transform = orientation(&frame);
            if transform.0 & WICBitmapTransformRotate90.0 != 0 {
                (width, height) = (height, width);
            }
            let mut source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, &frame)?;
            if transform != WICBitmapTransformRotate0 {
                source = transformed(factory, &source, transform)?;
            }
            let (out_width, out_height) = match target_size {
                Some((target_width, target_height))
                    if (target_width, target_height) != (width, height) =>
                {
                    source = scale_bitmap_source(
                        factory,
                        &source,
                        (width, height),
                        (target_width, target_height),
                        max_dim,
                        max_bytes,
                    )?;
                    (target_width, target_height)
                }
                _ => (width, height),
            };
            copy_pbgra_frame(&source, out_width, out_height, max_bytes)
        }
    })
}

/// Scales a tightly packed premultiplied BGRA bitmap to `(target_width, target_height)`.
pub(crate) fn scale_pbgra(
    src_width: u32,
    src_height: u32,
    src_pbgra: &[u8],
    target_width: u32,
    target_height: u32,
    max_dim: u32,
    max_bytes: u64,
) -> Result<PremultipliedFrame> {
    let src_stride = src_width
        .checked_mul(4)
        .context("glyph bitmap stride overflow")?;
    let required = u64::from(src_stride)
        .checked_mul(u64::from(src_height))
        .context("glyph bitmap size overflow")?;
    ensure!(
        src_width > 0
            && src_height > 0
            && src_width <= max_dim
            && src_height <= max_dim
            && required <= max_bytes
            && src_pbgra.len() as u64 >= required,
        "invalid source glyph bitmap dimensions"
    );

    with_wic_factory(|factory| {
        // SAFETY: `with_wic_factory` guarantees COM is initialized and `factory` belongs to this
        // thread's apartment. `src_pbgra` outlives the WIC bitmap and scaler created below.
        unsafe {
            let source: IWICBitmapSource = factory
                .CreateBitmapFromMemory(
                    src_width,
                    src_height,
                    &GUID_WICPixelFormat32bppPBGRA,
                    src_stride,
                    &src_pbgra[..required as usize],
                )?
                .cast()?;
            let scaled = scale_bitmap_source(
                factory,
                &source,
                (src_width, src_height),
                (target_width, target_height),
                max_dim,
                max_bytes,
            )?;
            copy_pbgra_frame(&scaled, target_width, target_height, max_bytes)
        }
    })
}

/// # Safety
/// `factory` and `source` must belong to the calling thread's COM apartment.
unsafe fn scale_bitmap_source(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    (src_width, src_height): (u32, u32),
    (target_width, target_height): (u32, u32),
    max_dim: u32,
    max_bytes: u64,
) -> Result<IWICBitmapSource> {
    let area = u64::from(target_width)
        .checked_mul(u64::from(target_height))
        .context("scaled glyph bitmap area overflow")?;
    ensure!(
        target_width > 0
            && target_height > 0
            && target_width <= max_dim
            && target_height <= max_dim
            && area <= max_bytes / 4,
        "scaled glyph bitmap exceeds the decode limit"
    );
    let mode = if target_width < src_width || target_height < src_height {
        WICBitmapInterpolationModeFant
    } else {
        WICBitmapInterpolationModeHighQualityCubic
    };
    // SAFETY: Caller guarantees `factory` and `source` belong to the current COM apartment.
    unsafe {
        let scaler = factory.CreateBitmapScaler()?;
        scaler.Initialize(source, target_width, target_height, mode)?;
        Ok(scaler.cast()?)
    }
}

/// # Safety
/// `source` must be a valid `32bppPBGRA` bitmap with dimensions at least `(width, height)` in the
/// current COM apartment.
pub(crate) unsafe fn copy_pbgra_frame(
    source: &IWICBitmapSource,
    width: u32,
    height: u32,
    max_bytes: u64,
) -> Result<PremultipliedFrame> {
    let stride = width
        .checked_mul(4)
        .context("glyph bitmap stride overflow")?;
    let total = u64::from(stride)
        .checked_mul(u64::from(height))
        .context("glyph bitmap size overflow")?;
    ensure!(total <= max_bytes, "glyph bitmap exceeds the decode limit");
    let rect = WICRect {
        X: 0,
        Y: 0,
        Width: i32::try_from(width).context("glyph bitmap width overflows i32")?,
        Height: i32::try_from(height).context("glyph bitmap height overflows i32")?,
    };
    let mut pbgra = vec![0u8; usize::try_from(total)?];
    // SAFETY: Caller guarantees `source` has at least `width x height` pixels in `32bppPBGRA`,
    // and `pbgra` has exact capacity `stride * height`.
    unsafe { source.CopyPixels(&rect, stride, &mut pbgra)? };
    Ok(PremultipliedFrame {
        width,
        height,
        pbgra,
    })
}

/// Decodes the first frame with the WIC codecs installed on this machine.
pub(crate) fn decode_first_frame(bytes: &[u8], limits: ImageDecodeLimits) -> Result<Frame> {
    let ImageDecodeLimits {
        max_image_bytes,
        max_frame_bytes,
        max_retained_animation_bytes: _,
    } = limits;
    ensure!(
        !bytes.is_empty()
            && bytes.len() as u64 <= max_image_bytes
            && u32::try_from(bytes.len()).is_ok(),
        "invalid clipboard image length"
    );

    // Keep `_com` first so all COM objects drop before `CoUninitialize`.
    let _com = ensure_com_apartment()?;
    // SAFETY: COM is initialized on this thread for the duration of this call, and all COM
    // objects remain local to this apartment. `SHCreateMemStream` copies the bounded input, and
    // the stream outlives its codec. A null vendor pointer allows WIC codec selection.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let input = SHCreateMemStream(Some(bytes)).context("creating WIC input stream")?;
        let decoder =
            factory.CreateDecoderFromStream(&input, ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let frame = decoder.GetFrame(0)?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        let gif = decoder.GetContainerFormat()? == GUID_ContainerFormatGif;
        let limit = if gif || decoder.GetFrameCount()? > 1 {
            max_frame_bytes
        } else {
            max_image_bytes
        };
        let info: IWICPixelFormatInfo = factory
            .CreateComponentInfo(&frame.GetPixelFormat()?)?
            .cast()?;
        let pixel_bytes = info.GetBitsPerPixel()?.div_ceil(8).max(4);
        ensure!(
            width > 0
                && height > 0
                && u64::from(width) * u64::from(height) <= limit / u64::from(pixel_bytes),
            "clipboard image exceeds the decode limit"
        );

        let transform = orientation(&frame);
        if transform.0 & WICBitmapTransformRotate90.0 != 0 {
            (width, height) = (height, width);
        }
        let (canvas_width, canvas_height, left, top) = if gif {
            let screen = decoder.GetMetadataQueryReader()?;
            let descriptor = frame.GetMetadataQueryReader()?;
            (
                gif_field(&screen, w!("/logscrdesc/Width"))?,
                gif_field(&screen, w!("/logscrdesc/Height"))?,
                gif_field(&descriptor, w!("/imgdesc/Left"))?,
                gif_field(&descriptor, w!("/imgdesc/Top"))?,
            )
        } else {
            (width, height, 0, 0)
        };
        ensure!(
            canvas_width > 0
                && canvas_height > 0
                && left <= canvas_width
                && width <= canvas_width - left
                && top <= canvas_height
                && height <= canvas_height - top,
            "invalid GIF frame bounds"
        );
        let stride = canvas_width
            .checked_mul(4)
            .context("clipboard canvas stride overflow")?;
        let total = u64::from(stride)
            .checked_mul(u64::from(canvas_height))
            .context("clipboard canvas size overflow")?;
        ensure!(total <= limit, "clipboard canvas exceeds the decode limit");
        let total = usize::try_from(total).context("clipboard canvas size overflow")?;
        let row_offset = usize::try_from(top)
            .ok()
            .and_then(|top| top.checked_mul(stride as usize))
            .context("clipboard canvas offset overflow")?;
        let col_offset = usize::try_from(left)
            .ok()
            .and_then(|left| left.checked_mul(4))
            .context("clipboard canvas offset overflow")?;
        let offset = row_offset
            .checked_add(col_offset)
            .context("clipboard canvas offset overflow")?;
        ensure!(offset <= total, "invalid GIF frame offset");

        let mut source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
        if transform != WICBitmapTransformRotate0 {
            source = transformed(&factory, &source, transform)?;
        }
        // The validated frame fits in the transparent canvas from (left, top) through its
        // final row.
        let mut bgra = vec![0; total];
        source.CopyPixels(ptr::null(), stride, &mut bgra[offset..])?;
        Ok(Frame {
            width: canvas_width,
            height: canvas_height,
            bgra,
        })
    }
}

/// How to turn the stored pixels the way the image is shown. Cameras and phones save photos as the
/// sensor sees them and only note how they were held.
fn orientation(frame: &IWICBitmapFrameDecode) -> WICBitmapTransformOptions {
    // SAFETY: The query is a static, null-terminated string, and the initialized output is
    // cleared by PROPVARIANT's destructor.
    let value = unsafe {
        frame.GetMetadataQueryReader().and_then(|reader| {
            let mut value = PROPVARIANT::default();
            reader.GetMetadataByName(w!("System.Photo.Orientation"), &mut value)?;
            u16::try_from(&value)
        })
    };
    // WIC flips before it rotates.
    let flipped = |rotation: WICBitmapTransformOptions| {
        WICBitmapTransformOptions(rotation.0 | WICBitmapTransformFlipHorizontal.0)
    };
    match value {
        Ok(2) => WICBitmapTransformFlipHorizontal,
        Ok(3) => WICBitmapTransformRotate180,
        Ok(4) => WICBitmapTransformFlipVertical,
        Ok(5) => flipped(WICBitmapTransformRotate270),
        Ok(6) => WICBitmapTransformRotate90,
        Ok(7) => flipped(WICBitmapTransformRotate90),
        Ok(8) => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    }
}

fn transformed(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    transform: WICBitmapTransformOptions,
) -> Result<IWICBitmapSource> {
    // SAFETY: The objects belong to the calling apartment, and each one holds its source.
    unsafe {
        // A rotation reads columns, for which a JPEG would be decoded over and over.
        let pixels = factory.CreateBitmapFromSource(source, WICBitmapCacheOnLoad)?;
        let rotator = factory.CreateBitmapFlipRotator()?;
        rotator.Initialize(&pixels, transform)?;
        Ok(rotator.cast()?)
    }
}

/// Encodes a frame with the PNG codec that is part of WIC.
pub(crate) fn encode_png(frame: &Frame, limits: ImageDecodeLimits) -> Result<Vec<u8>> {
    let (stride, required) = frame.validated_layout()?;
    ensure!(
        required as u64 <= limits.max_image_bytes,
        "clipboard image exceeds the encode limit"
    );

    // Keep `_com` first so all COM objects drop before `CoUninitialize`.
    let _com = ensure_com_apartment()?;
    // SAFETY: COM is initialized on this thread for the duration of this call. The pixels
    // outlive the encoder and cover `frame.height` rows of `stride` bytes.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let output = SHCreateMemStream(None).context("creating PNG output stream")?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, ptr::null())?;
        encoder.Initialize(&output, WICBitmapEncoderNoCache)?;
        let mut destination = None;
        encoder.CreateNewFrame(&mut destination, ptr::null_mut())?;
        let destination = destination.context("missing WIC encoder frame")?;
        destination.Initialize(None)?;
        destination.SetSize(frame.width, frame.height)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        destination.SetPixelFormat(&mut format)?;
        ensure!(
            format == GUID_WICPixelFormat32bppBGRA,
            "PNG encoder rejected BGRA"
        );

        destination.WritePixels(frame.height, stride, &frame.bgra[..required])?;
        destination.Commit()?;
        encoder.Commit()?;

        let len = IStream_Size(&output)?;
        ensure!(
            len > 0 && len <= limits.max_image_bytes,
            "invalid clipboard PNG length"
        );
        let len = u32::try_from(len)?;
        IStream_Reset(&output)?;
        let mut png = vec![0; len as usize];
        // SAFETY: IStream_Read writes exactly `len` bytes or fails, and does
        // not retain the pointer to the writable vector.
        IStream_Read(&output, png.as_mut_ptr().cast(), len)?;
        Ok(png)
    }
}

/// Encodes a frame as `CF_DIB`: a header and the rows from bottom to top.
///
/// Programs that read only bitmaps ignore transparency, so the frame is put on white.
pub(crate) fn encode_dib(frame: &Frame, limits: ImageDecodeLimits) -> Result<Vec<u8>> {
    const HEADER_SIZE: u32 = 40;
    const PLANES_AND_BIT_COUNT: u32 = 1 | 32 << 16;

    let (stride, required) = frame.validated_layout()?;
    ensure!(
        i32::try_from(frame.width).is_ok() && i32::try_from(frame.height).is_ok(),
        "clipboard DIB dimensions exceed signed 32-bit range"
    );
    let total_len = (HEADER_SIZE as usize)
        .checked_add(required)
        .context("clipboard DIB size overflow")?;
    ensure!(
        total_len as u64 <= limits.max_image_bytes && u32::try_from(total_len).is_ok(),
        "clipboard DIB exceeds the encode limit"
    );

    let mut header = [0; HEADER_SIZE as usize / 4];
    header[..4].copy_from_slice(&[HEADER_SIZE, frame.width, frame.height, PLANES_AND_BIT_COUNT]);
    let mut dib = Vec::with_capacity(total_len);
    dib.extend(header.into_iter().flat_map(u32::to_le_bytes));
    for row in frame.bgra[..required].chunks_exact(stride as usize).rev() {
        dib.extend_from_slice(row);
    }
    let (pixels, _) = dib[HEADER_SIZE as usize..].as_chunks_mut();
    for [b, g, r, a] in pixels {
        let alpha = u32::from(*a);
        if alpha < 255 {
            for color in [b, g, r] {
                *color = ((u32::from(*color) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
            }
            *a = 255;
        }
    }
    Ok(dib)
}

/// # Safety
/// `name` must point to a null-terminated UTF-16 metadata query for the call.
unsafe fn gif_field(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Result<u32> {
    let mut value = PROPVARIANT::default();
    // SAFETY: The caller supplies a static, null-terminated WIC query. The
    // initialized output is cleared by PROPVARIANT's destructor.
    unsafe { reader.GetMetadataByName(name, &mut value)? };
    Ok(u32::try_from(&value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_dib_and_png_reject_empty_truncated_and_overflowing_frames() {
        let limits = ImageDecodeLimits::default();
        for frame in [
            Frame {
                width: 0,
                height: 1,
                bgra: Vec::new(),
            },
            Frame {
                width: 1,
                height: 0,
                bgra: Vec::new(),
            },
            Frame {
                width: u32::MAX,
                height: 1,
                bgra: Vec::new(),
            },
            Frame {
                width: (i32::MAX as u32) + 1,
                height: 1,
                bgra: Vec::new(),
            },
            Frame {
                width: 2,
                height: 2,
                bgra: vec![0; 15],
            },
        ] {
            assert!(encode_dib(&frame, limits).is_err());
            assert!(encode_png(&frame, limits).is_err());
        }

        let valid = Frame {
            width: 1,
            height: 1,
            bgra: vec![10, 20, 30, 255, 99, 99],
        };
        let tight_limits = ImageDecodeLimits {
            max_image_bytes: 43,
            max_frame_bytes: 43,
            ..Default::default()
        };
        assert!(encode_dib(&valid, tight_limits).is_err());

        let exact_limits = ImageDecodeLimits {
            max_image_bytes: 44,
            max_frame_bytes: 44,
            ..Default::default()
        };
        let dib = encode_dib(&valid, exact_limits).unwrap();
        assert_eq!(dib.len(), 44);
        assert_eq!(&dib[40..44], &[10, 20, 30, 255]);
    }

    #[test]
    fn decode_and_encode_work_without_preinitialized_com_on_worker_thread() {
        const GIF_1X1: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\x10\x20\x30\0\0\0\
            \x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b";
        let result = std::thread::spawn(|| -> Result<(Vec<u8>, Vec<u8>)> {
            let limits = ImageDecodeLimits::default();
            let frame = decode_first_frame(GIF_1X1, limits)?;
            let png = encode_png(&frame, limits)?;
            let dib = encode_dib(&frame, limits)?;
            Ok((png, dib))
        })
        .join()
        .expect("worker thread panicked")
        .expect("WIC decode/encode should initialize COM when needed");

        assert!(!result.0.is_empty());
        assert_eq!(result.1.len(), 44);
    }
}
