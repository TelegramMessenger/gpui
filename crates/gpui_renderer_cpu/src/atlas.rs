use std::{borrow::Cow, cell::RefCell, mem, ops::Deref, sync::Arc};

use anyhow::{Result, ensure};
use gpui::{
    AtlasBackend, AtlasEntry, AtlasInvalidationFlag, AtlasKey, AtlasState, AtlasTextureId,
    AtlasTextureKind, AtlasTile, Bounds, DevicePixels, MAX_SPARE_TEXTURE_BYTES, MAX_SPARE_TEXTURES,
    PlatformAtlas, Point, RenderImageParams, RenderSvgParams, Size, SvgAlphaMask, TileId,
    is_dedicated_atlas_size, point,
};

#[cfg(gpui_frame_damage)]
use gpui::AtlasChanges;

use crate::sample::{BLOCK, Texel, Tile};

mod thumbnails;
pub(crate) use thumbnails::Thumbnail;

/// The largest side of an image. There is no hardware limit, but callers scale down what doesn't
/// fit, and nothing on a screen needs more.
const MAX_TEXTURE_SIZE: DevicePixels = DevicePixels(16384);

fn is_large_image(kind: AtlasTextureKind, is_image: bool, size: Size<DevicePixels>) -> bool {
    is_image && kind == AtlasTextureKind::Polychrome && is_dedicated_atlas_size(size)
}

/// Glyphs and images in ordinary memory, each in an allocation of its own.
///
/// Images are drawn from the pixels that the app decoded, unless their colors have to be multiplied
/// by their alpha first.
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
    /// The storage of large pictures that were removed, for the next picture of the same size.
    spare_polychrome: Vec<SpareTile>,
    /// The sizes of large pictures that were added since the last frame.
    large_images_since_frame: Vec<Size<DevicePixels>>,
    #[cfg(gpui_frame_damage)]
    changes: AtlasChanges,
}

/// The storage of a removed large picture. A video releases its last picture and adds one of the
/// same size for every frame, and a new allocation costs more time than overwriting it.
struct SpareTile {
    width: usize,
    height: usize,
    texels: Vec<u32>,
}

impl SpareTile {
    fn byte_size(&self) -> usize {
        size_of_val(self.texels.as_slice())
    }

    fn has_size(&self, size: Size<DevicePixels>) -> bool {
        self.width == size.width.0 as usize && self.height == size.height.0 as usize
    }
}

impl Textures {
    fn spare_polychrome(&mut self, tile: StoredTile<u32>) {
        // Shared pixels belong to an image, so nothing can be written over them.
        let Texels::Owned(texels) = tile.texels else {
            return;
        };
        let spare_bytes: usize = self.spare_polychrome.iter().map(SpareTile::byte_size).sum();
        let bytes = size_of_val(texels.as_slice());
        if self.spare_polychrome.len() < MAX_SPARE_TEXTURES
            && spare_bytes.saturating_add(bytes) <= MAX_SPARE_TEXTURE_BYTES
        {
            self.spare_polychrome.push(SpareTile {
                width: tile.width,
                height: tile.height,
                texels,
            });
        }
    }

    fn take_spare_polychrome(&mut self, width: usize, height: usize) -> Option<Vec<u32>> {
        let index = self
            .spare_polychrome
            .iter()
            .position(|spare| spare.width == width && spare.height == height)?;
        Some(self.spare_polychrome.remove(index).texels)
    }

    /// Expects as many new pictures as were added since the last frame, and frees the other spare
    /// storage. So nothing is kept once a video stops or changes its size.
    fn trim_spare_textures(&mut self) {
        let added = mem::take(&mut self.large_images_since_frame);
        let mut expected = added;
        self.spare_polychrome.retain(|spare| {
            let index = expected.iter().position(|&size| spare.has_size(size));
            index.map(|index| expected.swap_remove(index)).is_some()
        });
    }
}

struct TileList<T> {
    tiles: Vec<Option<StoredTile<T>>>,
    free: Vec<usize>,
    bytes: usize,
}

enum Texels<T> {
    /// Padded like those of a [`Tile`].
    Owned(Vec<T>),
    /// The pixels of an image itself, without padding. They were checked to be readable as texels,
    /// and stay where they are and as they are while they are shared.
    Shared(Arc<Vec<u8>>),
}

impl<T: Texel> Deref for Texels<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Self::Owned(texels) => texels,
            Self::Shared(pixels) => bytemuck::cast_slice(pixels),
        }
    }
}

struct StoredTile<T> {
    texels: Texels<T>,
    stride: usize,
    width: usize,
    height: usize,
    /// Whether every pixel of an image hides what is under it.
    is_opaque: bool,
    /// Whether this is a large picture whose storage can serve the next one.
    is_large_image: bool,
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
            texels: Texels::Owned(texels),
            width,
            height,
            is_opaque: false,
            is_large_image: false,
        }
    }
}

impl StoredTile<u32> {
    fn from_bgra(spare: Option<Vec<u32>>, width: usize, height: usize, pixels: &[[u8; 4]]) -> Self {
        let mut is_opaque = true;
        let (texels, stride) = match spare {
            Some(mut texels) => {
                let tile = Tile::refill(&mut texels, width, height, |y, row| {
                    copy_bgra_row(row, &pixels[y * width..][..width], &mut is_opaque);
                });
                let stride = tile.stride;
                (texels, stride)
            }
            None => {
                let stride = width.next_multiple_of(BLOCK);
                let mut texels = Vec::with_capacity(stride * height);
                let padding = &[0u32; BLOCK][..stride - width];
                for src in pixels.chunks_exact(width) {
                    if is_opaque {
                        let mut joined = u32::MAX;
                        texels.extend(src.iter().map(|bytes| {
                            let value = u32::from_le_bytes(*bytes);
                            joined &= value;
                            value
                        }));
                        if joined >> 24 != 0xff {
                            is_opaque = false;
                        }
                    } else {
                        texels.extend(src.iter().map(|bytes| u32::from_le_bytes(*bytes)));
                    }
                    if !padding.is_empty() {
                        texels.extend_from_slice(padding);
                    }
                }
                (texels, stride)
            }
        };
        Self {
            stride,
            texels: Texels::Owned(texels),
            width,
            height,
            is_opaque,
            is_large_image: false,
        }
    }

    /// Draws an image from `pixels` themselves, if they can be read as texels where they are.
    fn share(width: usize, height: usize, pixels: &Arc<Vec<u8>>) -> Option<Self> {
        let texels = bytemuck::try_cast_slice::<u8, u32>(pixels).ok()?;
        if cfg!(target_endian = "big") || texels.len() != width.checked_mul(height)? {
            return None;
        }
        let mut tile = Self {
            texels: Texels::Shared(pixels.clone()),
            stride: width,
            width,
            height,
            is_opaque: false,
            is_large_image: false,
        };
        tile.is_opaque = tile.has_only_opaque_colors();
        Some(tile)
    }

    /// Joins a whole row before it looks, which the compiler turns into a few wide instructions.
    fn has_only_opaque_colors(&self) -> bool {
        self.texels.chunks_exact(self.stride).all(|row| {
            let (blocks, rest) = row[..self.width].as_chunks::<16>();
            let mut joined = u32::MAX;
            for block in blocks {
                for &texel in block {
                    joined &= texel;
                }
            }
            for &texel in rest {
                joined &= texel;
            }
            joined >> 24 == 0xff
        })
    }
}

fn copy_bgra_row(dst: &mut [u32], src: &[[u8; 4]], is_opaque: &mut bool) {
    if *is_opaque {
        let (dst_blocks, dst_rest) = dst.as_chunks_mut::<16>();
        let (src_blocks, src_rest) = src.as_chunks::<16>();
        let mut joined = u32::MAX;
        for (out, input) in dst_blocks.iter_mut().zip(src_blocks) {
            for (texel, bytes) in out.iter_mut().zip(input) {
                let value = u32::from_le_bytes(*bytes);
                *texel = value;
                joined &= value;
            }
        }
        for (texel, bytes) in dst_rest.iter_mut().zip(src_rest) {
            let value = u32::from_le_bytes(*bytes);
            *texel = value;
            joined &= value;
        }
        if joined >> 24 != 0xff {
            *is_opaque = false;
        }
    } else {
        for (texel, bytes) in dst.iter_mut().zip(src) {
            *texel = u32::from_le_bytes(*bytes);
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

impl<T: Texel> TileList<T> {
    fn insert(&mut self, tile: StoredTile<T>) -> Point<DevicePixels> {
        self.bytes += size_of_val(&*tile.texels);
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

    fn remove(&mut self, origin: Point<DevicePixels>) -> Option<StoredTile<T>> {
        let index = index_of(origin);
        let tile = self.tiles.get_mut(index)?.take()?;
        self.bytes -= size_of_val(&*tile.texels);
        self.free.push(index);
        Some(tile)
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
                is_padded: left == 0
                    && width == stored.width
                    && stored.stride.is_multiple_of(BLOCK),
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

    /// Calls `draw` with the tiles for the next frame of a window with this many `pixels`.
    pub(crate) fn with_tiles<T>(&self, pixels: usize, draw: impl FnOnce(Tiles<'_>) -> T) -> T {
        let mut state = self.state.borrow_mut();
        state.backend.thumbnails.begin_frame(pixels);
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

    fn share_image(
        &self,
        key: RenderImageParams,
        size: Size<DevicePixels>,
        pixels: &Arc<Vec<u8>>,
        is_premultiplied: bool,
    ) -> Result<Option<AtlasTile>> {
        self.state.borrow_mut().insert_image_with(key, |textures| {
            Ok(textures.share_image(size, pixels, is_premultiplied))
        })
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
        textures.trim_spare_textures();
        textures.monochrome.trim();
        textures.polychrome.trim();
        textures.subpixel.trim();
    }

    fn release_spare_textures(&self) {
        let spares = &mut self.state.borrow_mut().backend.spare_polychrome;
        spares.clear();
        spares.shrink_to_fit();
    }

    fn take_glyphs_invalidated(&self) -> bool {
        self.glyphs_invalidated.take()
    }
}

impl Textures {
    fn share_image(
        &mut self,
        size: Size<DevicePixels>,
        pixels: &Arc<Vec<u8>>,
        is_premultiplied: bool,
    ) -> Option<AtlasTile> {
        let (width, height) = (size.width.0, size.height.0);
        if !(1..=MAX_TEXTURE_SIZE.0).contains(&width) || !(1..=MAX_TEXTURE_SIZE.0).contains(&height)
        {
            return None;
        }
        let tile = StoredTile::share(width as usize, height as usize, pixels)?;
        if !tile.is_opaque && !is_premultiplied {
            return None;
        }
        let origin = self.polychrome.insert(tile);
        Some(self.inserted(AtlasTextureKind::Polychrome, origin, size))
    }

    /// The tile that was just stored at `origin`.
    fn inserted(
        &mut self,
        kind: AtlasTextureKind,
        origin: Point<DevicePixels>,
        size: Size<DevicePixels>,
    ) -> AtlasTile {
        let texture_id = AtlasTextureId { index: 0, kind };
        let bounds = Bounds { origin, size };
        #[cfg(gpui_frame_damage)]
        self.changes.add(texture_id, bounds);
        AtlasTile {
            texture_id,
            tile_id: TileId(index_of(origin) as u32),
            padding: 0,
            bounds,
        }
    }
}

impl AtlasBackend for Textures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> Result<AtlasTile> {
        let bytes_per_pixel = kind.bytes_per_pixel();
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
        let origin = match kind {
            AtlasTextureKind::Monochrome => {
                self.monochrome
                    .insert(StoredTile::new(width, height, bytes, |byte| *byte))
            }
            AtlasTextureKind::Polychrome => {
                let pixels = bytes.as_chunks().0;
                let large = is_large_image(kind, is_image, size);
                if large {
                    self.large_images_since_frame.push(size);
                }
                let spare = large
                    .then(|| self.take_spare_polychrome(width, height))
                    .flatten();
                let mut tile = StoredTile::from_bgra(spare, width, height, pixels);
                tile.is_large_image = large;
                self.polychrome.insert(tile)
            }
            AtlasTextureKind::Subpixel => {
                let pixels = bytes.as_chunks().0;
                self.subpixel
                    .insert(StoredTile::new(width, height, pixels, |bytes| {
                        u32::from_le_bytes(*bytes)
                    }))
            }
        };
        Ok(self.inserted(kind, origin, size))
    }

    fn remove(&mut self, tile: AtlasTile) {
        let origin = tile.bounds.origin;
        let _was_there = match tile.texture_id.kind {
            AtlasTextureKind::Monochrome => self.monochrome.remove(origin).is_some(),
            AtlasTextureKind::Polychrome => {
                self.thumbnails.remove(origin);
                match self.polychrome.remove(origin) {
                    Some(tile) => {
                        if tile.is_large_image {
                            self.spare_polychrome(tile);
                        }
                        true
                    }
                    None => false,
                }
            }
            AtlasTextureKind::Subpixel => self.subpixel.remove(origin).is_some(),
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
    use gpui::{ImageId, size};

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
            atlas.with_tiles(0, |tiles| {
                for (tile, texel) in [(tile, id as u32), (kept, 0)] {
                    let (shown, _) = tiles.polychrome(&tile).context("the tile has no pixels")?;
                    assert_eq!(shown.texels[0], texel);
                }
                anyhow::Ok(())
            })?;
        }
        Ok(())
    }

    fn image_params(id: usize) -> RenderImageParams {
        RenderImageParams {
            image_id: ImageId(id),
            frame_index: 0,
        }
    }

    fn image_key(id: usize) -> AtlasKey {
        AtlasKey::Image(image_params(id))
    }

    fn picture(width: usize, height: usize, seed: u8) -> Vec<u8> {
        (0..width * height)
            .flat_map(|index| {
                let x = (index % width) as u8;
                let y = (index / width) as u8;
                [x.wrapping_add(seed), y.wrapping_add(seed), seed, 0xff]
            })
            .collect()
    }

    fn insert_picture(
        atlas: &CpuAtlas,
        id: usize,
        width: usize,
        height: usize,
        bytes: &[u8],
    ) -> Result<AtlasTile> {
        let extent = size(DevicePixels(width as i32), DevicePixels(height as i32));
        atlas
            .get_or_insert_with(image_key(id), &mut || {
                Ok(Some((extent, Cow::Borrowed(bytes))))
            })?
            .context("the atlas has no tile")
    }

    #[test]
    fn an_image_is_opaque_only_if_every_pixel_is_opaque() {
        for width in [1usize, 3, 4, 5, 16, 17, 33] {
            let height = 3;
            let stride = width.next_multiple_of(crate::sample::BLOCK);
            for padding_alpha in [0, 0x7f, 0xff] {
                let mut texels =
                    vec![u32::from_le_bytes([0, 0, 0, padding_alpha]); stride * height];
                for y in 0..height {
                    for x in 0..width {
                        texels[y * stride + x] = u32::from_le_bytes([x as u8, y as u8, 0x55, 0xff]);
                    }
                }
                let tile = StoredTile {
                    texels: Texels::Owned(texels.clone()),
                    stride,
                    width,
                    height,
                    is_opaque: false,
                    is_large_image: false,
                };
                assert!(tile.has_only_opaque_colors(), "width {width}");

                let positions = [
                    (0, 0),
                    (width - 1, 0),
                    (0, height - 1),
                    (width - 1, height - 1),
                    (width / 2, height / 2),
                ];
                for (x, y) in positions {
                    let mut texels = texels.clone();
                    texels[y * stride + x] = u32::from_le_bytes([1, 2, 3, 0xfe]);
                    let tile = StoredTile {
                        texels: Texels::Owned(texels),
                        stride,
                        width,
                        height,
                        is_opaque: false,
                        is_large_image: false,
                    };
                    assert!(
                        !tile.has_only_opaque_colors(),
                        "width {width}, pixel {x},{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn pictures_are_opaque_when_inserted_with_opaque_pixels() -> Result<()> {
        for width in [1, 3, 4, 5, 16, 17] {
            let atlas = CpuAtlas::default();
            let bytes = picture(width, 2, 7);
            let tile = insert_picture(&atlas, 0, width, 2, &bytes)?;
            atlas.with_tiles(0, |tiles| {
                let (_, is_opaque) = tiles.polychrome(&tile).context("the tile has no pixels")?;
                assert!(is_opaque, "width {width}");
                anyhow::Ok(())
            })?;
            let mut transparent = bytes;
            transparent[(width * 2 / 2 + width / 2) * 4 + 3] = 0xfe;
            let tile = insert_picture(&atlas, 1, width, 2, &transparent)?;
            atlas.with_tiles(0, |tiles| {
                let (_, is_opaque) = tiles.polychrome(&tile).context("the tile has no pixels")?;
                assert!(!is_opaque, "width {width}");
                anyhow::Ok(())
            })?;
        }
        Ok(())
    }

    fn spare_count(atlas: &CpuAtlas) -> usize {
        atlas.state.borrow().backend.spare_polychrome.len()
    }

    fn spare_bytes(atlas: &CpuAtlas) -> usize {
        atlas
            .state
            .borrow()
            .backend
            .spare_polychrome
            .iter()
            .map(SpareTile::byte_size)
            .sum()
    }

    fn stored_tile(atlas: &CpuAtlas, tile: &AtlasTile) -> (Vec<u32>, usize, bool) {
        let state = atlas.state.borrow();
        let index = index_of(tile.bounds.origin);
        let stored = state.backend.polychrome.tiles[index]
            .as_ref()
            .expect("the tile is stored");
        (stored.texels.to_vec(), stored.stride, stored.is_opaque)
    }

    fn stored_texels_ptr(atlas: &CpuAtlas, tile: &AtlasTile) -> *const u32 {
        let state = atlas.state.borrow();
        let index = index_of(tile.bounds.origin);
        state.backend.polychrome.tiles[index]
            .as_ref()
            .expect("the tile is stored")
            .texels
            .as_ptr()
    }

    #[test]
    fn an_image_is_drawn_from_its_own_pixels() -> Result<()> {
        for (width, height) in [(1, 1), (7, 5), (64, 48), (513, 3), (800, 600)] {
            for is_premultiplied in [false, true] {
                let atlas = CpuAtlas::default();
                let params = image_params(0);
                let extent = size(DevicePixels(width as i32), DevicePixels(height as i32));
                let mut pixels = picture(width, height, 1);
                if is_premultiplied {
                    pixels[..4].fill(0x40);
                }
                let pixels = Arc::new(pixels);
                let share = || atlas.share_image(params, extent, &pixels, is_premultiplied);
                let tile = share()?.context("the pixels were not shared")?;
                assert_eq!(
                    stored_texels_ptr(&atlas, &tile).addr(),
                    pixels.as_ptr().addr()
                );
                let (texels, _, is_opaque) = stored_tile(&atlas, &tile);
                assert_eq!(bytemuck::cast_slice::<u32, u8>(&texels), &pixels[..]);
                assert_eq!(is_opaque, !is_premultiplied);
                assert_eq!(share()?, Some(tile));
                assert_eq!(Arc::strong_count(&pixels), 2);

                // Nothing is written into the pixels of an image, not even once it is gone.
                atlas.remove(&AtlasKey::Image(params));
                assert_eq!(Arc::strong_count(&pixels), 1);
                assert_eq!(spare_count(&atlas), 0);
            }
        }
        Ok(())
    }

    #[test]
    fn an_image_whose_colors_have_to_change_is_copied() -> Result<()> {
        let atlas = CpuAtlas::default();
        let extent = size(DevicePixels(8), DevicePixels(2));
        let mut pixels = picture(8, 2, 1);
        pixels[3] = 0xfe;
        let pixels = Arc::new(pixels);
        assert_eq!(
            atlas.share_image(image_params(0), extent, &pixels, false)?,
            None
        );
        for (width, height) in [(0, 0), (8, 3), (MAX_TEXTURE_SIZE.0 + 1, 1)] {
            let extent = size(DevicePixels(width), DevicePixels(height));
            assert_eq!(
                atlas.share_image(image_params(0), extent, &pixels, true)?,
                None
            );
        }
        assert_eq!(Arc::strong_count(&pixels), 1);

        // The tile of the copy is found as well.
        let copy = insert_picture(&atlas, 0, 8, 2, &pixels)?;
        assert_eq!(
            atlas.share_image(image_params(0), extent, &pixels, false)?,
            Some(copy)
        );
        assert_eq!(Arc::strong_count(&pixels), 1);
        Ok(())
    }

    #[test]
    fn a_large_picture_takes_over_the_storage_of_the_previous_one() -> Result<()> {
        let atlas = CpuAtlas::default();
        let (width, height) = (513, 3);
        let first_bytes = picture(width, height, 1);
        let first = insert_picture(&atlas, 0, width, height, &first_bytes)?;
        let pointer = stored_texels_ptr(&atlas, &first);
        let (first_texels, stride, is_opaque) = stored_tile(&atlas, &first);
        assert!(is_opaque);
        assert_eq!(stride, 516);
        for row in first_texels.chunks_exact(stride) {
            assert!(row[width..].iter().all(|&texel| texel == 0));
        }
        atlas.trim_tile_index();
        atlas.remove(&image_key(0));
        assert_eq!(spare_count(&atlas), 1);

        let second_bytes = picture(width, height, 2);
        let second = insert_picture(&atlas, 1, width, height, &second_bytes)?;
        assert_eq!(stored_texels_ptr(&atlas, &second), pointer);
        let (second_texels, second_stride, is_opaque) = stored_tile(&atlas, &second);
        assert!(is_opaque);
        assert_eq!(second_stride, stride);
        let fresh = StoredTile::new(width, height, second_bytes.as_chunks().0, |bytes| {
            u32::from_le_bytes(*bytes)
        });
        assert_eq!(second_texels, *fresh.texels);
        for row in second_texels.chunks_exact(stride) {
            assert!(row[width..].iter().all(|&texel| texel == 0));
        }

        // A spare is kept only while a picture of its size was added since the last frame.
        atlas.remove(&image_key(1));
        atlas.trim_tile_index();
        assert_eq!(spare_count(&atlas), 1);
        atlas.trim_tile_index();
        assert_eq!(spare_count(&atlas), 0);
        Ok(())
    }

    #[test]
    fn clearing_the_atlas_frees_spare_storage() -> Result<()> {
        let atlas = CpuAtlas::default();
        let (width, height) = (800, 600);
        let bytes = picture(width, height, 5);
        insert_picture(&atlas, 0, width, height, &bytes)?;
        atlas.remove(&image_key(0));
        assert_eq!(spare_count(&atlas), 1);
        atlas.state.borrow_mut().clear(|textures| {
            *textures = Textures::default();
        });
        assert_eq!(spare_count(&atlas), 0);
        Ok(())
    }

    #[test]
    fn only_large_pictures_keep_spare_storage() -> Result<()> {
        for (width, height) in [(300, 300), (512, 512), (513, 1), (1, 513), (512, 513)] {
            let atlas = CpuAtlas::default();
            let bytes = picture(width, height, 3);
            insert_picture(&atlas, 0, width, height, &bytes)?;
            atlas.remove(&image_key(0));
            let expected = usize::from(width > 512 || height > 512);
            assert_eq!(spare_count(&atlas), expected, "{width} by {height}");
        }

        let atlas = CpuAtlas::default();
        let bytes = picture(600, 600, 4);
        let extent = size(DevicePixels(600), DevicePixels(600));
        let glyph = AtlasKey::Glyph(gpui::RenderGlyphParams {
            font_id: gpui::FontId(0),
            glyph_id: gpui::GlyphId(1),
            font_size: gpui::Pixels::from(64.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        });
        atlas.get_or_insert_with(glyph.clone(), &mut || {
            Ok(Some((extent, Cow::Borrowed(&bytes))))
        })?;
        atlas.remove(&glyph);
        assert_eq!(spare_count(&atlas), 0);
        Ok(())
    }

    #[test]
    fn few_large_pictures_keep_spare_storage() -> Result<()> {
        for (extent, expected) in [
            ((800, 600), 4),
            ((2048, 2048), 2),
            ((4096, 2048), 1),
            ((4032, 3024), 0),
        ] {
            let atlas = CpuAtlas::default();
            let (width, height) = extent;
            let bytes = vec![0xff; width * height * 4];
            for id in 0..6 {
                insert_picture(&atlas, id, width, height, &bytes)?;
            }
            for id in 0..6 {
                atlas.remove(&image_key(id));
            }
            assert_eq!(spare_count(&atlas), expected, "{width} by {height}");
            assert!(spare_bytes(&atlas) <= MAX_SPARE_TEXTURE_BYTES);
            atlas.trim_tile_index();
            assert_eq!(spare_count(&atlas), expected, "{width} by {height}");
            atlas.trim_tile_index();
            assert_eq!(spare_count(&atlas), 0, "{width} by {height}");
        }
        Ok(())
    }

    #[test]
    fn spare_storage_matches_the_sizes_added_in_a_frame() -> Result<()> {
        let atlas = CpuAtlas::default();
        let (width, height) = (800, 600);
        let bytes = vec![0xff; width * height * 4];
        for id in 0..4 {
            insert_picture(&atlas, id, width, height, &bytes)?;
        }
        atlas.trim_tile_index();
        for id in 0..3 {
            atlas.remove(&image_key(id));
        }
        insert_picture(&atlas, 4, width, height, &bytes)?;
        assert_eq!(spare_count(&atlas), 2);
        atlas.trim_tile_index();
        assert_eq!(spare_count(&atlas), 1);
        atlas.trim_tile_index();
        assert_eq!(spare_count(&atlas), 0);
        Ok(())
    }

    #[test]
    fn from_bgra_matches_new_and_detects_translucency_for_fresh_and_reused_tiles() {
        for (width, height) in [
            (1, 1),
            (3, 2),
            (4, 3),
            (5, 4),
            (16, 2),
            (17, 3),
            (63, 4),
            (64, 4),
        ] {
            let opaque_bytes = picture(width, height, 7);
            let opaque_pixels = opaque_bytes.as_chunks().0;
            let reference = StoredTile::new(width, height, opaque_pixels, |bytes| {
                u32::from_le_bytes(*bytes)
            });

            let fresh = StoredTile::from_bgra(None, width, height, opaque_pixels);
            assert_eq!(fresh.stride, reference.stride);
            assert_eq!(*fresh.texels, *reference.texels);
            assert!(fresh.is_opaque);
            assert_eq!(fresh.is_opaque, fresh.has_only_opaque_colors());

            let dirty = vec![0xdead_beef; reference.stride * height];
            let reused = StoredTile::from_bgra(Some(dirty), width, height, opaque_pixels);
            assert_eq!(reused.stride, reference.stride);
            assert_eq!(*reused.texels, *reference.texels);
            assert!(reused.is_opaque);
            assert_eq!(reused.is_opaque, reused.has_only_opaque_colors());

            let positions = [
                (0, 0),
                (width - 1, 0),
                (width / 2, height / 2),
                (0, height - 1),
                (width - 1, height - 1),
            ];
            for (tx, ty) in positions {
                let mut translucent_bytes = opaque_bytes.clone();
                translucent_bytes[(ty * width + tx) * 4 + 3] = 0xfe;
                let translucent_pixels = translucent_bytes.as_chunks().0;
                let expected = StoredTile::new(width, height, translucent_pixels, |bytes| {
                    u32::from_le_bytes(*bytes)
                });

                let fresh = StoredTile::from_bgra(None, width, height, translucent_pixels);
                assert_eq!(*fresh.texels, *expected.texels);
                assert!(!fresh.is_opaque);
                assert_eq!(fresh.is_opaque, fresh.has_only_opaque_colors());

                let dirty = vec![0xdead_beef; expected.stride * height];
                let reused = StoredTile::from_bgra(Some(dirty), width, height, translucent_pixels);
                assert_eq!(*reused.texels, *expected.texels);
                assert!(!reused.is_opaque);
                assert_eq!(reused.is_opaque, reused.has_only_opaque_colors());
            }
        }
    }

    #[test]
    fn release_spare_textures_frees_idle_large_image_buffers() -> Result<()> {
        let atlas = CpuAtlas::default();
        let large = size(DevicePixels(2048), DevicePixels(2048));
        let bytes = vec![255u8; 2048 * 2048 * 4];
        let keys = [1usize, 2usize].map(|id| {
            AtlasKey::Image(gpui::RenderImageParams {
                image_id: gpui::ImageId(id),
                frame_index: 0,
            })
        });
        for key in &keys {
            atlas.get_or_insert_with(key.clone(), &mut || {
                Ok(Some((large, Cow::Borrowed(&bytes))))
            })?;
        }
        for key in &keys {
            atlas.remove(key);
        }
        assert_eq!(spare_count(&atlas), 2);
        assert_eq!(spare_bytes(&atlas), 32 * 1024 * 1024);

        atlas.release_spare_textures();
        assert_eq!(spare_count(&atlas), 0);
        assert_eq!(spare_bytes(&atlas), 0);

        let key = AtlasKey::Image(gpui::RenderImageParams {
            image_id: gpui::ImageId(3),
            frame_index: 0,
        });
        let tile = atlas
            .get_or_insert_with(key, &mut || Ok(Some((large, Cow::Borrowed(&bytes)))))?
            .expect("tile inserted after releasing spares");
        assert_eq!(tile.bounds.size, large);
        Ok(())
    }
}
