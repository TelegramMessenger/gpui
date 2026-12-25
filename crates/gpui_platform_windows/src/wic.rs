use anyhow::{Context as _, Result, ensure};
use gpui::ImageDecodeLimits;
use std::ptr;
use windows::{
    Win32::{
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatGif, GUID_ContainerFormatPng,
            GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameDecode, IWICBitmapSource,
            IWICImagingFactory, IWICMetadataQueryReader, IWICPixelFormatInfo, WICBitmapCacheOnLoad,
            WICBitmapEncoderNoCache, WICBitmapTransformFlipHorizontal,
            WICBitmapTransformFlipVertical, WICBitmapTransformOptions, WICBitmapTransformRotate0,
            WICBitmapTransformRotate90, WICBitmapTransformRotate180, WICBitmapTransformRotate270,
            WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, StructuredStorage::PROPVARIANT},
        UI::Shell::{IStream_Read, IStream_Reset, IStream_Size, SHCreateMemStream},
    },
    core::{Interface as _, PCWSTR, w},
};

/// The first frame of an image, in straight BGRA.
pub(crate) struct Frame {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl Frame {
    /// Returns whether any pixel in this frame is transparent or semi-transparent.
    pub(crate) fn has_transparency(&self) -> bool {
        let (pixels, _) = self.bgra.as_chunks::<4>();
        pixels.iter().any(|[_, _, _, a]| *a < 255)
    }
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

/// Encodes a frame as `CF_DIBV5`: a 124-byte `BITMAPV5HEADER` and straight BGRA rows from
/// bottom to top, preserving alpha transparency.
pub(crate) fn encode_dibv5(frame: &Frame) -> Vec<u8> {
    const HEADER_SIZE: u32 = 124;
    const PLANES_AND_BIT_COUNT: u32 = 1 | 32 << 16;
    const BI_BITFIELDS: u32 = 3;
    const LCS_SRGB: u32 = 0x7352_4742;
    const LCS_GM_IMAGES: u32 = 4;

    let mut header = [0u32; HEADER_SIZE as usize / 4];
    header[0] = HEADER_SIZE;
    header[1] = frame.width;
    header[2] = frame.height;
    header[3] = PLANES_AND_BIT_COUNT;
    header[4] = BI_BITFIELDS;
    header[5] = frame.bgra.len() as u32;
    header[10] = 0x00FF_0000; // bV5RedMask
    header[11] = 0x0000_FF00; // bV5GreenMask
    header[12] = 0x0000_00FF; // bV5BlueMask
    header[13] = 0xFF00_0000; // bV5AlphaMask
    header[14] = LCS_SRGB; // bV5CSType
    header[27] = LCS_GM_IMAGES; // bV5Intent

    let mut dib = Vec::with_capacity(HEADER_SIZE as usize + frame.bgra.len());
    dib.extend(header.into_iter().flat_map(u32::to_le_bytes));
    for row in frame.bgra.chunks_exact(frame.width as usize * 4).rev() {
        dib.extend_from_slice(row);
    }
    dib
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
