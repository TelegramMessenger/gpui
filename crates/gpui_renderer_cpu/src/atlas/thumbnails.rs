use std::sync::{
    Arc, Mutex, OnceLock, PoisonError,
    atomic::{AtomicUsize, Ordering},
};

use gpui::{DevicePixels, Point, PolychromeSprite};

use super::{Tiles, index_of};
use crate::{
    DamageRegion,
    sample::{Position, Scaler, Tile},
};

// At most 4 MiB of pixels per atlas. Bands of a frame can use the same picture.
const BUCKETS: usize = 32;
const SLOTS: usize = BUCKETS * 8;
const BUCKET_PIXELS: usize = 1024 * 1024 / BUCKETS;
type Bucket = [Option<Entry>; SLOTS / BUCKETS];
const SIDE: usize = 128;

#[derive(Default)]
pub(super) struct Thumbnails {
    pub(super) frame: u64,
    slots: OnceLock<Box<[Mutex<Bucket>]>>,
    retained_bytes: AtomicUsize,
}

struct Entry {
    index: usize,
    size: [usize; 2],
    last_frame: u64,
    pixels: Option<Arc<Vec<u32>>>,
}

impl Entry {
    fn area(&self) -> usize {
        self.size[0] * self.size[1]
    }

    fn bytes(&self) -> usize {
        self.pixels
            .as_ref()
            .map_or(0, |pixels| size_of_val(pixels.as_slice()))
    }
}

impl Thumbnails {
    pub(super) fn remove(&mut self, origin: Point<DevicePixels>) {
        if let Some(slots) = self.slots.get_mut() {
            let index = index_of(origin);
            let bucket = slots[index % BUCKETS]
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            let slot = &mut bucket[index % SLOTS / BUCKETS];
            if let Some(entry) = slot.take_if(|entry| entry.index == index) {
                *self.retained_bytes.get_mut() -= entry.bytes();
            }
        }
    }

    pub(super) fn bytes(&self) -> usize {
        // Tile accounting is read outside the draw, after all painter threads have joined.
        // Slot owners update this total under their locks.
        self.retained_bytes.load(Ordering::Relaxed)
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
        let slots = thumbnails.slots.get_or_init(|| {
            std::iter::repeat_with(Mutex::default)
                .take(BUCKETS)
                .collect()
        });
        let mut bucket = slots[index % BUCKETS]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let way = index % SLOTS / BUCKETS;
        let slot = &mut bucket[way];
        if let Some(entry) = slot.as_mut()
            && entry.index == index
            && entry.size == size
        {
            if let Some(pixels) = &entry.pixels {
                entry.last_frame = thumbnails.frame;
                return Some(pixels.clone());
            }
            // Several bands of one frame can ask for the same picture during a zoom.
            if thumbnails.frame.wrapping_sub(entry.last_frame) != 1 {
                entry.last_frame = thumbnails.frame;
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
            thumbnails
                .retained_bytes
                .fetch_add(size_of_val(pixels.as_slice()), Ordering::Relaxed);
            entry.last_frame = thumbnails.frame;
            entry.pixels = Some(pixels.clone());
            return Some(pixels);
        }
        if slot
            .as_ref()
            .is_some_and(|entry| entry.last_frame == thumbnails.frame)
        {
            return None;
        }
        // Wait for a second use. A single video frame or a changing zoom need no copy.
        if let Some(old) = slot.take() {
            thumbnails
                .retained_bytes
                .fetch_sub(old.bytes(), Ordering::Relaxed);
        }
        let mut used = size[0] * size[1] + bucket.iter().flatten().map(Entry::area).sum::<usize>();
        if used > BUCKET_PIXELS {
            for other in bucket.iter_mut() {
                if let Some(old) = other.take_if(|entry| entry.last_frame != thumbnails.frame) {
                    thumbnails
                        .retained_bytes
                        .fetch_sub(old.bytes(), Ordering::Relaxed);
                    used -= old.area();
                    if used <= BUCKET_PIXELS {
                        break;
                    }
                }
            }
        }
        if used <= BUCKET_PIXELS {
            bucket[way] = Some(Entry {
                index,
                size,
                last_frame: thumbnails.frame,
                pixels: None,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlas::CpuAtlas;
    use anyhow::{Context as _, Result};
    use gpui::{AtlasKey, ImageId, PlatformAtlas, RenderImageParams, point, size};

    #[test]
    fn accounts_only_for_live_cached_thumbnails() -> Result<()> {
        let atlas = CpuAtlas::default();
        let key = |id| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            })
        };
        let extent = size(DevicePixels(100), DevicePixels(100));
        let photos = (0..=SLOTS)
            .map(|id| {
                atlas
                    .get_or_insert_with(key(id), &mut || {
                        Ok(Some((extent, [0, 0, 255, 255].repeat(100 * 100).into())))
                    })?
                    .context("the atlas has no tile")
            })
            .collect::<Result<Vec<_>>>()?;
        let texture = photos[0].texture_id;
        let source_bytes = atlas.texture_bytes(texture);
        let frame = |pictures: &[(usize, usize)], expected: &[bool]| -> Result<()> {
            atlas.with_tiles(|tiles| {
                for (&(index, side), &cached) in pictures.iter().zip(expected) {
                    let bounds = gpui::Bounds {
                        origin: point(0.0.into(), 0.0.into()),
                        size: size((side as f32).into(), (side as f32).into()),
                    };
                    let sprite = PolychromeSprite {
                        order: 0,
                        #[cfg(gpui_corner_curve)]
                        corner_curve: Default::default(),
                        pad: 0,
                        tile: photos[index],
                        grayscale: false.into(),
                        opacity: 1.0,
                        bounds,
                        content_mask: gpui::ContentMask { bounds },
                        corner_radii: Default::default(),
                    };
                    let (tile, _) = tiles.polychrome(&sprite.tile).context("missing tile")?;
                    let area = DamageRegion {
                        left: 0,
                        top: 0,
                        right: side as i32,
                        bottom: side as i32,
                    };
                    assert_eq!(tiles.thumbnail(&sprite, tile, area).is_some(), cached);
                }
                Ok(())
            })
        };

        let competing = &[(0, 20), (SLOTS, 40), (1, 30), (1, 25)];
        frame(competing, &[false, false, false, false])?;
        assert_eq!(atlas.texture_bytes(texture), source_bytes);
        for _ in 0..2 {
            frame(competing, &[true, false, true, false])?;
            assert_eq!(
                atlas.texture_bytes(texture),
                source_bytes + (20 * 20 + 30 * 30) * 4
            );
        }
        frame(&[(0, 25), (1, 25)], &[false, false])?;
        frame(&[(0, 20), (1, 30)], &[false, false])?;
        assert_eq!(atlas.texture_bytes(texture), source_bytes);
        frame(&[(0, 20), (1, 30)], &[true, true])?;
        assert_eq!(
            atlas.texture_bytes(texture),
            source_bytes + (20 * 20 + 30 * 30) * 4
        );

        // Replacing a slot evicts its old pixels immediately, before a replacement is cached.
        frame(&[(SLOTS, 40), (1, 30)], &[false, true])?;
        assert_eq!(atlas.texture_bytes(texture), source_bytes + 30 * 30 * 4);
        frame(&[(SLOTS, 40), (1, 30)], &[true, true])?;
        assert_eq!(
            atlas.texture_bytes(texture),
            source_bytes + (40 * 40 + 30 * 30) * 4
        );

        frame(&[(SLOTS, 40), (1, 25)], &[true, false])?;
        assert_eq!(atlas.texture_bytes(texture), source_bytes + 40 * 40 * 4);
        frame(&[(SLOTS, 40), (1, 25)], &[true, true])?;
        assert_eq!(
            atlas.texture_bytes(texture),
            source_bytes + (40 * 40 + 25 * 25) * 4
        );

        atlas.remove(&key(0));
        let remaining_source_bytes = source_bytes - source_bytes / photos.len();
        assert_eq!(
            atlas.texture_bytes(texture),
            remaining_source_bytes + (40 * 40 + 25 * 25) * 4
        );
        atlas.remove(&key(SLOTS));
        assert_eq!(
            atlas.texture_bytes(texture),
            source_bytes - 2 * (source_bytes / photos.len()) + 25 * 25 * 4
        );
        let small: [_; 8] = std::array::from_fn(|i| (1 + i * BUCKETS, 64));
        frame(&small, &[false; 8])?;
        frame(&small, &[true; 8])?;
        let sources = source_bytes - 2 * (source_bytes / photos.len());
        assert_eq!(atlas.texture_bytes(texture), sources + BUCKET_PIXELS * 4);

        let large = small.map(|(id, _)| (id, 96));
        frame(&large, &[false; 8])?;
        frame(
            &large,
            &[true, true, true, false, false, false, false, false],
        )?;
        assert_eq!(atlas.texture_bytes(texture), sources + 3 * 96 * 96 * 4);
        frame(&large[3..], &[false; 5])?;
        frame(&large[3..], &[true, true, true, false, false])?;
        assert_eq!(atlas.texture_bytes(texture), sources + 3 * 96 * 96 * 4);

        for id in 1..SLOTS {
            atlas.remove(&key(id));
        }
        assert_eq!(atlas.texture_bytes(texture), 0);
        Ok(())
    }
}
