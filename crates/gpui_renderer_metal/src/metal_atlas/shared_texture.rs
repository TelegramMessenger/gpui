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
    const ALPHA_MASK: u32 = u32::from_ne_bytes([0, 0, 0, u8::MAX]);
    let (blocks, tail) = pixels.as_chunks::<128>();
    // Accumulating 128-byte blocks with contiguous bitwise AND avoids stride-4 lane gathers so the
    // loop vectorizes to wide SIMD loads/ANDs, while checking each 2 KiB group keeps early exit on
    // translucent images.
    let opaque_blocks = blocks.chunks(16).all(|group| {
        let mut acc = [u8::MAX; 128];
        for block in group {
            for (dst, &src) in acc.iter_mut().zip(block) {
                *dst &= src;
            }
        }
        acc.as_chunks::<4>()
            .0
            .iter()
            .fold(u32::MAX, |alpha, &pixel| alpha & u32::from_ne_bytes(pixel))
            & ALPHA_MASK
            == ALPHA_MASK
    });
    opaque_blocks
        && tail
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == u8::MAX)
}

#[cfg(test)]
mod tests {
    use super::is_opaque;

    fn reference_is_opaque(pixels: &[u8]) -> bool {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == u8::MAX)
    }

    fn make_opaque_bytes(len: usize) -> Vec<u8> {
        (0..len)
            .map(|index| {
                if index % 4 == 3 {
                    u8::MAX
                } else {
                    // Exercise zero and varied non-255 values in B, G, R channels.
                    ((index.wrapping_mul(37)) & 0xfe) as u8
                }
            })
            .collect()
    }

    #[test]
    fn is_opaque_matches_pixel_scan_across_lengths_alignments_and_bits() {
        let lengths = [
            0, 1, 2, 3, 4, 5, 7, 8, 15, 16, 63, 64, 65, 124, 127, 128, 129, 132, 255, 256, 2044,
            2048, 2052, 2176, 4096, 4227,
        ];
        for len in lengths {
            let mut bytes = make_opaque_bytes(len);
            assert!(is_opaque(&bytes), "opaque len={len}");
            assert_eq!(is_opaque(&bytes), reference_is_opaque(&bytes));

            // Trailing incomplete pixel bytes must be ignored just like `as_chunks::<4>()`.
            let rem = len % 4;
            if rem != 0 {
                for slot in &mut bytes[len - rem..] {
                    *slot = 0;
                }
                assert!(is_opaque(&bytes), "trailing bytes ignored len={len}");
            }
        }

        // Flip every single bit of alpha across block, group, and tail boundaries.
        for len in [4, 128, 132, 2048, 2052, 4227] {
            let pixel_count = len / 4;
            let mut positions = vec![0, pixel_count - 1];
            for candidate in [1, 15, 31, 32, 63, 64, 511, 512, 543, 544, 1023, 1024] {
                if candidate < pixel_count {
                    positions.push(candidate);
                }
            }
            for pos in positions {
                for bit in 0..8 {
                    let mut bytes = make_opaque_bytes(len);
                    bytes[pos * 4 + 3] = !(1u8 << bit);
                    assert!(
                        !is_opaque(&bytes),
                        "expected false for len={len} pos={pos} bit={bit}"
                    );
                }
            }
        }

        // Unaligned starting pointers (offsets 1, 2, 3).
        for offset in 1..4 {
            let mut buf = vec![0u8; offset + 4227];
            buf[offset..].copy_from_slice(&make_opaque_bytes(4227));
            assert!(
                is_opaque(&buf[offset..]),
                "unaligned opaque offset={offset}"
            );
            for pos in [0, 31, 511, 512, 4227 / 4 - 1] {
                let mut translucent = buf.clone();
                translucent[offset + pos * 4 + 3] = 254;
                assert!(
                    !is_opaque(&translucent[offset..]),
                    "unaligned translucent offset={offset} pos={pos}"
                );
            }
        }

        // Deterministic randomized parity across varied sizes and sparse non-opaque pixels.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let len = (next() % 5000) as usize;
            let mut bytes = make_opaque_bytes(len);
            if len >= 4 && next() % 2 == 0 {
                let pos = (next() as usize) % (len / 4);
                bytes[pos * 4 + 3] = (next() % 255) as u8;
            }
            assert_eq!(
                is_opaque(&bytes),
                reference_is_opaque(&bytes),
                "randomized parity len={len}"
            );
        }
    }
}
