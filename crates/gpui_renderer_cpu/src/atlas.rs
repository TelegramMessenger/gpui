use std::{borrow::Cow, cell::RefCell};

use anyhow::{Result, ensure};
use gpui::{
    AtlasBackend, AtlasEntry, AtlasInvalidationFlag, AtlasKey, AtlasState, AtlasTextureId,
    AtlasTextureKind, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point, RenderSvgParams, Size,
    SvgAlphaMask, TileId, point,
};

#[cfg(gpui_frame_damage)]
use gpui::AtlasChanges;

use crate::sample::{Texel, Tile};

mod thumbnails;

/// The largest side of an image. There is no hardware limit, but callers scale down what doesn't
/// fit, and nothing on a screen needs more.
const MAX_TEXTURE_SIZE: DevicePixels = DevicePixels(16384);

/// Glyphs and images in ordinary memory, each in an allocation of its own.
///
/// Sprites are drawn one after another, so nothing is gained by packing them into pages. To the
/// outside, all tiles of a kind are in the same texture, as if that were endless. Scenes sort the
/// sprites of a layer by their texture, so with a single one they keep the order they were painted
/// in, and a paragraph is one batch.
pub struct CpuAtlas {
    state: RefCell<AtlasState<Textures>>,
    glyphs_invalidated: AtlasInvalidationFlag,
}

#[derive(Default)]
struct Textures {
    /// How much a glyph covers of each pixel.
    monochrome: TileList<u8>,
    /// `0xAARRGGBB` for each pixel of an image.
    polychrome: TileList<u32>,
    thumbnails: thumbnails::Thumbnails,
    /// How much a glyph covers of the blue, green and red subpixels, in the same format.
    subpixel: TileList<u32>,
    #[cfg(gpui_frame_damage)]
    changes: AtlasChanges,
}

struct TileList<T> {
    tiles: Vec<Option<StoredTile<T>>>,
    free: Vec<usize>,
    bytes: usize,
}

struct StoredTile<T> {
    /// Padded like those of a [`Tile`].
    texels: Vec<T>,
    stride: usize,
    width: usize,
    height: usize,
    /// Whether every pixel of an image hides what is under it.
    is_opaque: bool,
}

impl<T> Default for TileList<T> {
    fn default() -> Self {
        Self {
            tiles: Vec::new(),
            free: Vec::new(),
            bytes: 0,
        }
    }
}

impl<T: Texel> StoredTile<T> {
    fn new<P>(width: usize, height: usize, pixels: &[P], convert: impl Fn(&P) -> T) -> Self {
        let mut texels = Vec::new();
        let tile = Tile::build(&mut texels, width, height, |y, row| {
            let pixels = &pixels[y * width..][..width];
            for (texel, pixel) in row.iter_mut().zip(pixels) {
                *texel = convert(pixel);
            }
        });
        Self {
            stride: tile.stride,
            texels,
            width,
            height,
            is_opaque: false,
        }
    }
}

/// Every tile has a square of the endless texture for itself, so its place tells its index.
const CELL: i32 = MAX_TEXTURE_SIZE.0;
const CELLS_PER_ROW: usize = 1 << 16;

fn origin_of(index: usize) -> Point<DevicePixels> {
    let position = |cell: usize| DevicePixels(cell as i32 * CELL);
    point(
        position(index % CELLS_PER_ROW),
        position(index / CELLS_PER_ROW),
    )
}

fn index_of(origin: Point<DevicePixels>) -> usize {
    let cell = |position: DevicePixels| (position.0 / CELL) as usize;
    cell(origin.y) * CELLS_PER_ROW + cell(origin.x)
}

impl<T> TileList<T> {
    fn insert(&mut self, tile: StoredTile<T>) -> Point<DevicePixels> {
        self.bytes += size_of_val(tile.texels.as_slice());
        let index = match self.free.pop() {
            Some(index) => {
                self.tiles[index] = Some(tile);
                index
            }
            None => {
                self.tiles.push(Some(tile));
                self.tiles.len() - 1
            }
        };
        origin_of(index)
    }

    fn remove(&mut self, origin: Point<DevicePixels>) -> bool {
        let index = index_of(origin);
        let Some(tile) = self.tiles.get_mut(index).and_then(Option::take) else {
            return false;
        };
        self.bytes -= size_of_val(tile.texels.as_slice());
        self.free.push(index);
        true
    }

    /// Releases the places after the last tile, once most of a large list is free.
    fn trim(&mut self) {
        /// How many places are kept for the next tiles.
        const ROOM: usize = 256;
        if self.tiles.len() <= ROOM || self.free.len() < self.tiles.len() / 4 * 3 {
            return;
        }
        let used = self.tiles.iter().rposition(Option::is_some);
        let used = used.map_or(0, |last| last + 1);
        if used < self.tiles.len() {
            self.tiles.truncate(used);
            self.tiles.shrink_to(used + ROOM);
            self.free.retain(|index| *index < used);
            self.free.shrink_to(used + ROOM);
        }
    }

    /// The part of a tile that a sprite shows and whether it is opaque, unless the tile was
    /// removed. A cached view can still paint such a tile once.
    fn get(&self, bounds: &Bounds<DevicePixels>) -> Option<(Tile<'_, T>, bool)> {
        let stored = self.tiles.get(index_of(bounds.origin))?.as_ref()?;
        let left = (bounds.origin.x.0 % CELL) as usize;
        let top = (bounds.origin.y.0 % CELL) as usize;
        let width = bounds.size.width.0.max(0) as usize;
        let height = bounds.size.height.0.max(0) as usize;
        let fits = left + width <= stored.width && top + height <= stored.height;
        (fits && width > 0 && height > 0).then(|| {
            let tile = Tile {
                texels: &stored.texels[top * stored.stride + left..],
                stride: stored.stride,
                width,
                height,
                is_padded: left == 0 && width == stored.width,
            };
            (tile, stored.is_opaque)
        })
    }
}

/// The tiles while a frame is drawn.
#[derive(Clone, Copy)]
pub(crate) struct Tiles<'a>(&'a Textures);

impl<'a> Tiles<'a> {
    pub(crate) fn monochrome(self, tile: &AtlasTile) -> Option<Tile<'a, u8>> {
        let (tile, _) = self.0.monochrome.get(&tile.bounds)?;
        Some(tile)
    }

    pub(crate) fn subpixel(self, tile: &AtlasTile) -> Option<Tile<'a, u32>> {
        let (tile, _) = self.0.subpixel.get(&tile.bounds)?;
        Some(tile)
    }

    /// The pixels of an image and whether all of them are opaque.
    pub(crate) fn polychrome(self, tile: &AtlasTile) -> Option<(Tile<'a, u32>, bool)> {
        self.0.polychrome.get(&tile.bounds)
    }
}

impl Default for CpuAtlas {
    fn default() -> Self {
        let state = AtlasState::new(Textures::default());
        let glyphs_invalidated = state.glyphs_invalidated_flag();
        Self {
            state: RefCell::new(state),
            glyphs_invalidated,
        }
    }
}

impl CpuAtlas {
    #[cfg(gpui_frame_damage)]
    /// Takes the tiles that were written or removed since the last frame.
    pub(crate) fn take_changes(&self) -> AtlasChanges {
        std::mem::take(&mut self.state.borrow_mut().backend.changes)
    }

    #[cfg(gpui_frame_damage)]
    /// Whether a tile was written or removed since the last frame.
    pub(crate) fn changed_since_frame(&self) -> bool {
        !self.state.borrow().backend.changes.is_empty()
    }

    /// Calls `draw` with the tiles.
    pub(crate) fn with_tiles<T>(&self, draw: impl FnOnce(Tiles<'_>) -> T) -> T {
        let mut state = self.state.borrow_mut();
        let thumbnails = &mut state.backend.thumbnails;
        thumbnails.frame = thumbnails.frame.wrapping_add(1);
        draw(Tiles(&state.backend))
    }
}

impl PlatformAtlas for CpuAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
    ) -> Result<Option<AtlasTile>> {
        self.state.borrow_mut().get_or_insert_with(key, build)
    }

    fn get_or_insert_svg_with(
        &self,
        key: RenderSvgParams,
        build: &mut dyn FnMut() -> Result<Option<SvgAlphaMask>>,
    ) -> Result<Option<AtlasEntry>> {
        self.state.borrow_mut().get_or_insert_svg_with(key, build)
    }

    fn max_texture_dimension(&self) -> DevicePixels {
        MAX_TEXTURE_SIZE
    }

    fn remove(&self, key: &AtlasKey) {
        self.state.borrow_mut().remove(key);
    }

    fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
        self.state.borrow_mut().remove_where(predicate);
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.state.borrow().texture_bytes(texture_id)
    }

    fn trim_tile_index(&self) {
        let mut state = self.state.borrow_mut();
        state.trim_tile_index();
        let textures = &mut state.backend;
        textures.monochrome.trim();
        textures.polychrome.trim();
        textures.subpixel.trim();
    }

    fn take_glyphs_invalidated(&self) -> bool {
        self.glyphs_invalidated.take()
    }
}

impl AtlasBackend for Textures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        _is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> Result<AtlasTile> {
        let bytes_per_pixel = match kind {
            AtlasTextureKind::Monochrome => 1,
            AtlasTextureKind::Polychrome | AtlasTextureKind::Subpixel => 4,
        };
        let (width, height) = (size.width.0, size.height.0);
        ensure!(
            width > 0
                && height > 0
                && width <= MAX_TEXTURE_SIZE.0
                && height <= MAX_TEXTURE_SIZE.0
                && bytes.len() == width as usize * height as usize * bytes_per_pixel,
            "{} bytes don't make a tile of {width} by {height} pixels",
            bytes.len()
        );
        let (width, height) = (width as usize, height as usize);
        let colors = || {
            let pixels = bytes.as_chunks().0;
            StoredTile::new(width, height, pixels, |bytes| u32::from_le_bytes(*bytes))
        };
        let origin = match kind {
            AtlasTextureKind::Monochrome => {
                self.monochrome
                    .insert(StoredTile::new(width, height, bytes, |byte| *byte))
            }
            AtlasTextureKind::Polychrome => {
                let mut tile = colors();
                tile.is_opaque = bytes.iter().skip(3).step_by(4).all(|alpha| *alpha == 0xff);
                self.polychrome.insert(tile)
            }
            AtlasTextureKind::Subpixel => self.subpixel.insert(colors()),
        };
        let texture_id = AtlasTextureId { index: 0, kind };
        let bounds = Bounds { origin, size };
        #[cfg(gpui_frame_damage)]
        self.changes.add(texture_id, bounds);
        Ok(AtlasTile {
            texture_id,
            tile_id: TileId(index_of(origin) as u32),
            padding: 0,
            bounds,
        })
    }

    fn remove(&mut self, tile: AtlasTile) {
        let origin = tile.bounds.origin;
        let _was_there = match tile.texture_id.kind {
            AtlasTextureKind::Monochrome => self.monochrome.remove(origin),
            AtlasTextureKind::Polychrome => {
                self.thumbnails.remove(origin);
                self.polychrome.remove(origin)
            }
            AtlasTextureKind::Subpixel => self.subpixel.remove(origin),
        };
        #[cfg(gpui_frame_damage)]
        if _was_there {
            self.changes.add(tile.texture_id, tile.bounds);
        }
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        match texture_id.kind {
            AtlasTextureKind::Monochrome => self.monochrome.bytes,
            AtlasTextureKind::Polychrome => self.polychrome.bytes + self.thumbnails.bytes(),
            AtlasTextureKind::Subpixel => self.subpixel.bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use gpui::{ImageId, RenderImageParams, size};

    #[test]
    fn a_closed_gallery_leaves_no_places_for_its_images() -> Result<()> {
        let atlas = CpuAtlas::default();
        let key = |id| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            })
        };
        let insert = |id: usize| {
            let extent = size(DevicePixels(1), DevicePixels(1));
            let texel = (id as u32).to_le_bytes();
            atlas.get_or_insert_with(key(id), &mut || Ok(Some((extent, texel.to_vec().into()))))
        };
        let places = || {
            let state = atlas.state.borrow();
            let TileList { tiles, free, .. } = &state.backend.polychrome;
            (tiles.capacity(), free.capacity())
        };
        let kept = insert(0)?.context("the atlas has no tile")?;
        for id in 1..4096 {
            insert(id)?;
        }
        atlas.trim_tile_index();
        assert!(places().0 >= 4096);
        for id in 1..4096 {
            atlas.remove(&key(id));
        }
        atlas.trim_tile_index();
        let (tiles, free) = places();
        assert!(
            tiles < 512 && free < 512,
            "{tiles} places, {free} free ones"
        );

        // What is left keeps its place, and new tiles get places of their own.
        assert_eq!(insert(0)?, Some(kept));
        for id in 5000..5010 {
            let tile = insert(id)?.context("the atlas has no tile")?;
            atlas.with_tiles(|tiles| {
                for (tile, texel) in [(tile, id as u32), (kept, 0)] {
                    let (shown, _) = tiles.polychrome(&tile).context("the tile has no pixels")?;
                    assert_eq!(shown.texels[0], texel);
                }
                anyhow::Ok(())
            })?;
        }
        Ok(())
    }
}
