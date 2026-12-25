use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use gpui::{DevicePixels, Point, PolychromeSprite};

use super::{Tiles, index_of};
use crate::{
    DamageRegion,
    sample::{Position, Scaler, Tile},
};

// At most 4 MiB of pixels per atlas. Bands of a frame can use the same picture.
const SLOTS: usize = 64;
const SIDE: usize = 128;

#[derive(Default)]
pub(super) struct Thumbnails {
    pub(super) frame: u64,
    slots: OnceLock<Box<[Mutex<Option<Entry>>]>>,
}

struct Entry {
    index: usize,
    size: [usize; 2],
    first_frame: u64,
    pixels: Option<Arc<Vec<u32>>>,
}

impl Thumbnails {
    pub(super) fn remove(&mut self, origin: Point<DevicePixels>) {
        if let Some(slots) = self.slots.get_mut() {
            let index = index_of(origin);
            let slot = slots[index % SLOTS]
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            if slot.as_ref().is_some_and(|entry| entry.index == index) {
                *slot = None;
            }
        }
    }

    pub(super) fn bytes(&self) -> usize {
        let Some(slots) = self.slots.get() else {
            return 0;
        };
        slots
            .iter()
            .filter_map(|slot| {
                let slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
                Some(size_of_val(slot.as_ref()?.pixels.as_ref()?.as_slice()))
            })
            .sum()
    }
}

impl Tiles<'_> {
    /// Only a whole-pixel translation leaves every sample at the same position in the source.
    pub(crate) fn thumbnail(
        self,
        sprite: &PolychromeSprite,
        tile: Tile<'_, u32>,
        area: DamageRegion,
    ) -> Option<Arc<Vec<u32>>> {
        let bounds = sprite.bounds;
        let width = bounds.size.width.as_f32();
        let height = bounds.size.height.as_f32();
        if sprite.tile.padding != 0
            || !(1.0..=SIDE as f32).contains(&width)
            || !(1.0..=SIDE as f32).contains(&height)
            || width >= tile.width as f32
            || height >= tile.height as f32
            || width.fract() != 0.0
            || height.fract() != 0.0
            || [bounds.origin.x, bounds.origin.y].iter().any(|value| {
                let value = value.as_f32();
                value.fract() != 0.0 || value.abs() > (1 << 22) as f32
            })
        {
            return None;
        }
        // A moving crop often repeats just long enough to store a picture it won't use.
        let index = index_of(sprite.tile.bounds.origin);
        let stored = self.0.polychrome.tiles.get(index)?.as_ref()?;
        if tile.width != stored.width || tile.height != stored.height {
            return None;
        }
        let size = [width as usize, height as usize];
        let thumbnails = &self.0.thumbnails;
        let slots = thumbnails
            .slots
            .get_or_init(|| std::iter::repeat_with(Mutex::default).take(SLOTS).collect());
        let mut slot = slots[index % SLOTS]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = slot.as_mut()
            && entry.index == index
            && entry.size == size
        {
            if let Some(pixels) = &entry.pixels {
                return Some(pixels.clone());
            }
            // Several bands of one frame can ask for the same picture during a zoom.
            if thumbnails.frame.wrapping_sub(entry.first_frame) != 1 {
                entry.first_frame = thumbnails.frame;
                return None;
            }
            // Don't scale a whole picture to repair a small part of a frame.
            if (area.right - area.left) * (area.bottom - area.top) * 4 < (width * height) as i32 {
                return None;
            }
            let [w, h] = size;
            let mut scaler = Scaler::new(
                Position::along(0..w as i32, 0., width, tile.width),
                tile.width,
            );
            let mut pixels = vec![0; w * h];
            let rows = Position::along(0..h as i32, 0., height, tile.height);
            for (row, y) in pixels.chunks_exact_mut(w).zip(rows) {
                scaler.sample_row(&tile, y, row);
            }
            let pixels = Arc::new(pixels);
            entry.pixels = Some(pixels.clone());
            return Some(pixels);
        }
        // Wait for a second use. A single video frame or a changing zoom need no copy.
        *slot = Some(Entry {
            index,
            size,
            first_frame: thumbnails.frame,
            pixels: None,
        });
        None
    }
}
