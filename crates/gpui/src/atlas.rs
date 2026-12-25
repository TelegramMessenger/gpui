use crate::{Bounds, DevicePixels, Point, Size, point};

/// Default packed page dimensions shared by GPU texture atlases.
pub const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

/// Smaller first page allocated for glyph and SVG textures before growing to [`DEFAULT_ATLAS_SIZE`].
pub const INITIAL_NON_IMAGE_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(512),
    height: DevicePixels(512),
};

/// Maximum width and height of a tile that shares a packed atlas page; larger tiles get dedicated textures.
pub const DEDICATED_TEXTURE_THRESHOLD: i32 = 512;

/// Upper bound on tiles packed into a single atlas page.
pub const MAX_PACKED_TILES_PER_TEXTURE: u32 = 16_384;

/// Maximum gap width or height that etagere merges into the last allocation on a shelf.
pub const ITEM_SPLIT_THRESHOLD: i32 = 8;

/// Maximum number of released large-image textures retained for reuse across frames.
pub const MAX_SPARE_TEXTURES: usize = 4;

/// Maximum total byte size of released large-image textures retained for reuse across frames.
pub const MAX_SPARE_TEXTURE_BYTES: usize = 32 * 1024 * 1024;

/// Returns whether a tile of `size` should be placed in a dedicated texture instead of a packed page.
pub fn is_dedicated_atlas_size(size: Size<DevicePixels>) -> bool {
    size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
}

/// Converts device-pixel dimensions into an `etagere::Size`.
pub fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
    etagere::Size::new(size.width.0, size.height.0)
}

/// Converts an `etagere::Point` into a device-pixel `Point`.
pub fn etagere_point_to_device(point: etagere::Point) -> Point<DevicePixels> {
    Point {
        x: DevicePixels(point.x),
        y: DevicePixels(point.y),
    }
}

/// Validates positive dimensions and ensures `bytes` holds at least one full tile of `kind`,
/// returning the required byte count.
pub fn validate_atlas_tile_upload(
    kind: AtlasTextureKind,
    size: Size<DevicePixels>,
    bytes: &[u8],
) -> anyhow::Result<usize> {
    anyhow::ensure!(
        size.width.0 > 0 && size.height.0 > 0,
        "atlas dimensions must be positive"
    );
    let row_bytes = (size.width.0 as usize)
        .checked_mul(kind.bytes_per_pixel())
        .ok_or_else(|| anyhow::anyhow!("calculating atlas row byte count"))?;
    let byte_count = row_bytes
        .checked_mul(size.height.0 as usize)
        .ok_or_else(|| anyhow::anyhow!("calculating atlas byte count"))?;
    anyhow::ensure!(
        bytes.len() >= byte_count,
        "atlas upload byte length is {}, expected at least {byte_count}",
        bytes.len()
    );
    Ok(byte_count)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
#[expect(missing_docs)]
pub struct AtlasTile {
    /// The texture this tile belongs to.
    pub texture_id: AtlasTextureId,
    /// The unique ID of this tile within its texture.
    pub tile_id: TileId,
    /// How far the drawn part is inside `bounds` on the left, top, right and bottom.
    /// Each is a byte, from the lowest up, in 1/128 of a texel.
    pub padding: u32,
    /// The bounds of this tile within the texture.
    pub bounds: Bounds<DevicePixels>,
}

impl AtlasTile {
    /// The part of a whole tile between two points, which are fractions of its size.
    pub(crate) fn part(self, start: Point<f32>, end: Point<f32>) -> Self {
        const STEPS: i32 = 128;
        let along = |start: f32, end: f32, texels: DevicePixels| {
            let length = texels.0 * STEPS;
            let start = ((start * length as f32).round() as i32).clamp(0, length - 1);
            let end = ((end * length as f32).round() as i32).clamp(start + 1, length);
            // Filtering reads half a texel past the part.
            let first = (start - STEPS / 2).max(0) / STEPS;
            let last = ((end + STEPS / 2 + STEPS - 1) / STEPS).min(texels.0);
            let insets = [start - first * STEPS, last * STEPS - end].map(|inset| inset as u8);
            (DevicePixels(first), DevicePixels(last), insets)
        };
        let (left, right, [left_inset, right_inset]) =
            along(start.x, end.x, self.bounds.size.width);
        let (top, bottom, [top_inset, bottom_inset]) =
            along(start.y, end.y, self.bounds.size.height);
        let origin = self.bounds.origin;
        Self {
            padding: u32::from_le_bytes([left_inset, top_inset, right_inset, bottom_inset]),
            bounds: Bounds::from_corners(origin + point(left, top), origin + point(right, bottom)),
            ..self
        }
    }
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

impl AtlasTextureKind {
    /// Returns the number of bytes per texel for this texture kind.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Monochrome => 1,
            Self::Polychrome | Self::Subpixel => 4,
        }
    }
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

/// How many written tiles are worth telling apart from an atlas that changed everywhere. A panel
/// with dozens of animated images replaces the tiles of all of them in one frame.
const MAX_TRACKED_TILES: usize = 1024;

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

    /// The smallest rectangle around everything written, or `None` if that isn't limited.
    pub(crate) fn written_area(&self) -> Option<Bounds<DevicePixels>> {
        let Self::Tiles(writes) = self else {
            return None;
        };
        let mut areas = writes.iter().map(|(_, written)| *written);
        let first = areas.next()??;
        areas.try_fold(first, |area, written| Some(area.union(&written?)))
    }

    /// Для многократных проверок в одном кадре строит индекс по одной оси.
    pub(crate) fn tile_filter(
        &self,
        sprite_count: usize,
    ) -> Option<impl Fn(&AtlasTile) -> bool + '_> {
        use crate::{Along, Axis, point};

        // На коротких списках дешевле обойти записи в исходном порядке.
        const MIN_WRITES: usize = 8;
        // Above this many, sorting them is cheaper than a pass over all of them for each sprite.
        const MANY_WRITES: usize = 64;
        let Self::Tiles(writes) = self else {
            return None;
        };
        if writes.len() < MIN_WRITES || sprite_count < writes.len().min(MANY_WRITES) {
            return None;
        }

        let mut index = smallvec::SmallVec::<[_; MANY_WRITES]>::new();
        let mut min = point(i32::MAX, i32::MAX);
        let mut max = point(i32::MIN, i32::MIN);
        let mut pages = [(0u64, 0u64); 3];
        for (texture, written) in writes {
            let bit = 1u64.wrapping_shl(texture.index);
            let (touched, whole) = &mut pages[texture.kind as usize];
            *touched |= bit;
            let Some(bounds) = written else {
                *whole |= bit;
                continue;
            };
            let origin = bounds.origin.map(|p| p.0);
            min = min.min(&origin);
            max = max.max(&origin);
            index.push((0i64, *texture, bounds));
        }
        // Выбираем ось, по которой начала записей разнесены дальше.
        let axis = if max.y.abs_diff(min.y) > max.x.abs_diff(min.x) {
            Axis::Vertical
        } else {
            Axis::Horizontal
        };
        index.sort_unstable_by_key(|(_, _, bounds)| bounds.origin.along(axis));
        // Конец префикса монотонен даже при вложенных прямоугольниках.
        let mut end = i64::MIN;
        for (prefix_end, _, bounds) in &mut index {
            let start = i64::from(bounds.origin.along(axis).0);
            end = end.max(start + i64::from(bounds.size.along(axis).0));
            *prefix_end = end;
        }

        Some(move |tile: &AtlasTile| {
            let (touched, whole) = pages[tile.texture_id.kind as usize];
            let bit = 1u64.wrapping_shl(tile.texture_id.index);
            if touched & bit == 0 {
                return false;
            }
            if whole & bit != 0 {
                return self.touches(tile);
            }
            let start = i64::from(tile.bounds.origin.along(axis).0);
            let end = start + i64::from(tile.bounds.size.along(axis).0);
            let first = index.partition_point(|(prefix_end, _, _)| *prefix_end <= start);
            index[first..]
                .iter()
                .take_while(|(_, _, bounds)| i64::from(bounds.origin.along(axis).0) < end)
                .any(|(_, texture, bounds)| {
                    *texture == tile.texture_id && bounds.intersects(&tile.bounds)
                })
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
    fn a_part_covers_the_texels_it_filters() {
        let whole = tile(0, 16, 8);
        assert_eq!(whole.part(point(0., 0.), point(1., 1.)), whole);

        let part = whole.part(point(0.3, 0.5), point(0.7, 1.));
        assert_eq!(
            part.bounds.origin,
            point(DevicePixels(17), DevicePixels(11))
        );
        assert_eq!(part.bounds.size, size(DevicePixels(6), DevicePixels(5)));
        assert_eq!(part.padding.to_le_bytes(), [179, 128, 179, 0]);

        let sliver = whole.part(point(1., 0.), point(1., 1.));
        assert_eq!(
            sliver.bounds.origin,
            point(DevicePixels(23), DevicePixels(8))
        );
        assert_eq!(sliver.bounds.size, size(DevicePixels(1), DevicePixels(8)));
        assert_eq!(sliver.padding.to_le_bytes(), [127, 0, 0, 0]);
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
    fn the_written_area_covers_every_tile() {
        let mut changes = AtlasChanges::default();
        assert_eq!(changes.written_area(), None);
        let (first, second) = (tile(0, 16, 40), tile(2, 8, 72));
        changes.add(first.texture_id, first.bounds);
        assert_eq!(changes.written_area(), Some(first.bounds));
        changes.add(second.texture_id, second.bounds);
        assert_eq!(
            changes.written_area(),
            Some(first.bounds.union(&second.bounds))
        );
        changes.add_texture(tile(1, 0, 0).texture_id);
        assert_eq!(changes.written_area(), None);
        assert_eq!(AtlasChanges::Everything.written_area(), None);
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
    fn atlas_rules_upload_validation_and_etagere_adapters() {
        use AtlasTextureKind::{Monochrome, Polychrome, Subpixel};
        let px = |w, h| size(DevicePixels(w), DevicePixels(h));
        let err = |k, w, h, n| {
            validate_atlas_tile_upload(k, px(w, h), &vec![0; n])
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            [
                Monochrome.bytes_per_pixel(),
                Polychrome.bytes_per_pixel(),
                Subpixel.bytes_per_pixel()
            ],
            [1, 4, 4]
        );
        for (w, h, dedicated) in [
            (0, 0, false),
            (512, 512, false),
            (513, 1, true),
            (1, 513, true),
        ] {
            assert_eq!(is_dedicated_atlas_size(px(w, h)), dedicated);
        }
        assert_eq!(
            device_size_to_etagere(px(17, 43)),
            etagere::Size::new(17, 43)
        );
        assert_eq!(
            etagere_point_to_device(etagere::Point::new(19, 83)),
            point(DevicePixels(19), DevicePixels(83))
        );
        for (k, w, h, len, want) in [
            (Monochrome, 3, 2, 6, 6),
            (Monochrome, 3, 2, 9, 6),
            (Polychrome, 3, 2, 24, 24),
            (Subpixel, 2, 3, 24, 24),
        ] {
            assert_eq!(
                validate_atlas_tile_upload(k, px(w, h), &vec![0; len]).unwrap(),
                want
            );
        }
        assert_eq!(
            err(Monochrome, 3, 2, 5),
            "atlas upload byte length is 5, expected at least 6"
        );
        assert_eq!(
            err(Polychrome, 3, 2, 23),
            "atlas upload byte length is 23, expected at least 24"
        );
        for (w, h) in [
            (0, 1),
            (1, 0),
            (-1, 2),
            (2, -1),
            (i32::MIN, 1),
            (1, i32::MIN),
        ] {
            assert_eq!(
                err(Polychrome, w, h, 0),
                "atlas dimensions must be positive"
            );
        }
        assert!(validate_atlas_tile_upload(Polychrome, px(i32::MAX, i32::MAX), &[]).is_err());
    }
}
