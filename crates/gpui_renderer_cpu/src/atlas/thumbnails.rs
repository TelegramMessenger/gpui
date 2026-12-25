//! Copies of pictures at the size they are drawn at, so that a picture that only moves isn't
//! scaled again.

use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use gpui::{DevicePixels, Point, PolychromeSprite};

use super::{Tiles, index_of};
use crate::{
    DamageRegion,
    sample::{Position, Scaler, Tile},
};

/// How many times the pixels of the window all copies together can have. The pictures in a window
/// rarely have more pixels than it, but some of them are partly outside.
const WINDOWS: usize = 2;

/// How many frames can leave out a picture before its copy goes away. Something else can be
/// animated more often than the pictures move.
const PATIENCE: u64 = 8;

#[derive(Default)]
pub(super) struct Thumbnails {
    frame: u64,
    /// How many pixels the copies can have.
    room: usize,
    copies: Mutex<Copies>,
}

#[derive(Default)]
struct Copies {
    /// The sizes that each tile was drawn at lately, by the index of the tile.
    of_tiles: HashMap<usize, Vec<Entry>>,
    /// How many pixels the copies have once all rows are scaled.
    pixels: usize,
}

struct Entry {
    size: [usize; 2],
    /// The part of the width that a frame draws. The rest can be hidden behind the edge of a list.
    columns: Range<usize>,
    last_frame: u64,
    /// Kept from the second use on. A picture of a video or a zoom needs no copy.
    rows: Option<Rows>,
}

/// Each row is scaled when it is drawn for the first time.
type Rows = Arc<[OnceLock<Box<[u32]>>]>;

impl Entry {
    fn pixels(&self) -> usize {
        let rows = self.rows.as_ref().map_or(0, |rows| rows.len());
        rows * self.columns.len()
    }
}

impl Thumbnails {
    /// Forgets what wasn't drawn lately. `window` is how many pixels the window has.
    pub(super) fn begin_frame(&mut self, window: usize) {
        self.frame += 1;
        self.room = window * WINDOWS;
        let copies = self.copies.get_mut();
        let Copies { of_tiles, pixels } = copies.unwrap_or_else(PoisonError::into_inner);
        of_tiles.retain(|_, entries| {
            entries.retain(|entry| {
                let is_kept = self.frame - entry.last_frame <= PATIENCE;
                if !is_kept {
                    *pixels -= entry.pixels();
                }
                is_kept
            });
            !entries.is_empty()
        });
    }

    pub(super) fn remove(&mut self, origin: Point<DevicePixels>) {
        let copies = self.copies.get_mut();
        let copies = copies.unwrap_or_else(PoisonError::into_inner);
        if let Some(entries) = copies.of_tiles.remove(&index_of(origin)) {
            copies.pixels -= entries.iter().map(Entry::pixels).sum::<usize>();
        }
    }

    /// The memory of all copies, as if all of their rows were scaled. This is asked for whenever a
    /// picture is painted.
    pub(super) fn bytes(&self) -> usize {
        self.lock().pixels * size_of::<u32>()
    }

    fn lock(&self) -> MutexGuard<'_, Copies> {
        self.copies.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A picture at the size it is drawn at.
pub(crate) struct Thumbnail<'a> {
    /// Where the first pixel of the first row is in the window.
    pub(crate) left: i32,
    pub(crate) top: i32,
    rows: Rows,
    tile: Tile<'a, u32>,
    size: [f32; 2],
    columns: Range<i32>,
    /// Made for the first row that isn't there yet.
    scaler: Option<Scaler<u32>>,
}

impl Thumbnail<'_> {
    #[inline]
    pub(crate) fn row(&mut self, y: usize) -> &[u32] {
        let Self {
            tile,
            size: [width, height],
            columns,
            scaler,
            ..
        } = self;
        self.rows[y].get_or_init(|| {
            let scaler = scaler.get_or_insert_with(|| {
                let columns = Position::along(columns.clone(), 0.0, *width, tile.width);
                Scaler::new(columns, tile.width)
            });
            let mut row = vec![0; columns.len()];
            let y = Position::new((y as f32 + 0.5) / *height, tile.height);
            scaler.sample_row(tile, y, &mut row);
            row.into()
        })
    }
}

impl<'a> Tiles<'a> {
    /// The copy of a picture that isn't drawn at its own size. Only when it moves by whole pixels
    /// does every sample stay at the same position in the tile.
    pub(crate) fn thumbnail(
        self,
        sprite: &PolychromeSprite,
        tile: Tile<'a, u32>,
        area: DamageRegion,
    ) -> Option<Thumbnail<'a>> {
        // All positions up to twice as far have an exact center.
        const FAR: f32 = (1 << 22) as f32;
        let origin = sprite.bounds.origin.map(|position| position.as_f32());
        let size = sprite.bounds.size.map(|length| length.as_f32());
        let is_whole = |length: f32| length.fract() == 0.0 && length.abs() <= FAR;
        if ![origin.x, origin.y, size.width, size.height]
            .into_iter()
            .all(is_whole)
            || size.width < 1.0
            || size.height < 1.0
            || (size.width == tile.width as f32 && size.height == tile.height as f32)
            || sprite.tile.padding != 0
        {
            return None;
        }
        // The part that a moving crop shows changes all the time.
        let index = index_of(sprite.tile.bounds.origin);
        let stored = self.0.polychrome.tiles.get(index)?.as_ref()?;
        if tile.width != stored.width || tile.height != stored.height {
            return None;
        }
        let [left, top] = [origin.x as i32, origin.y as i32];
        let columns = (area.left - left) as usize..(area.right - left) as usize;
        let extent = [size.width as usize, size.height as usize];

        let Thumbnails { frame, room, .. } = self.0.thumbnails;
        let mut copies = self.0.thumbnails.lock();
        let Copies { of_tiles, pixels } = &mut *copies;
        let entries = of_tiles.entry(index).or_default();
        let place = entries.iter().position(|entry| entry.size == extent);
        let place = place.unwrap_or_else(|| {
            entries.push(Entry {
                size: extent,
                columns: columns.clone(),
                last_frame: frame,
                rows: None,
            });
            entries.len() - 1
        });
        let entry = &mut entries[place];
        let Range { start, end } = entry.columns;
        if columns.start < start || end < columns.end {
            *pixels -= entry.pixels();
            entry.rows = None;
            // A frame can draw many parts of a picture. They have one copy together.
            entry.columns = if entry.last_frame == frame {
                start.min(columns.start)..end.max(columns.end)
            } else {
                columns
            };
            entry.last_frame = frame;
        }
        let needed = entry.columns.len() * extent[1];
        // Several bands of one frame can ask for the same picture.
        if entry.rows.is_none() && entry.last_frame != frame && *pixels + needed <= room {
            let rows = std::iter::repeat_with(OnceLock::new).take(extent[1]);
            entry.rows = Some(rows.collect());
            *pixels += needed;
        }
        entry.last_frame = frame;
        let columns = entry.columns.start as i32..entry.columns.end as i32;
        Some(Thumbnail {
            left: left + columns.start,
            top,
            rows: entry.rows.clone()?,
            tile,
            size: [size.width, size.height],
            columns,
            scaler: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlas::CpuAtlas;
    use anyhow::{Context as _, Result};
    use gpui::{AtlasKey, AtlasTile, Bounds, ImageId, PlatformAtlas, RenderImageParams};
    use gpui::{point, size};

    /// The side of a source picture.
    const SOURCE: usize = 200;

    fn key(id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(id),
            frame_index: 0,
        })
    }

    fn photos(atlas: &CpuAtlas, count: usize) -> Result<Vec<AtlasTile>> {
        let extent = size(DevicePixels(SOURCE as i32), DevicePixels(SOURCE as i32));
        let pixels = [0, 0, 255, 255].repeat(SOURCE * SOURCE);
        let tiles = (0..count).map(|id| {
            let mut build = || Ok(Some((extent, pixels.as_slice().into())));
            let tile = atlas.get_or_insert_with(key(id), &mut build)?;
            tile.context("the atlas has no tile")
        });
        tiles.collect()
    }

    /// Counts how many pixels are scaled by now, and checks the sum that is kept.
    fn scaled_pixels(atlas: &CpuAtlas) -> usize {
        let state = atlas.state.borrow();
        let copies = state.backend.thumbnails.lock();
        let entries = copies.of_tiles.values().flatten();
        let pixels: usize = entries.clone().map(Entry::pixels).sum();
        assert_eq!(copies.pixels, pixels);
        let rows = entries.filter_map(|entry| entry.rows.as_deref()).flatten();
        rows.filter_map(OnceLock::get).map(|row| row.len()).sum()
    }

    /// Asks for a picture in some columns of the window and returns how many columns its copy has.
    fn ask(
        tiles: Tiles<'_>,
        tile: AtlasTile,
        [left, top, width, height]: [f32; 4],
        columns: Range<i32>,
        rows: usize,
    ) -> Option<usize> {
        let bounds = Bounds {
            origin: point(left.into(), top.into()),
            size: size(width.into(), height.into()),
        };
        let sprite = PolychromeSprite {
            order: 0,
            #[cfg(gpui_corner_curve)]
            corner_curve: Default::default(),
            pad: 0,
            tile,
            grayscale: false.into(),
            opacity: 1.0,
            bounds,
            content_mask: gpui::ContentMask { bounds },
            corner_radii: Default::default(),
        };
        let area = DamageRegion {
            left: columns.start,
            top: 0,
            right: columns.end,
            bottom: rows as i32,
        };
        let (texels, _) = tiles.polychrome(&tile)?;
        let mut copy = tiles.thumbnail(&sprite, texels, area)?;
        assert!(copy.left <= columns.start && copy.top == top as i32);
        let widths = (0..rows).map(|y| copy.row(y).len()).collect::<Vec<_>>();
        assert_eq!(widths, vec![widths[0]; rows]);
        Some(widths[0])
    }

    #[test]
    fn a_picture_has_a_copy_from_its_second_frame_on() -> Result<()> {
        let atlas = CpuAtlas::default();
        let photos = photos(&atlas, 3)?;
        let texture = photos[0].texture_id;
        let copies = || scaled_pixels(&atlas);
        let show = |pictures: &[(usize, i32)], rows| {
            atlas.with_tiles(1 << 20, |tiles| {
                let ask = |&(photo, side): &(usize, i32)| {
                    let bounds = [0.0, 0.0, side as f32, side as f32];
                    // More than one band of a frame draws the picture.
                    let first = ask(tiles, photos[photo], bounds, 0..side, rows);
                    assert_eq!(ask(tiles, photos[photo], bounds, 0..side, rows), first);
                    assert!(first.is_none_or(|width| width == side as usize));
                    first.is_some()
                };
                pictures.iter().map(ask).collect::<Vec<_>>()
            })
        };

        // The same picture can be shown at two sizes.
        let shown = [(0, 100), (0, 250), (1, 100)];
        assert_eq!(show(&shown, 60), [false; 3]);
        assert_eq!(copies(), 0);
        assert_eq!(show(&shown, 60), [true; 3]);
        assert_eq!(
            copies(),
            (100 + 250 + 100) * 60,
            "only the rows that are drawn"
        );
        for _ in 0..=PATIENCE {
            assert_eq!(show(&shown, 80), [true; 3]);
        }
        assert_eq!(copies(), (100 + 250 + 100) * 80);

        // A zoom doesn't show any size twice. Meanwhile the copies of the other pictures go away.
        for frame in 1..=PATIENCE + 1 {
            assert_eq!(show(&[(2, 100 + frame as i32)], 60), [false]);
            assert_eq!(copies() == 0, frame > PATIENCE, "frame {frame}");
        }

        show(&shown, 60);
        assert_eq!(show(&shown, 60), [true; 3]);
        atlas.remove(&key(0));
        assert_eq!(copies(), 100 * 60);
        let next = atlas.get_or_insert_with(key(3), &mut || {
            let extent = size(DevicePixels(SOURCE as i32), DevicePixels(SOURCE as i32));
            Ok(Some((extent, vec![0; SOURCE * SOURCE * 4].into())))
        })?;
        assert_eq!(next, Some(photos[0]), "the place is used again");
        assert_eq!(show(&shown, 60), [false, false, true]);
        for id in 1..4 {
            atlas.remove(&key(id));
        }
        assert_eq!(atlas.texture_bytes(texture), 0);
        Ok(())
    }

    #[test]
    fn copies_have_room_for_two_windows() -> Result<()> {
        let atlas = CpuAtlas::default();
        let photos = photos(&atlas, 10)?;
        let show = |window, first| {
            atlas.with_tiles(window, |tiles| {
                let bounds = [0.0, 0.0, 100.0, 80.0];
                let photos = photos[first..].iter();
                let copies = photos.filter_map(|photo| ask(tiles, *photo, bounds, 0..100, 1));
                copies.count()
            })
        };
        // The copies of three pictures are as large as two of these windows.
        let window = 100 * 80 * 3 / 2;
        assert_eq!(show(window, 0), 0);
        assert_eq!(show(window, 0), 3);
        assert_eq!(
            show(window - 1, 0),
            3,
            "nothing goes away while it is shown"
        );
        assert_eq!(show(window * 2, 0), 6);
        // The first six pictures aren't shown any more.
        for _ in 1..=PATIENCE {
            assert_eq!(show(window, 6), 0);
        }
        assert_eq!(show(window, 6), 3);
        atlas.remove(&key(6));
        assert_eq!(show(window, 7), 3);
        assert_eq!(show(window * 9, 7), 3);
        Ok(())
    }

    #[test]
    fn the_atlas_knows_how_much_memory_the_copies_have() -> Result<()> {
        let atlas = CpuAtlas::default();
        let photos = photos(&atlas, 4)?;
        let texture = photos[0].texture_id;
        let sources = atlas.texture_bytes(texture);
        let show = |photo: usize, side: i32, columns: Range<i32>| {
            atlas.with_tiles(200 * 200, |tiles| {
                let bounds = [0.0, 0.0, side as f32, side as f32];
                ask(tiles, photos[photo], bounds, columns, side as usize)
            });
            let bytes = atlas.texture_bytes(texture);
            assert_eq!(
                bytes - sources,
                scaled_pixels(&atlas) * 4,
                "all rows are drawn"
            );
            (bytes - sources) / 4
        };
        assert_eq!(show(0, 100, 0..100), 0);
        assert_eq!(show(0, 100, 0..100), 100 * 100, "a new copy");
        assert_eq!(show(1, 150, 0..60), 100 * 100);
        assert_eq!(show(1, 150, 0..60), 100 * 100 + 150 * 60, "another");
        assert_eq!(show(1, 150, 50..120), 100 * 100, "other columns");
        assert_eq!(show(1, 150, 50..120), 100 * 100 + 150 * 70);
        assert_eq!(show(2, 250, 0..250), 100 * 100 + 150 * 70);
        assert_eq!(show(2, 250, 0..250), 100 * 100 + 150 * 70, "no room");
        assert_eq!(show(0, 199, 0..100), 100 * 100 + 150 * 70);
        assert_eq!(show(0, 199, 0..100), 100 * 100 + 150 * 70 + 199 * 100);
        for _ in 0..PATIENCE {
            show(3, 220, 0..100);
        }
        assert_eq!(show(3, 220, 0..100), 220 * 100, "the others are gone");
        for id in 0..4 {
            atlas.remove(&key(id));
        }
        assert_eq!(atlas.texture_bytes(texture), 0);
        Ok(())
    }

    #[test]
    fn many_parts_of_a_picture_have_one_copy_together() -> Result<()> {
        let atlas = CpuAtlas::default();
        let photo = photos(&atlas, 1)?[0];
        // Parts of 8 columns side by side, in any order. A pan moves all of them.
        let show = |first: i32| {
            let copies = atlas.with_tiles(1 << 20, |tiles| {
                let bounds = [0.0, 0.0, 100.0, 100.0];
                let lefts = (0..10).map(|part| first + (part * 7 + 5) % 10 * 8);
                let copies = lefts.map(|left| ask(tiles, photo, bounds, left..left + 8, 1));
                copies.collect::<Vec<_>>()
            });
            scaled_pixels(&atlas);
            let state = atlas.state.borrow();
            let entries = &state.backend.thumbnails.lock().of_tiles;
            assert_eq!(entries.values().flatten().count(), 1);
            copies
        };
        assert_eq!(show(0), [None; 10]);
        assert_eq!(show(0), [Some(80); 10]);
        assert_eq!(show(0), [Some(80); 10]);
        for first in 1..=20 {
            assert!(show(first).contains(&None));
        }
        assert_eq!(show(20), [Some(100); 10], "all columns that were drawn");
        Ok(())
    }

    #[test]
    fn a_copy_has_the_columns_that_were_drawn() -> Result<()> {
        let atlas = CpuAtlas::default();
        let photo = photos(&atlas, 1)?[0];
        let show = |left: f32, columns| {
            let bounds = [left, 0.0, 100.0, 100.0];
            atlas.with_tiles(1 << 20, |tiles| ask(tiles, photo, bounds, columns, 9))
        };
        assert_eq!(show(-10.0, 0..50), None);
        assert_eq!(show(-10.0, 0..50), Some(50));
        assert_eq!(show(-20.0, 0..40), Some(50), "the last forty of them");
        assert_eq!(show(-10.0, -1..50), None, "one more on the left");
        assert_eq!(show(-20.0, 0..41), None, "one more on the right");
        assert_eq!(show(-20.0, 0..41), Some(41));
        Ok(())
    }

    #[test]
    fn only_a_whole_picture_at_another_size_has_a_copy() -> Result<()> {
        let atlas = CpuAtlas::default();
        let photo = photos(&atlas, 1)?[0];
        let has_copy = |tile, bounds: [f32; 4]| {
            let columns = bounds[0].ceil() as i32..bounds[0].ceil() as i32 + 1;
            let show = || {
                atlas.with_tiles(1 << 20, |tiles| {
                    ask(tiles, tile, bounds, columns.clone(), 1)
                })
            };
            assert_eq!(show(), None);
            show().is_some()
        };
        for bounds in [
            [3.0, -7.0, 120.0, 90.0],
            [3.0, -7.0, 320.0, 390.0],
            [3.0, -7.0, 200.0, 199.0],
            [3.0, -7.0, 199.0, 200.0],
        ] {
            assert!(has_copy(photo, bounds), "{bounds:?}");
        }
        for bounds in [
            [3.5, 0.0, 121.0, 90.0],
            [0.0, 0.25, 121.0, 90.0],
            [0.0, 0.0, 120.5, 90.0],
            [0.0, 0.0, 121.0, 90.5],
            [0.0, 0.0, 200.0, 200.0],
            [0.0, 0.0, 121.0, 0.0],
            [0.0, 0.0, 121.0, 1e10],
            [0.0, -1e10, 121.0, 90.0],
        ] {
            assert!(!has_copy(photo, bounds), "{bounds:?}");
        }
        let mut crop = photo;
        crop.bounds.size.width = DevicePixels(150);
        assert!(!has_copy(crop, [0.0, 0.0, 123.0, 90.0]));
        let mut padded = photo;
        padded.padding = 1;
        assert!(!has_copy(padded, [0.0, 0.0, 124.0, 90.0]));
        Ok(())
    }
}
