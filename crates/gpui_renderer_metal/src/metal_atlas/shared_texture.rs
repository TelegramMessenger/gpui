use std::{ffi::c_void, ptr::NonNull, sync::Arc};

use block2::RcBlock;
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSPageSize;
use objc2_metal::{MTLBuffer, MTLDevice, MTLResourceOptions, MTLTexture, MTLTextureDescriptor};

/// A texture that reads `pixels` where they are and keeps them alive for as long as Metal needs
/// them, or `None` if their rows aren't aligned as the GPU requires.
pub(super) fn shared_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    descriptor: &MTLTextureDescriptor,
    pixels: &Arc<Vec<u8>>,
) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    let alignment = device.minimumLinearTextureAlignmentForPixelFormat(descriptor.pixelFormat());
    let row_bytes = descriptor.width() * 4;
    let page_size = NSPageSize();
    // A buffer consists of whole pages, so it starts and ends up to a page outside of the pixels.
    let offset = pixels.as_ptr().addr() % page_size;
    if !row_bytes.is_multiple_of(alignment)
        || !offset.is_multiple_of(alignment)
        || row_bytes * descriptor.height() > pixels.len()
    {
        return None;
    }
    let length = (offset + pixels.len()).next_multiple_of(page_size);
    if length > device.maxBufferLength() {
        return None;
    }
    let first_page = NonNull::new(pixels.as_ptr().cast_mut().wrapping_sub(offset))?;
    let owner = pixels.clone();
    let release = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
        // The block owns the pixels. Metal drops it with the buffer, after the last frame that
        // reads from it.
        let _ = &owner;
    });
    // SAFETY: Every page of the buffer holds some of the pixels, so it stays mapped while `release`
    // owns them. The GPU only reads from the texture below, which lies within the pixels, and
    // nothing writes to pixels in an `Arc` with several owners. Dropping them is allowed on
    // the thread that Metal releases the buffer on.
    let buffer = unsafe {
        device.newBufferWithBytesNoCopy_length_options_deallocator(
            first_page.cast(),
            length,
            MTLResourceOptions::StorageModeShared,
            Some(&release),
        )
    }?;
    buffer.newTextureWithDescriptor_offset_bytesPerRow(descriptor, offset, row_bytes)
}

pub(super) fn is_opaque(pixels: &[u8]) -> bool {
    // Checking whole blocks keeps the loop vectorized.
    pixels
        .as_chunks::<4>()
        .0
        .chunks(128)
        .all(|block| block.iter().fold(u8::MAX, |alpha, pixel| alpha & pixel[3]) == u8::MAX)
}
