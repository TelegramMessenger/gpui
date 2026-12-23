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
}
