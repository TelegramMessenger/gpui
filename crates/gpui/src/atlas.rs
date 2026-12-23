use crate::{Bounds, DevicePixels};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub struct AtlasTile {
    /// The texture this tile belongs to.
    pub texture_id: AtlasTextureId,
    /// The unique ID of this tile within its texture.
    pub tile_id: TileId,
    /// Padding around the tile content in pixels.
    pub padding: u32,
    /// The bounds of this tile within the texture.
    pub bounds: Bounds<DevicePixels>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub struct AtlasTextureId {
    // We use u32 instead of usize for Metal Shader Language compatibility
    /// The index of this texture in the atlas.
    pub index: u32,
    /// The kind of content stored in this texture.
    pub kind: AtlasTextureKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub enum AtlasTextureKind {
    Monochrome = 0,
    Polychrome = 1,
    Subpixel = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub struct TileId(pub u32);

impl From<etagere::AllocId> for TileId {
    fn from(id: etagere::AllocId) -> Self {
        Self(id.serialize())
    }
}

impl From<TileId> for etagere::AllocId {
    fn from(id: TileId) -> Self {
        Self::deserialize(id.0)
    }
}

/// How many written tiles are worth telling apart from an atlas that changed everywhere.
const MAX_TRACKED_TILES: usize = 64;

/// The parts of a sprite atlas whose pixels may differ from the last drawn frame.
#[derive(Debug)]
pub enum AtlasChanges {
    /// The written parts of each texture, or `None` for all of it.
    Tiles(Vec<(AtlasTextureId, Option<Bounds<DevicePixels>>)>),
    /// Any tile may have changed.
    Everything,
}

impl Default for AtlasChanges {
    fn default() -> Self {
        Self::Tiles(Vec::new())
    }
}

impl AtlasChanges {
    /// Whether every tile still has the same pixels.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Tiles(tiles) => tiles.is_empty(),
            Self::Everything => false,
        }
    }

    /// Whether the pixels of `tile` may have changed.
    pub fn touches(&self, tile: &AtlasTile) -> bool {
        match self {
            Self::Tiles(tiles) => tiles.iter().any(|(texture, written)| {
                *texture == tile.texture_id
                    && written.is_none_or(|written| written.intersects(&tile.bounds))
            }),
            Self::Everything => true,
        }
    }

    /// Builds a per-kind page and bounds filter for repeated sprite checks within a frame.
    pub(crate) fn tile_filter(
        &self,
        sprite_count: usize,
    ) -> Option<impl Fn(&AtlasTile) -> bool + '_> {
        const MIN_SPRITES: usize = 8;

        #[repr(align(64))]
        #[derive(Clone, Copy)]
        struct KindFilter {
            touched: u64,
            whole: u64,
            min_x: i64,
            min_y: i64,
            max_x: i64,
            max_y: i64,
            partial_count: u8,
        }

        #[derive(Clone, Copy)]
        struct Entry {
            texture: AtlasTextureId,
            x0: i64,
            y0: i64,
            x1: i64,
            y1: i64,
        }

        let Self::Tiles(writes) = self else {
            return None;
        };
        if writes.is_empty()
            || writes.len() > MAX_TRACKED_TILES
            || sprite_count < writes.len().max(MIN_SPRITES)
        {
            return None;
        }

        let mut kinds = [KindFilter {
            touched: 0,
            whole: 0,
            min_x: i64::MAX,
            min_y: i64::MAX,
            max_x: i64::MIN,
            max_y: i64::MIN,
            partial_count: 0,
        }; 3];
        let mut any_high_index = false;

        for &(texture, written) in writes {
            let kind = &mut kinds[texture.kind as usize];
            let bit = 1u64.wrapping_shl(texture.index);
            let is_high = texture.index >= 64;
            let Some(bounds) = written else {
                kind.touched |= bit;
                kind.whole |= bit;
                any_high_index |= is_high;
                continue;
            };
            if bounds.is_empty() {
                continue;
            }
            kind.touched |= bit;
            any_high_index |= is_high;
            kind.partial_count += 1;
            let x0 = i64::from(bounds.origin.x.0);
            let y0 = i64::from(bounds.origin.y.0);
            let x1 = x0 + i64::from(bounds.size.width.0);
            let y1 = y0 + i64::from(bounds.size.height.0);
            kind.min_x = kind.min_x.min(x0);
            kind.min_y = kind.min_y.min(y0);
            kind.max_x = kind.max_x.max(x1);
            kind.max_y = kind.max_y.max(y1);
        }

        let mut entries = smallvec::SmallVec::<[Entry; MAX_TRACKED_TILES]>::new();
        let mut min_x = i64::MAX;
        let mut min_y = i64::MAX;
        let mut max_x = i64::MIN;
        let mut max_y = i64::MIN;
        if any_high_index || kinds.iter().any(|kind| kind.partial_count > 1) {
            for &(texture, written) in writes {
                let Some(bounds) = written else {
                    continue;
                };
                if bounds.is_empty() {
                    continue;
                }
                if !any_high_index && kinds[texture.kind as usize].partial_count <= 1 {
                    continue;
                }
                let x0 = i64::from(bounds.origin.x.0);
                let y0 = i64::from(bounds.origin.y.0);
                let x1 = x0 + i64::from(bounds.size.width.0);
                let y1 = y0 + i64::from(bounds.size.height.0);
                min_x = min_x.min(x0);
                min_y = min_y.min(y0);
                max_x = max_x.max(x0);
                max_y = max_y.max(y0);
                entries.push(Entry {
                    texture,
                    x0,
                    y0,
                    x1,
                    y1,
                });
            }
        }

        let vertical = !entries.is_empty() && max_y.abs_diff(min_y) > max_x.abs_diff(min_x);
        if vertical {
            entries.sort_unstable_by_key(|entry| entry.y0);
        } else {
            entries.sort_unstable_by_key(|entry| entry.x0);
        }
        let mut prefix_ends = smallvec::SmallVec::<[i64; MAX_TRACKED_TILES]>::new();
        let mut prefix_max = i64::MIN;
        for entry in &entries {
            prefix_max = prefix_max.max(if vertical { entry.y1 } else { entry.x1 });
            prefix_ends.push(prefix_max);
        }

        Some(move |tile: &AtlasTile| {
            let kind = &kinds[tile.texture_id.kind as usize];
            let index = tile.texture_id.index;
            if index >= 64 && !any_high_index {
                return false;
            }
            let bit = 1u64.wrapping_shl(index);
            if kind.touched & bit == 0 {
                return false;
            }
            if kind.whole & bit != 0 {
                return !any_high_index || self.touches(tile);
            }
            let width = tile.bounds.size.width.0;
            let height = tile.bounds.size.height.0;
            if width <= 0 || height <= 0 {
                return false;
            }
            let x0 = i64::from(tile.bounds.origin.x.0);
            let y0 = i64::from(tile.bounds.origin.y.0);
            let x1 = x0 + i64::from(width);
            let y1 = y0 + i64::from(height);
            if x0 >= kind.max_x || x1 <= kind.min_x || y0 >= kind.max_y || y1 <= kind.min_y {
                return false;
            }
            if kind.partial_count == 1 && !any_high_index {
                return true;
            }
            let (start, end) = if vertical { (y0, y1) } else { (x0, x1) };
            let first = prefix_ends.partition_point(|&prefix_end| prefix_end <= start);
            for entry in &entries[first..] {
                let entry_start = if vertical { entry.y0 } else { entry.x0 };
                if entry_start >= end {
                    break;
                }
                if entry.texture == tile.texture_id
                    && x0 < entry.x1
                    && x1 > entry.x0
                    && y0 < entry.y1
                    && y1 > entry.y0
                {
                    return true;
                }
            }
            false
        })
    }

    /// Records that `bounds` of `texture` were written.
    pub fn add(&mut self, texture: AtlasTextureId, bounds: Bounds<DevicePixels>) {
        self.push(texture, Some(bounds));
    }

    /// Records that `texture` was created or released.
    pub fn add_texture(&mut self, texture: AtlasTextureId) {
        self.push(texture, None);
    }

    fn push(&mut self, texture: AtlasTextureId, bounds: Option<Bounds<DevicePixels>>) {
        let Self::Tiles(tiles) = self else {
            return;
        };
        if let Some((id, previous)) = tiles.last_mut()
            && *id == texture
        {
            let (Some(a), Some(b)) = (*previous, bounds) else {
                *previous = None;
                return;
            };
            let column =
                a.left() == b.left() && a.size.width == b.size.width && a.bottom() == b.top();
            let row = a.top() == b.top() && a.size.height == b.size.height && a.right() == b.left();
            if column || row {
                *previous = Some(a.union(&b));
                return;
            }
        }
        if tiles.len() < MAX_TRACKED_TILES {
            tiles.push((texture, bounds));
        } else if let Some((_, previous)) = tiles
            .iter_mut()
            .find(|(id, written)| *id == texture && (written.is_none() || bounds.is_none()))
        {
            *previous = None;
        } else {
            *self = Self::Everything;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, size};

    fn tile(index: u32, x: i32, y: i32) -> AtlasTile {
        AtlasTile {
            texture_id: AtlasTextureId {
                index,
                kind: AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(0),
            padding: 0,
            bounds: Bounds::new(
                point(DevicePixels(x), DevicePixels(y)),
                size(DevicePixels(8), DevicePixels(8)),
            ),
        }
    }

    #[test]
    fn rows_and_columns_leave_gaps_and_other_pages_untouched() {
        let mut changes = AtlasChanges::default();
        for i in 0..64 {
            let item = tile(0, i * 8, 0);
            changes.add(item.texture_id, item.bounds);
        }
        for i in 0..64 {
            let item = tile(0, 0, 16 + i * 8);
            changes.add(item.texture_id, item.bounds);
        }
        assert!(changes.touches(&tile(0, 504, 0)));
        assert!(changes.touches(&tile(0, 0, 520)));
        assert!(!changes.touches(&tile(0, 0, 8)));
        assert!(!changes.touches(&tile(0, 8, 16)));
        assert!(!changes.touches(&tile(1, 0, 0)));
    }

    #[test]
    fn replacements_of_released_textures_stay_local_at_the_limit() {
        let mut changes = AtlasChanges::default();
        for index in (0..MAX_TRACKED_TILES as u32).rev() {
            changes.add_texture(tile(index, 0, 0).texture_id);
        }
        for index in 0..MAX_TRACKED_TILES as u32 {
            let replaced = tile(index, 0, 8);
            changes.add(replaced.texture_id, replaced.bounds);
            assert!(changes.touches(&tile(index, 120, 32)));
        }
        let mut glyph = tile(0, 0, 8);
        glyph.texture_id.kind = AtlasTextureKind::Monochrome;
        assert!(!changes.touches(&glyph));
        let next = tile(MAX_TRACKED_TILES as u32, 0, 0);
        assert!(!changes.touches(&next));
        changes.add(glyph.texture_id, glyph.bounds);
        assert!(matches!(changes, AtlasChanges::Everything));
    }

    #[test]
    fn releasing_an_earlier_tile_invalidates_its_whole_page() {
        let mut changes = AtlasChanges::default();
        for index in 0..MAX_TRACKED_TILES as u32 {
            let item = tile(index, 0, 0);
            changes.add(item.texture_id, item.bounds);
        }
        let removed = tile(2, 0, 0);
        changes.add_texture(removed.texture_id);
        assert!(changes.touches(&tile(2, 180, 90)));
        assert!(!changes.touches(&tile(3, 180, 90)));
        assert!(changes.touches(&tile(3, 0, 0)));
        let extra = tile(3, 180, 90);
        changes.add(extra.texture_id, extra.bounds);
        assert!(matches!(changes, AtlasChanges::Everything));
    }

    #[test]
    fn replacing_a_page_at_the_limit_still_tracks_other_pages() {
        let mut changes = AtlasChanges::default();
        for index in 0..MAX_TRACKED_TILES as u32 {
            let item = tile(index, 0, 0);
            changes.add(item.texture_id, item.bounds);
        }
        let last = tile(MAX_TRACKED_TILES as u32 - 1, 16, 16);
        let next = tile(MAX_TRACKED_TILES as u32, 0, 0);
        changes.add_texture(last.texture_id);
        changes.add(last.texture_id, last.bounds);
        assert!(changes.touches(&tile(last.texture_id.index, 128, 128)));
        assert!(!changes.touches(&next));
        changes.add(next.texture_id, next.bounds);
        assert!(matches!(changes, AtlasChanges::Everything));
    }

    #[test]
    fn tile_filter_matches_touches_for_small_lists_bounds_and_high_indices() {
        let rect = |x: i32, y: i32, w: i32, h: i32| {
            Bounds::new(
                point(DevicePixels(x), DevicePixels(y)),
                size(DevicePixels(w), DevicePixels(h)),
            )
        };
        let check_all = |changes: &AtlasChanges| {
            let filter = changes.tile_filter(64).expect("tile filter");
            for kind in [
                AtlasTextureKind::Monochrome,
                AtlasTextureKind::Polychrome,
                AtlasTextureKind::Subpixel,
            ] {
                for index in [0, 1, 2, 63, 64, 65, 130, u32::MAX] {
                    for bounds in [
                        rect(0, 0, 8, 8),
                        rect(10, 10, 8, 8),
                        rect(16, 12, 8, 8),
                        rect(64, 0, 8, 8),
                        rect(10, 10, 0, 8),
                        rect(10, 10, 8, 0),
                    ] {
                        let query = AtlasTile {
                            texture_id: AtlasTextureId { index, kind },
                            tile_id: TileId(0),
                            padding: 0,
                            bounds,
                        };
                        assert_eq!(filter(&query), changes.touches(&query), "{query:?}");
                    }
                }
            }
        };

        let mono0 = AtlasTextureId {
            index: 0,
            kind: AtlasTextureKind::Monochrome,
        };
        let poly0 = AtlasTextureId {
            index: 0,
            kind: AtlasTextureKind::Polychrome,
        };
        let sub64 = AtlasTextureId {
            index: 64,
            kind: AtlasTextureKind::Subpixel,
        };

        // Single partial write (small list + single-write shortcut).
        let mut single = AtlasChanges::default();
        single.add(mono0, rect(10, 10, 8, 8));
        assert!(single.tile_filter(7).is_none());
        check_all(&single);

        // Small list (1..7) across kinds, empty write bounds, and a whole-page release.
        let mut small = AtlasChanges::default();
        small.add(poly0, rect(16, 12, 8, 8));
        small.add(poly0, rect(64, 0, 8, 8));
        small.add(mono0, rect(10, 10, 0, 8));
        small.add_texture(AtlasTextureId {
            index: 1,
            kind: AtlasTextureKind::Monochrome,
        });
        check_all(&small);

        // Single partial write on a high page index (>= 64) must not alias page 0.
        let mut high_single = AtlasChanges::default();
        high_single.add(sub64, rect(10, 10, 8, 8));
        check_all(&high_single);

        // Mixed per-kind counts: 1 Monochrome partial, 12 Polychrome partials, 1 Subpixel whole page + high-index alias.
        let mut mixed = AtlasChanges::default();
        mixed.add(mono0, rect(10, 10, 8, 8));
        for i in 0..12 {
            mixed.add(poly0, rect(i * 12, (i % 3) * 12, 6, 6));
        }
        mixed.add_texture(AtlasTextureId {
            index: 0,
            kind: AtlasTextureKind::Subpixel,
        });
        mixed.add(sub64, rect(16, 12, 8, 8));
        mixed.add_texture(AtlasTextureId {
            index: u32::MAX,
            kind: AtlasTextureKind::Monochrome,
        });
        check_all(&mixed);
    }
}
