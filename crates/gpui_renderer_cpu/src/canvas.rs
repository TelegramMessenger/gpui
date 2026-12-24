use crate::DamageRegion;
use gpui::{DevicePixels, Size, size};

/// The memory a frame is drawn into.
///
/// Every pixel is one `0xAARRGGBB` value with premultiplied color, which is what X11 and Wayland
/// call `ARGB8888` on little-endian machines. An opaque window ignores the alpha channel.
pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
}

impl<'a> Canvas<'a> {
    /// Wraps rows of `width` pixels without gaps between them, from top to bottom.
    ///
    /// Panics if `pixels` doesn't hold exactly `width * height` of them.
    pub fn new(pixels: &'a mut [u32], width: usize, height: usize) -> Self {
        assert_eq!(
            pixels.len(),
            width * height,
            "the canvas has the wrong number of pixels"
        );
        Self {
            pixels,
            width,
            height,
        }
    }

    /// The size in device pixels.
    pub fn size(&self) -> Size<DevicePixels> {
        size(
            DevicePixels(self.width as i32),
            DevicePixels(self.height as i32),
        )
    }

    /// The pixels of `area` as rows, each with its number.
    pub(crate) fn rows(&mut self, area: DamageRegion) -> impl Iterator<Item = (i32, &mut [u32])> {
        let columns = area.left as usize..area.right as usize;
        let rows = (area.bottom - area.top).max(0) as usize;
        self.pixels
            .chunks_exact_mut(self.width.max(1))
            .skip(area.top as usize)
            .take(rows)
            .zip(area.top..)
            .map(move |(row, y)| (y, &mut row[columns.clone()]))
    }

    /// How many pixels a row is after the one above it.
    pub(crate) fn stride(&self) -> usize {
        self.width
    }

    /// All pixels from one on, to the right and in the rows below.
    pub(crate) fn pixels_from(&mut self, x: i32, y: i32) -> &mut [u32] {
        &mut self.pixels[y as usize * self.width + x as usize..]
    }
}
