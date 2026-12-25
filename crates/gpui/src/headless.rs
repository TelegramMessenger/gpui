use anyhow::{Context as _, Result, ensure};

use crate::{BgraImage, DevicePixels, Size};

/// Validates positive headless render target dimensions within `max_dimension`.
pub fn validate_render_target_size(
    size: Size<DevicePixels>,
    max_dimension: DevicePixels,
) -> Result<(u32, u32)> {
    ensure!(
        size.width.0 > 0 && size.height.0 > 0,
        "invalid headless render target size: {size:?}"
    );
    ensure!(
        max_dimension.0 > 0 && size.width <= max_dimension && size.height <= max_dimension,
        "headless render target size {size:?} exceeds maximum texture dimension {}",
        max_dimension.0
    );
    Ok((size.width.0 as u32, size.height.0 as u32))
}

/// Wraps BGRA readback bytes into a [`BgraImage`], unpremultiplying transparent targets.
pub fn bgra_image_from_readback(
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    opaque: bool,
) -> Result<BgraImage> {
    if opaque {
        BgraImage::from_bgra(width, height, pixels)
    } else {
        BgraImage::from_premultiplied_bgra(width, height, pixels)
    }
}

/// Row and staging-buffer geometry for copying a 4-byte-per-pixel render target back to CPU memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadbackLayout {
    /// Target width in device pixels.
    pub width: u32,
    /// Target height in device pixels.
    pub height: u32,
    /// Tightly packed bytes per row (`width * 4`).
    pub row_bytes: u32,
    /// Padded bytes per row aligned to the backend's copy stride.
    pub padded_row_bytes: u32,
}

impl ReadbackLayout {
    /// Computes aligned row strides for a `width × height` BGRA/RGBA render target.
    pub fn new(width: u32, height: u32, row_alignment: u32) -> Result<Self> {
        ensure!(
            width > 0 && height > 0,
            "empty render target readback: {width}x{height}"
        );
        ensure!(row_alignment > 0, "readback row alignment must be positive");
        let row_bytes = width.checked_mul(4).context("image row size overflowed")?;
        let padded_row_bytes = row_bytes
            .checked_next_multiple_of(row_alignment)
            .context("padded image row size overflowed")?;
        Ok(Self {
            width,
            height,
            row_bytes,
            padded_row_bytes,
        })
    }

    /// Total byte length of the tightly packed output image, checked against addressable memory.
    pub fn tight_byte_len(self) -> Result<usize> {
        let total = u64::from(self.row_bytes) * u64::from(self.height);
        Ok(isize::try_from(total).context("image size exceeds addressable memory")? as usize)
    }

    /// Padded staging buffer size in bytes for `row_count` rows.
    pub fn strip_byte_len(self, row_count: u32) -> Result<u64> {
        u64::from(self.padded_row_bytes)
            .checked_mul(u64::from(row_count))
            .context("readback buffer size overflowed")
    }

    /// Balanced strip height per staging transfer within `max_buffer_bytes`.
    pub fn rows_per_copy(self, max_buffer_bytes: u64) -> Result<u32> {
        let max_rows = max_buffer_bytes.min(isize::MAX as u64) / u64::from(self.padded_row_bytes);
        ensure!(
            max_rows > 0,
            "one padded row needs {} bytes, limit is {max_buffer_bytes}",
            self.padded_row_bytes
        );
        if max_rows >= u64::from(self.height) {
            return Ok(self.height);
        }
        let copies = self.height.div_ceil(max_rows as u32);
        Ok(self.height.div_ceil(copies))
    }

    /// Copies `row_count` padded rows from `src` into tightly packed rows in `dst`.
    pub fn append_rows(self, src: &[u8], row_count: u32, dst: &mut Vec<u8>) -> Result<()> {
        let required = self.strip_byte_len(row_count)?;
        ensure!(
            src.len() as u64 >= required,
            "readback buffer has {} bytes, expected at least {required}",
            src.len()
        );
        let src = &src[..required as usize];
        if self.row_bytes == self.padded_row_bytes {
            dst.extend_from_slice(src);
        } else {
            for line in src.chunks_exact(self.padded_row_bytes as usize) {
                dst.extend_from_slice(&line[..self.row_bytes as usize]);
            }
        }
        Ok(())
    }

    /// Converts RGBA8 pixels to BGRA8 in place by swapping red and blue channels.
    pub fn swap_red_and_blue(pixels: &mut [u8]) {
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::size;

    fn dsize(width: i32, height: i32) -> Size<DevicePixels> {
        size(DevicePixels(width), DevicePixels(height))
    }

    #[test]
    fn validate_render_target_size_enforces_positive_and_max_bounds() {
        let max = DevicePixels(4096);
        assert_eq!(
            validate_render_target_size(dsize(1, 1), max).unwrap(),
            (1, 1)
        );
        assert_eq!(
            validate_render_target_size(dsize(4096, 4096), max).unwrap(),
            (4096, 4096)
        );
        for (bad_size, limit) in [
            (dsize(0, 10), max),
            (dsize(10, 0), max),
            (dsize(-1, 10), max),
            (dsize(10, -1), max),
            (dsize(4097, 10), max),
            (dsize(10, 4097), max),
            (dsize(1, 1), DevicePixels(0)),
            (dsize(1, 1), DevicePixels(-4)),
        ] {
            assert!(
                validate_render_target_size(bad_size, limit).is_err(),
                "expected error for {bad_size:?} with limit {limit:?}"
            );
        }
    }

    #[test]
    fn bgra_image_from_readback_distinguishes_opaque_and_premultiplied() {
        let pixels = vec![10, 20, 30, 128];
        let opaque = bgra_image_from_readback(1, 1, pixels.clone(), true).unwrap();
        let transparent = bgra_image_from_readback(1, 1, pixels.clone(), false).unwrap();
        let expected_transparent =
            BgraImage::from_premultiplied_bgra(1, 1, pixels.clone()).unwrap();
        assert_eq!(opaque.as_bytes(), pixels);
        assert_eq!(transparent.as_bytes(), expected_transparent.as_bytes());
        assert_ne!(transparent.as_bytes(), opaque.as_bytes());
        assert!(bgra_image_from_readback(2, 1, pixels, true).is_err());
    }

    #[test]
    fn readback_layout_computes_alignment_balanced_strips_and_unpacks_rows() {
        assert!(ReadbackLayout::new(0, 4, 256).is_err());
        assert!(ReadbackLayout::new(4, 0, 256).is_err());
        assert!(ReadbackLayout::new(4, 4, 0).is_err());
        assert!(ReadbackLayout::new(u32::MAX, 1, 256).is_err());
        assert!(ReadbackLayout::new(u32::MAX / 4, 1, 256).is_err());

        let layout = ReadbackLayout::new(3, 5, 256).unwrap();
        assert_eq!(layout.row_bytes, 12);
        assert_eq!(layout.padded_row_bytes, 256);
        assert_eq!(layout.tight_byte_len().unwrap(), 60);
        assert_eq!(layout.strip_byte_len(2).unwrap(), 512);

        // Buffer too small for a single padded row fails.
        assert!(layout.rows_per_copy(255).is_err());
        // Whole image fits in one copy.
        assert_eq!(layout.rows_per_copy(5 * 256).unwrap(), 5);
        assert_eq!(layout.rows_per_copy(6 * 256).unwrap(), 5);
        // 5 rows with max 4 rows/copy needs 2 copies -> balanced 3 rows/copy (not 4 + 1).
        assert_eq!(layout.rows_per_copy(4 * 256).unwrap(), 3);
        // 5 rows with max 2 rows/copy needs 3 copies -> balanced 2 rows/copy.
        assert_eq!(layout.rows_per_copy(2 * 256).unwrap(), 2);
        // 5 rows with max 1 row/copy -> 1 row/copy.
        assert_eq!(layout.rows_per_copy(256).unwrap(), 1);

        // Padded row unpacking strips trailing bytes and checks input length.
        let mut padded = vec![0xEEu8; 2 * 256];
        for (i, slot) in padded[..12].iter_mut().enumerate() {
            *slot = i as u8 + 1;
        }
        for (i, slot) in padded[256..268].iter_mut().enumerate() {
            *slot = i as u8 + 101;
        }
        let mut out = Vec::new();
        assert!(layout.append_rows(&padded[..511], 2, &mut out).is_err());
        layout.append_rows(&padded, 2, &mut out).unwrap();
        let expected: Vec<u8> = (1..=12).chain(101..=112).collect();
        assert_eq!(out, expected);

        // Tightly aligned fast path (`row_bytes == padded_row_bytes`).
        let tight = ReadbackLayout::new(64, 2, 256).unwrap();
        assert_eq!(tight.row_bytes, tight.padded_row_bytes);
        let src: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
        let mut dst = Vec::new();
        tight.append_rows(&src, 2, &mut dst).unwrap();
        assert_eq!(dst, src);

        // RGBA <-> BGRA in-place swap preserves green and alpha.
        let mut rgba = vec![10, 20, 30, 40, 1, 2, 3, 255];
        ReadbackLayout::swap_red_and_blue(&mut rgba);
        assert_eq!(rgba, vec![30, 20, 10, 40, 3, 2, 1, 255]);
    }
}
