use anyhow::{Context as _, Result, ensure};
use gpui::ImageDecodeLimits;
use std::ptr;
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
            WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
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

/// The first frame of an image, in straight BGRA.
pub(crate) struct Frame {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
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

    // Keep `_com` first so all COM objects drop before `CoUninitialize`.
    let _com = ensure_com_apartment()?;
    // SAFETY: COM is initialized on this thread for the duration of this call, and all COM
    // objects remain local to this apartment. `SHCreateMemStream` copies the bounded input, and
    // the stream outlives its decoder.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let input = SHCreateMemStream(Some(bytes)).context("creating WIC glyph input stream")?;
        let decoder =
            factory.CreateDecoderFromStream(&input, ptr::null(), WICDecodeMetadataCacheOnDemand)?;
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
            source = transformed(&factory, &source, transform)?;
        }
        let (out_width, out_height) = match target_size {
            Some((target_width, target_height))
                if (target_width, target_height) != (width, height) =>
            {
                source = scale_bitmap_source(
                    &factory,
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

    // Keep `_com` first so all COM objects drop before `CoUninitialize`.
    let _com = ensure_com_apartment()?;
    // SAFETY: COM is initialized on this thread for the duration of this call. `src_pbgra`
    // outlives the WIC bitmap and scaler created below.
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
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
            &factory,
            &source,
            (src_width, src_height),
            (target_width, target_height),
            max_dim,
            max_bytes,
        )?;
        copy_pbgra_frame(&scaled, target_width, target_height, max_bytes)
    }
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
/// `source` must be a valid `32bppPBGRA` bitmap of dimensions `(width, height)` in the current
/// COM apartment.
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
    let mut pbgra = vec![0u8; usize::try_from(total)?];
    // SAFETY: Caller guarantees `source` is `width x height` in `32bppPBGRA`, and `pbgra` has
    // exact capacity `stride * height`.
    unsafe { source.CopyPixels(ptr::null(), stride, &mut pbgra)? };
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
    } = limits;
    ensure!(
        !bytes.is_empty()
            && bytes.len() as u64 <= max_image_bytes
            && u32::try_from(bytes.len()).is_ok(),
        "invalid clipboard image length"
    );

    // SAFETY: WindowsPlatform initializes OLE on the calling thread. All COM objects
    // stay in this apartment. SHCreateMemStream copies the bounded input, and the
    // stream outlives its codec. A null vendor pointer allows WIC codec selection.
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
            left <= canvas_width
                && width <= canvas_width - left
                && top <= canvas_height
                && height <= canvas_height - top,
            "invalid GIF frame bounds"
        );
        let area = u64::from(canvas_width) * u64::from(canvas_height);
        ensure!(
            area <= limit / 4,
            "clipboard canvas exceeds the decode limit"
        );

        let mut source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
        if transform != WICBitmapTransformRotate0 {
            source = transformed(&factory, &source, transform)?;
        }
        // The validated frame fits in the transparent canvas from (left, top) through its
        // final row.
        let mut bgra = vec![0; u32::try_from(area * 4)? as usize];
        let stride = canvas_width * 4;
        let offset = top * stride + left * 4;
        source.CopyPixels(ptr::null(), stride, &mut bgra[offset as usize..])?;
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
    // SAFETY: As in `decode_first_frame`. The pixels outlive the encoder.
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

        destination.WritePixels(frame.height, frame.width * 4, &frame.bgra)?;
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
pub(crate) fn encode_dib(frame: &Frame) -> Vec<u8> {
    const HEADER_SIZE: u32 = 40;
    const PLANES_AND_BIT_COUNT: u32 = 1 | 32 << 16;

    let mut header = [0; HEADER_SIZE as usize / 4];
    header[..4].copy_from_slice(&[HEADER_SIZE, frame.width, frame.height, PLANES_AND_BIT_COUNT]);
    let mut dib = Vec::with_capacity(HEADER_SIZE as usize + frame.bgra.len());
    dib.extend(header.into_iter().flat_map(u32::to_le_bytes));
    for row in frame.bgra.chunks_exact(frame.width as usize * 4).rev() {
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
    dib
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
