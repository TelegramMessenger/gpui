use crate::{Bounds, DevicePixels, Point, Size, point};

/// Default packed page dimensions shared by GPU texture atlases.
pub const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

/// Half-width packed page dimensions used before growing to full [`DEFAULT_ATLAS_SIZE`] pages
/// when tile widths divide the width cleanly.
pub const HALF_WIDTH_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(DEFAULT_ATLAS_SIZE.width.0 / 2),
    height: DEFAULT_ATLAS_SIZE.height,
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

/// The textures of removed large pictures. A video releases its last picture and adds one of the
/// same size for every frame, and a new allocation costs more time than overwriting it.
pub struct SpareAtlasPool<T> {
    entries: Vec<(Size<DevicePixels>, usize, T)>,
    large_images_since_frame: Vec<Size<DevicePixels>>,
    max_count: Option<usize>,
}

impl<T> Default for SpareAtlasPool<T> {
    fn default() -> Self {
        Self::new(Some(MAX_SPARE_TEXTURES))
    }
}

#[expect(missing_docs)]
impl<T> SpareAtlasPool<T> {
    pub const fn new(max_count: Option<usize>) -> Self {
        Self {
            entries: Vec::new(),
            large_images_since_frame: Vec::new(),
            max_count,
        }
    }

    pub fn push(&mut self, size: Size<DevicePixels>, byte_size: usize, value: T) -> bool {
        if self.max_count.is_some_and(|max| self.entries.len() >= max)
            || self.total_bytes().saturating_add(byte_size) > MAX_SPARE_TEXTURE_BYTES
        {
            return false;
        }
        self.entries.push((size, byte_size, value));
        true
    }

    pub fn record_large_image(&mut self, size: Size<DevicePixels>) {
        self.large_images_since_frame.push(size);
    }

    pub fn take(&mut self, size: Size<DevicePixels>) -> Option<T> {
        self.take_where(size, |_| true)
    }

    pub fn take_where(
        &mut self,
        size: Size<DevicePixels>,
        mut predicate: impl FnMut(&T) -> bool,
    ) -> Option<T> {
        let index = self
            .entries
            .iter()
            .position(|(entry_size, _, value)| *entry_size == size && predicate(value))?;
        Some(self.entries.remove(index).2)
    }

    pub fn trim(&mut self) {
        self.trim_with(|_| false);
    }

    /// Expects as many new pictures as were added since the last frame, and frees the other
    /// textures. So nothing is kept once a video stops or changes its size.
    pub fn trim_with(&mut self, mut is_in_use: impl FnMut(&T) -> bool) {
        if self.entries.is_empty() {
            self.large_images_since_frame.clear();
            return;
        }
        let added = std::mem::take(&mut self.large_images_since_frame);
        let mut expected = added.clone();
        self.entries.retain(|(size, _, value)| {
            if is_in_use(value) {
                // The GPU keeps its memory anyway.
                return added.contains(size);
            }
            expected
                .iter()
                .position(|expected_size| expected_size == size)
                .map(|index| expected.swap_remove(index))
                .is_some()
        });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn clear_and_shrink(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.entries
            .iter()
            .map(|(_, byte_size, _)| *byte_size)
            .sum()
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|(_, _, value)| value)
    }
}

/// Returns whether a tile of `size` should be placed in a dedicated texture instead of a packed page.
pub fn is_dedicated_atlas_size(size: Size<DevicePixels>) -> bool {
    size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
}

/// Returns whether an upload is a large polychrome image that merits a dedicated reusable texture.
pub fn is_large_atlas_image(
    kind: AtlasTextureKind,
    is_image: bool,
    size: Size<DevicePixels>,
) -> bool {
    is_image && kind == AtlasTextureKind::Polychrome && is_dedicated_atlas_size(size)
}

/// Returns whether `size` has positive dimensions that fit within `max_size`.
pub fn is_valid_atlas_tile_size(size: Size<DevicePixels>, max_size: Size<DevicePixels>) -> bool {
    size.width.0 > 0
        && size.height.0 > 0
        && size.width <= max_size.width
        && size.height <= max_size.height
}

/// Returns the tight pixel buffer size in bytes for a texture of `kind` and `size`.
pub fn atlas_texture_byte_size(kind: AtlasTextureKind, size: Size<DevicePixels>) -> usize {
    (size.width.0.max(0) as usize)
        .saturating_mul(size.height.0.max(0) as usize)
        .saturating_mul(kind.bytes_per_pixel())
}

/// Returns `etagere` shelf-allocator options using either vertical or horizontal shelves.
pub fn etagere_allocator_options(vertical_shelves: bool) -> etagere::AllocatorOptions {
    etagere::AllocatorOptions {
        vertical_shelves,
        ..etagere::DEFAULT_OPTIONS
    }
}

/// Returns the largest sub-page of [`DEFAULT_ATLAS_SIZE`] that holds whole cells of `cell`.
fn whole_tile_page_size(cell: etagere::Size) -> Size<DevicePixels> {
    let whole = |page: DevicePixels, step: i32| DevicePixels(page.0 / step * step);
    Size {
        width: whole(DEFAULT_ATLAS_SIZE.width, cell.width),
        height: whole(DEFAULT_ATLAS_SIZE.height, cell.height),
    }
}

/// Returns the part of [`DEFAULT_ATLAS_SIZE`] that whole tiles of `tile` fill under `etagere`'s
/// shelf padding, holding as many tiles as a full default page without leaving an unusable edge.
pub fn page_of_whole_tiles(tile: Size<DevicePixels>, vertical_shelves: bool) -> Size<DevicePixels> {
    let along_shelf = if vertical_shelves {
        tile.height.0
    } else {
        tile.width.0
    };
    if along_shelf <= ITEM_SPLIT_THRESHOLD {
        return DEFAULT_ATLAS_SIZE;
    }
    etagere::AtlasAllocator::with_options(
        device_size_to_etagere(DEFAULT_ATLAS_SIZE),
        &etagere_allocator_options(vertical_shelves),
    )
    .allocate(device_size_to_etagere(tile))
    .map_or(DEFAULT_ATLAS_SIZE, |allocation| {
        whole_tile_page_size(allocation.rectangle.size())
    })
}

fn tile_pixels(size: Size<DevicePixels>) -> u64 {
    u64::from(size.width.0.max(0) as u32).saturating_mul(u64::from(size.height.0.max(0) as u32))
}

/// Allocator, identity, and tile-lifetime bookkeeping shared by GPU atlas pages.
///
/// Tracks `live_atlas_keys` separately from `allocated_tiles` so backends with immediate
/// deallocation (wgpu, D3D11) and deferred GPU-fenced deallocation (Metal) share the same
/// packed-page capacity cap, tile placement, and uniform-tile detection.
pub struct AtlasPage {
    /// Texture slot identifier assigned to this page.
    pub id: AtlasTextureId,
    /// Monotonic generation distinguishing reused texture slots.
    pub generation: u64,
    /// Whether this page is reserved for a single large tile rather than shared packing.
    pub dedicated: bool,
    /// Whether this page stores image tiles rather than glyphs or SVGs.
    pub is_image: bool,
    allocator: etagere::AtlasAllocator,
    live_atlas_keys: u32,
    allocated_tiles: u32,
    live_pixels: u64,
    evicted_pixels: u64,
    uniform_tile: Option<(Size<DevicePixels>, etagere::Size)>,
    ever_allocated: bool,
}

impl AtlasPage {
    /// Creates an empty page allocator for `id` and `size` with the requested shelf orientation.
    pub fn new(
        id: AtlasTextureId,
        generation: u64,
        size: Size<DevicePixels>,
        dedicated: bool,
        is_image: bool,
        vertical_shelves: bool,
    ) -> Self {
        Self {
            id,
            generation,
            dedicated,
            is_image,
            allocator: etagere::AtlasAllocator::with_options(
                device_size_to_etagere(size),
                &etagere_allocator_options(vertical_shelves),
            ),
            live_atlas_keys: 0,
            allocated_tiles: 0,
            live_pixels: 0,
            evicted_pixels: 0,
            uniform_tile: None,
            ever_allocated: false,
        }
    }

    /// Returns the allocator dimensions of this page in device pixels.
    pub fn size(&self) -> Size<DevicePixels> {
        let size = self.allocator.size();
        Size {
            width: DevicePixels(size.width),
            height: DevicePixels(size.height),
        }
    }

    /// Returns whether this page can pack another tile matching `is_image`.
    pub fn can_pack(&self, is_image: bool) -> bool {
        !self.dedicated && self.is_image == is_image
    }

    /// Returns whether this page holds a dedicated polychrome image eligible for spare-pool reuse.
    pub fn is_large_image(&self) -> bool {
        self.dedicated && self.is_image && self.id.kind == AtlasTextureKind::Polychrome
    }

    /// Returns whether no live atlas keys still reference tiles on this page.
    pub fn is_unreferenced(&self) -> bool {
        self.live_atlas_keys == 0
    }

    /// Returns the number of tile slots currently occupied in the underlying allocator, including
    /// any unreferenced tiles awaiting deferred GPU reclamation.
    pub fn allocated_tiles(&self) -> u32 {
        self.allocated_tiles
    }

    /// Returns the sum of pixel areas of all live tiles currently on this page.
    pub fn live_pixels(&self) -> u64 {
        self.live_pixels
    }

    /// Returns the total pixel area of this page.
    pub fn total_pixels(&self) -> u64 {
        tile_pixels(self.size())
    }

    /// Returns whether at least one tile has been evicted from this page since creation.
    pub fn has_evictions(&self) -> bool {
        self.evicted_pixels > 0
    }

    /// Returns whether this is a non-empty packed page with under 25% live pixel occupancy.
    pub fn is_sparse(&self) -> bool {
        !self.dedicated
            && self.live_atlas_keys > 0
            && self.live_pixels.saturating_mul(4) < self.total_pixels()
    }

    /// Returns the shared tile size if every tile ever allocated on this page had the same size.
    pub fn uniform_tile_size(&self) -> Option<Size<DevicePixels>> {
        self.uniform_tile.map(|(tile, _)| tile)
    }

    /// If this packed image page holds only tiles of `size` wider than [`ITEM_SPLIT_THRESHOLD`],
    /// returns the trimmed sub-page of [`DEFAULT_ATLAS_SIZE`] that fits whole shelf cells.
    pub fn page_for_grid(&self, size: Size<DevicePixels>) -> Option<Size<DevicePixels>> {
        if !self.is_image || self.dedicated {
            return None;
        }
        let (tile, cell) = self.uniform_tile?;
        if tile != size || tile.width.0 <= ITEM_SPLIT_THRESHOLD {
            return None;
        }
        Some(whole_tile_page_size(cell))
    }

    /// Reserves a tile of `size`, returning the placed [`AtlasTile`] together with the shelf height
    /// assigned by `etagere`.
    pub fn allocate_with_shelf_height(
        &mut self,
        size: Size<DevicePixels>,
    ) -> Option<(AtlasTile, DevicePixels)> {
        if !self.dedicated && self.allocated_tiles >= MAX_PACKED_TILES_PER_TEXTURE {
            return None;
        }
        let allocation = self.allocator.allocate(device_size_to_etagere(size))?;
        if !self.ever_allocated {
            self.uniform_tile = Some((size, allocation.rectangle.size()));
            self.ever_allocated = true;
        } else if self.uniform_tile.is_some_and(|(tile, _)| tile != size) {
            self.uniform_tile = None;
        }
        let shelf_height = DevicePixels(allocation.rectangle.height());
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            padding: 0,
            bounds: Bounds {
                origin: etagere_point_to_device(allocation.rectangle.min),
                size,
            },
        };
        self.live_atlas_keys += 1;
        self.allocated_tiles += 1;
        self.live_pixels = self.live_pixels.saturating_add(tile_pixels(size));
        Some((tile, shelf_height))
    }

    /// Reserves a tile of `size` without returning the underlying shelf height.
    pub fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        self.allocate_with_shelf_height(size).map(|(tile, _)| tile)
    }

    /// Releases one live key reference and immediately frees `tile_id` in the page allocator.
    pub fn deallocate(&mut self, tile_id: TileId, size: Size<DevicePixels>) {
        let pixels = tile_pixels(size);
        self.allocator.deallocate(tile_id.into());
        self.allocated_tiles -= 1;
        self.live_atlas_keys -= 1;
        self.live_pixels = self.live_pixels.saturating_sub(pixels);
        self.evicted_pixels = self.evicted_pixels.saturating_add(pixels);
        debug_assert!(self.live_atlas_keys > 0 || self.live_pixels == 0);
    }

    /// Releases one live key reference while deferring allocator reclamation until the GPU is done
    /// reading the tile (paired with [`Self::deallocate_tile`]).
    pub fn decrement_ref_count(&mut self, size: Size<DevicePixels>) {
        let pixels = tile_pixels(size);
        self.live_atlas_keys -= 1;
        self.live_pixels = self.live_pixels.saturating_sub(pixels);
        self.evicted_pixels = self.evicted_pixels.saturating_add(pixels);
        debug_assert!(self.live_atlas_keys > 0 || self.live_pixels == 0);
    }

    /// Frees a previously unreferenced `tile_id` in the page allocator once it is safe to overwrite.
    pub fn deallocate_tile(&mut self, tile_id: TileId) {
        self.allocator.deallocate(tile_id.into());
        self.allocated_tiles -= 1;
    }
}

/// Selects fragmented packed atlas pages that can be evicted and repacked into fewer pages.
///
/// Pages are grouped by `(AtlasTextureKind, is_image)` because non-image and image tiles never
/// share a packed page. Within each group, pages are reclaimed only when at least two evictable
/// sparse pages exist, at least one has had tiles evicted since creation (preventing repeated
/// compaction of freshly packed pages whose shelf geometry spans multiple pages), and their
/// combined live pixel area fits within 50% of the capacity remaining after dropping the largest
/// page.
pub fn select_sparse_packed_textures<'a>(
    pages: impl IntoIterator<Item = &'a AtlasPage>,
    mut can_evict: impl FnMut(AtlasTextureId) -> bool,
) -> Vec<AtlasTextureId> {
    let mut groups: [Vec<&AtlasPage>; 6] = std::array::from_fn(|_| Vec::new());
    for page in pages {
        if !page.is_sparse() {
            continue;
        }
        let kind_index = match page.id.kind {
            AtlasTextureKind::Monochrome => 0,
            AtlasTextureKind::Polychrome => 1,
            AtlasTextureKind::Subpixel => 2,
        };
        groups[kind_index * 2 + usize::from(page.is_image)].push(page);
    }

    let mut selected = Vec::new();
    for group in &mut groups {
        if group.len() < 2 || !group.iter().any(|page| page.has_evictions()) {
            continue;
        }
        group.retain(|page| can_evict(page.id));
        if group.len() < 2 || !group.iter().any(|page| page.has_evictions()) {
            continue;
        }
        let total_live: u64 = group
            .iter()
            .fold(0u64, |acc, page| acc.saturating_add(page.live_pixels()));
        let total_capacity: u64 = group
            .iter()
            .fold(0u64, |acc, page| acc.saturating_add(page.total_pixels()));
        let largest_page = group
            .iter()
            .map(|page| page.total_pixels())
            .max()
            .unwrap_or(0);
        let target_capacity = total_capacity.saturating_sub(largest_page);
        if total_live.saturating_mul(2) > target_capacity {
            continue;
        }
        group.sort_unstable_by_key(|page| (page.live_pixels(), page.id.index));
        selected.extend(group.iter().map(|page| page.id));
    }
    selected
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

/// Returns whether every complete 4-byte BGRA/RGBA pixel in `pixels` has alpha `255`.
pub fn bgra_pixels_are_opaque(pixels: &[u8]) -> bool {
    const ALPHA_MASK: u32 = u32::from_ne_bytes([0, 0, 0, u8::MAX]);
    let (blocks, tail) = pixels.as_chunks::<128>();
    // Accumulating 128-byte blocks with contiguous bitwise AND avoids stride-4 lane gathers so the
    // loop vectorizes to wide SIMD loads/ANDs, while checking each 2 KiB group keeps early exit on
    // translucent images.
    let opaque_blocks = blocks.chunks(16).all(|group| {
        let mut acc = [u8::MAX; 128];
        for block in group {
            for (dst, &src) in acc.iter_mut().zip(block) {
                *dst &= src;
            }
        }
        acc.as_chunks::<4>()
            .0
            .iter()
            .fold(u32::MAX, |alpha, &pixel| alpha & u32::from_ne_bytes(pixel))
            & ALPHA_MASK
            == ALPHA_MASK
    });
    opaque_blocks
        && tail
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == u8::MAX)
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

    /// Does the same as [`Self::touches`], but faster for many tiles in one frame. `None` if an
    /// index isn't worth it for `sprite_count` tiles.
    pub fn tile_filter(&self, sprite_count: usize) -> Option<impl Fn(&AtlasTile) -> bool + '_> {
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

    #[test]
    fn spare_atlas_pool_caps_take_trim_and_clear() {
        let px = |w, h| size(DevicePixels(w), DevicePixels(h));
        let (a, b) = (px(800, 600), px(1024, 768));

        let mut capped = SpareAtlasPool::default();
        for i in 0..MAX_SPARE_TEXTURES {
            assert!(capped.push(a, 1024, i));
        }
        assert!(!capped.push(a, 1024, 99));
        assert_eq!(capped.len(), MAX_SPARE_TEXTURES);
        assert_eq!(capped.total_bytes(), MAX_SPARE_TEXTURES * 1024);
        assert_eq!(capped.take_where(a, |&v| v % 2 == 1), Some(1));
        assert_eq!(capped.take(a), Some(0));
        assert_eq!(capped.iter().copied().collect::<Vec<_>>(), vec![2, 3]);
        assert_eq!(capped.take(b), None);

        let mut unbounded = SpareAtlasPool::new(None);
        let chunk = MAX_SPARE_TEXTURE_BYTES / 8;
        for i in 0..8 {
            assert!(unbounded.push(a, chunk, i));
        }
        assert!(!unbounded.push(a, 1, 8));
        assert_eq!(unbounded.len(), 8);
        assert_eq!(unbounded.total_bytes(), MAX_SPARE_TEXTURE_BYTES);
        unbounded.clear_and_shrink();
        assert!(unbounded.is_empty());
        assert_eq!(unbounded.total_bytes(), 0);
        assert!(unbounded.push(a, 16, 0));
        assert!(!unbounded.push(a, usize::MAX, 1));
        unbounded.clear();
        assert!(unbounded.is_empty());

        let mut pool = SpareAtlasPool::new(None);
        pool.record_large_image(a);
        pool.trim();
        assert!(pool.push(a, 1024, (0, false)));
        pool.trim();
        assert!(pool.is_empty());

        for item in [
            (a, (1, true)),
            (a, (2, false)),
            (a, (3, false)),
            (a, (4, false)),
            (b, (5, true)),
            (b, (6, false)),
        ] {
            assert!(pool.push(item.0, 1024, item.1));
        }
        pool.record_large_image(a);
        pool.record_large_image(a);
        pool.trim_with(|&(_, in_use)| in_use);
        assert_eq!(
            pool.iter().copied().collect::<Vec<_>>(),
            vec![(1, true), (2, false), (3, false)]
        );
    }

    #[test]
    fn large_image_valid_size_byte_size_and_whole_tile_pages() {
        use AtlasTextureKind::{Monochrome, Polychrome, Subpixel};
        let px = |w, h| size(DevicePixels(w), DevicePixels(h));

        assert_eq!(HALF_WIDTH_ATLAS_SIZE, px(512, 1024));

        for (kind, is_image, w, h, want) in [
            (Polychrome, true, 513, 1, true),
            (Polychrome, true, 1, 513, true),
            (Polychrome, true, 512, 512, false),
            (Polychrome, false, 600, 600, false),
            (Monochrome, true, 600, 600, false),
            (Subpixel, true, 600, 600, false),
        ] {
            assert_eq!(
                is_large_atlas_image(kind, is_image, px(w, h)),
                want,
                "{kind:?} is_image={is_image} {w}x{h}"
            );
        }

        let limit = px(1024, 512);
        for (w, h, want) in [
            (1, 1, true),
            (1024, 512, true),
            (0, 1, false),
            (1, 0, false),
            (-1, 10, false),
            (10, -1, false),
            (1025, 512, false),
            (1024, 513, false),
        ] {
            assert_eq!(
                is_valid_atlas_tile_size(px(w, h), limit),
                want,
                "{w}x{h} vs {limit:?}"
            );
        }

        assert_eq!(atlas_texture_byte_size(Monochrome, px(16, 8)), 128);
        assert_eq!(atlas_texture_byte_size(Polychrome, px(16, 8)), 512);
        assert_eq!(atlas_texture_byte_size(Subpixel, px(16, 8)), 512);
        assert_eq!(atlas_texture_byte_size(Polychrome, px(-4, 8)), 0);
        assert_eq!(atlas_texture_byte_size(Polychrome, px(8, -4)), 0);
        assert_eq!(
            atlas_texture_byte_size(Polychrome, px(i32::MAX, i32::MAX)),
            (i32::MAX as usize)
                .saturating_mul(i32::MAX as usize)
                .saturating_mul(4)
        );

        assert!(!etagere_allocator_options(false).vertical_shelves);
        assert!(etagere_allocator_options(true).vertical_shelves);

        assert_eq!(
            whole_tile_page_size(etagere::Size::new(356, 384)),
            px(712, 768)
        );
        assert_eq!(
            page_of_whole_tiles(px(64, ITEM_SPLIT_THRESHOLD), true),
            DEFAULT_ATLAS_SIZE
        );
        assert_eq!(
            page_of_whole_tiles(px(ITEM_SPLIT_THRESHOLD, 64), false),
            DEFAULT_ATLAS_SIZE
        );
        assert_ne!(page_of_whole_tiles(px(356, 356), true), DEFAULT_ATLAS_SIZE);
        assert_ne!(page_of_whole_tiles(px(356, 356), false), DEFAULT_ATLAS_SIZE);

        let capacity = |page: Size<DevicePixels>, tile: Size<DevicePixels>, vertical: bool| {
            let mut allocator = etagere::AtlasAllocator::with_options(
                device_size_to_etagere(page),
                &etagere_allocator_options(vertical),
            );
            std::iter::from_fn(|| allocator.allocate(device_size_to_etagere(tile))).count()
        };
        for vertical in [false, true] {
            for a in (1..=16)
                .chain((25..=512).step_by(41))
                .chain([341, 356, 512])
            {
                for b in (1..=512).step_by(73).chain([341, 356, 512]) {
                    let tile = px(a, b);
                    let page = page_of_whole_tiles(tile, vertical);
                    assert_eq!(
                        capacity(page, tile, vertical),
                        capacity(DEFAULT_ATLAS_SIZE, tile, vertical),
                        "vertical={vertical} {tile:?} in {page:?}"
                    );
                    assert!(page.width <= DEFAULT_ATLAS_SIZE.width);
                    assert!(page.height <= DEFAULT_ATLAS_SIZE.height);
                }
            }
        }
    }

    #[test]
    fn atlas_page_bookkeeping_uniform_grid_deferred_reclaim_and_tile_cap() {
        use AtlasTextureKind::{Monochrome, Polychrome};
        let px = |w, h| size(DevicePixels(w), DevicePixels(h));
        let poly_id = AtlasTextureId {
            index: 3,
            kind: Polychrome,
        };
        let mono_id = AtlasTextureId {
            index: 1,
            kind: Monochrome,
        };

        let mut page = AtlasPage::new(poly_id, 7, DEFAULT_ATLAS_SIZE, false, true, false);
        assert_eq!(page.id, poly_id);
        assert_eq!(page.generation, 7);
        assert!(!page.dedicated);
        assert!(page.is_image);
        assert_eq!(page.size(), DEFAULT_ATLAS_SIZE);
        assert!(page.can_pack(true));
        assert!(!page.can_pack(false));
        assert!(!page.is_large_image());
        assert!(page.is_unreferenced());
        assert_eq!(page.allocated_tiles(), 0);
        assert_eq!(page.uniform_tile_size(), None);
        assert_eq!(page.page_for_grid(px(356, 356)), None);

        let (first, shelf_height) = page.allocate_with_shelf_height(px(356, 356)).unwrap();
        assert_eq!(first.texture_id, poly_id);
        assert_eq!(first.bounds.size, px(356, 356));
        assert!(shelf_height.0 >= 356);
        assert!(!page.is_unreferenced());
        assert_eq!(page.allocated_tiles(), 1);
        assert_eq!(page.uniform_tile_size(), Some(px(356, 356)));
        assert_eq!(page.page_for_grid(px(356, 356)), Some(px(712, 768)));
        assert_eq!(page.page_for_grid(px(300, 300)), None);

        let second = page.allocate(px(356, 356)).unwrap();
        assert_eq!(page.allocated_tiles(), 2);
        assert_eq!(page.uniform_tile_size(), Some(px(356, 356)));
        assert_eq!(page.page_for_grid(px(356, 356)), Some(px(712, 768)));

        // Deferred removal separates live keys from allocator slots until GPU reclamation.
        assert_eq!(page.live_pixels(), 2 * 356 * 356);
        assert_eq!(page.total_pixels(), 1024 * 1024);
        assert!(!page.has_evictions());
        assert!(page.is_sparse());
        page.decrement_ref_count(first.bounds.size);
        assert!(!page.is_unreferenced());
        assert_eq!(page.allocated_tiles(), 2);
        assert_eq!(page.live_pixels(), 356 * 356);
        assert!(page.has_evictions());
        page.deallocate_tile(first.tile_id);
        assert_eq!(page.allocated_tiles(), 1);
        assert_eq!(page.live_pixels(), 356 * 356);

        // Mixing a second tile size clears uniform-tile tracking permanently.
        let mixed = page.allocate(px(64, 64)).unwrap();
        assert_eq!(page.uniform_tile_size(), None);
        assert_eq!(page.page_for_grid(px(356, 356)), None);
        assert_eq!(page.live_pixels(), 356 * 356 + 64 * 64);

        // Immediate deallocation drops both live keys and allocated slots together.
        page.deallocate(mixed.tile_id, mixed.bounds.size);
        assert!(!page.is_unreferenced());
        assert_eq!(page.allocated_tiles(), 1);
        assert_eq!(page.live_pixels(), 356 * 356);
        page.deallocate(second.tile_id, second.bounds.size);
        assert!(page.is_unreferenced());
        assert_eq!(page.allocated_tiles(), 0);
        assert_eq!(page.live_pixels(), 0);
        assert!(!page.is_sparse());
        // Even after draining to zero, a mixed page stays non-uniform.
        let after = page.allocate(px(356, 356)).unwrap();
        assert_eq!(page.uniform_tile_size(), None);
        page.deallocate(after.tile_id, after.bounds.size);

        // Narrow tiles at or below ITEM_SPLIT_THRESHOLD never trigger page_for_grid trimming.
        let mut narrow = AtlasPage::new(poly_id, 8, DEFAULT_ATLAS_SIZE, false, true, false);
        let narrow_tile = narrow.allocate(px(ITEM_SPLIT_THRESHOLD, 64)).unwrap();
        assert_eq!(
            narrow.uniform_tile_size(),
            Some(px(ITEM_SPLIT_THRESHOLD, 64))
        );
        assert_eq!(narrow.page_for_grid(px(ITEM_SPLIT_THRESHOLD, 64)), None);
        narrow.deallocate(narrow_tile.tile_id, narrow_tile.bounds.size);

        // Dedicated and non-image pages never match page_for_grid; only dedicated Polychrome images are large.
        let mut dedicated_image = AtlasPage::new(poly_id, 9, px(600, 600), true, true, false);
        assert!(dedicated_image.is_large_image());
        assert!(!dedicated_image.can_pack(true));
        assert!(!dedicated_image.can_pack(false));
        let dedicated_tile = dedicated_image.allocate(px(600, 600)).unwrap();
        assert!(!dedicated_image.is_sparse());
        assert_eq!(dedicated_image.page_for_grid(px(600, 600)), None);
        dedicated_image.deallocate(dedicated_tile.tile_id, dedicated_tile.bounds.size);
        dedicated_image.dedicated = false;
        assert!(!dedicated_image.dedicated);
        assert!(!dedicated_image.is_large_image());
        assert!(dedicated_image.can_pack(true));

        let non_image_dedicated = AtlasPage::new(poly_id, 10, px(600, 600), true, false, false);
        assert!(!non_image_dedicated.is_large_image());
        let mono_dedicated = AtlasPage::new(mono_id, 11, px(600, 600), true, true, false);
        assert!(!mono_dedicated.is_large_image());

        // Packed pages stop allocating at MAX_PACKED_TILES_PER_TEXTURE even when space remains,
        // and deferred removals still count against the cap until reclaimed.
        let mut capped = AtlasPage::new(mono_id, 12, px(2048, 2048), false, false, false);
        let first_capped = capped.allocate(px(1, 1)).unwrap();
        for _ in 1..MAX_PACKED_TILES_PER_TEXTURE {
            assert!(capped.allocate(px(1, 1)).is_some());
        }
        assert_eq!(capped.allocated_tiles(), MAX_PACKED_TILES_PER_TEXTURE);
        assert!(capped.allocate(px(1, 1)).is_none());
        capped.decrement_ref_count(first_capped.bounds.size);
        assert!(capped.allocate(px(1, 1)).is_none());
        capped.deallocate_tile(first_capped.tile_id);
        assert!(capped.allocate(px(1, 1)).is_some());
    }

    #[test]
    fn select_sparse_packed_textures_reclaims_only_consolidatable_fragmented_groups() {
        use AtlasTextureKind::{Monochrome, Polychrome};

        let px = |w, h| size(DevicePixels(w), DevicePixels(h));
        let make_page = |index: u32,
                         kind: AtlasTextureKind,
                         page_size: Size<DevicePixels>,
                         dedicated: bool,
                         is_image: bool,
                         live_tiles: usize,
                         evict_tiles: usize,
                         tile_size: Size<DevicePixels>| {
            let mut page = AtlasPage::new(
                AtlasTextureId { index, kind },
                u64::from(index),
                page_size,
                dedicated,
                is_image,
                false,
            );
            let mut tiles = Vec::new();
            for _ in 0..(live_tiles + evict_tiles) {
                tiles.push(page.allocate(tile_size).expect("tile fits"));
            }
            for tile in tiles.into_iter().take(evict_tiles) {
                page.deallocate(tile.tile_id, tile.bounds.size);
            }
            page
        };

        // Single fragmented sparse page cannot consolidate into fewer pages.
        let single = make_page(
            0,
            Polychrome,
            DEFAULT_ATLAS_SIZE,
            false,
            true,
            1,
            2,
            px(128, 128),
        );
        assert!(select_sparse_packed_textures([&single], |_| true).is_empty());

        // Two sparse pages with ZERO evictions (freshly packed) are never churned.
        let fresh_a = make_page(
            0,
            Polychrome,
            DEFAULT_ATLAS_SIZE,
            false,
            true,
            1,
            0,
            px(128, 128),
        );
        let fresh_b = make_page(
            1,
            Polychrome,
            DEFAULT_ATLAS_SIZE,
            false,
            true,
            1,
            0,
            px(128, 128),
        );
        assert!(select_sparse_packed_textures([&fresh_a, &fresh_b], |_| true).is_empty());

        // Two sparse pages in the same (kind, is_image) group where at least one had evictions
        // consolidate cleanly; a dense page and a dedicated page in the same kind are untouched.
        let evicted = make_page(
            2,
            Polychrome,
            DEFAULT_ATLAS_SIZE,
            false,
            true,
            1,
            3,
            px(128, 128),
        );
        let dense = make_page(
            3,
            Polychrome,
            DEFAULT_ATLAS_SIZE,
            false,
            true,
            4,
            1,
            px(256, 256),
        );
        assert!(!dense.is_sparse());
        let dedicated = make_page(4, Polychrome, px(600, 600), true, true, 1, 0, px(600, 600));
        let emoji_sparse = make_page(
            5,
            Polychrome,
            DEFAULT_ATLAS_SIZE,
            false,
            false,
            1,
            2,
            px(64, 64),
        );
        let selected = select_sparse_packed_textures(
            [&evicted, &fresh_b, &dense, &dedicated, &emoji_sparse],
            |_| true,
        );
        assert_eq!(selected, vec![fresh_b.id, evicted.id]);

        // Respecting `can_evict`: skipping the only evicted page or leaving < 2 pages cancels
        // compaction for that group.
        assert!(
            select_sparse_packed_textures([&evicted, &fresh_b], |id| id != evicted.id).is_empty()
        );
        let evicted_c = make_page(
            6,
            Polychrome,
            DEFAULT_ATLAS_SIZE,
            false,
            true,
            2,
            1,
            px(128, 128),
        );
        assert_eq!(
            select_sparse_packed_textures([&evicted, &fresh_b, &evicted_c], |id| id != evicted.id),
            vec![fresh_b.id, evicted_c.id]
        );

        // Mixed page sizes: a 512x512 + 1024x1024 pair whose combined live pixels exceed 50% of
        // the smaller page (512x512 = 262,144 px) is skipped, while one that fits cleanly is
        // reclaimed so the 1024x1024 page can be freed.
        let small_heavy = make_page(
            0,
            Monochrome,
            INITIAL_NON_IMAGE_ATLAS_SIZE,
            false,
            false,
            1,
            1,
            px(240, 240),
        );
        let large_heavy = make_page(
            1,
            Monochrome,
            DEFAULT_ATLAS_SIZE,
            false,
            false,
            1,
            1,
            px(450, 450),
        );
        assert!(small_heavy.is_sparse() && large_heavy.is_sparse());
        assert!(select_sparse_packed_textures([&small_heavy, &large_heavy], |_| true).is_empty());

        let small_light = make_page(
            0,
            Monochrome,
            INITIAL_NON_IMAGE_ATLAS_SIZE,
            false,
            false,
            1,
            1,
            px(128, 128),
        );
        let large_light = make_page(
            1,
            Monochrome,
            DEFAULT_ATLAS_SIZE,
            false,
            false,
            1,
            1,
            px(256, 256),
        );
        assert_eq!(
            select_sparse_packed_textures([&small_light, &large_light], |_| true),
            vec![small_light.id, large_light.id]
        );
    }

    #[test]
    fn bgra_pixels_are_opaque_matches_pixel_scan_across_lengths_alignments_and_bits() {
        let reference = |pixels: &[u8]| {
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == u8::MAX)
        };
        let make_opaque_bytes = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|index| {
                    if index % 4 == 3 {
                        u8::MAX
                    } else {
                        ((index.wrapping_mul(37)) & 0xfe) as u8
                    }
                })
                .collect()
        };

        for len in [
            0, 1, 2, 3, 4, 5, 7, 8, 15, 16, 63, 64, 65, 124, 127, 128, 129, 132, 255, 256, 2044,
            2048, 2052, 2176, 4096, 4227,
        ] {
            let mut bytes = make_opaque_bytes(len);
            assert!(bgra_pixels_are_opaque(&bytes), "opaque len={len}");
            assert_eq!(bgra_pixels_are_opaque(&bytes), reference(&bytes));

            let rem = len % 4;
            if rem != 0 {
                for slot in &mut bytes[len - rem..] {
                    *slot = 0;
                }
                assert!(bgra_pixels_are_opaque(&bytes), "trailing bytes len={len}");
            }
        }

        for len in [4, 128, 132, 2048, 2052, 4227] {
            let pixel_count = len / 4;
            let mut positions = vec![0, pixel_count - 1];
            for candidate in [1, 15, 31, 32, 63, 64, 511, 512, 543, 544, 1023, 1024] {
                if candidate < pixel_count {
                    positions.push(candidate);
                }
            }
            for pos in positions {
                for bit in 0..8 {
                    let mut bytes = make_opaque_bytes(len);
                    bytes[pos * 4 + 3] = !(1u8 << bit);
                    assert!(
                        !bgra_pixels_are_opaque(&bytes),
                        "expected false for len={len} pos={pos} bit={bit}"
                    );
                }
            }
        }

        for offset in 1..4 {
            let mut buf = vec![0u8; offset + 4227];
            buf[offset..].copy_from_slice(&make_opaque_bytes(4227));
            assert!(bgra_pixels_are_opaque(&buf[offset..]));
            for pos in [0, 31, 511, 512, 4227 / 4 - 1] {
                let mut translucent = buf.clone();
                translucent[offset + pos * 4 + 3] = 254;
                assert!(!bgra_pixels_are_opaque(&translucent[offset..]));
            }
        }

        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let len = (next() % 5000) as usize;
            let mut bytes = make_opaque_bytes(len);
            if len >= 4 && next() % 2 == 0 {
                let pos = (next() as usize) % (len / 4);
                bytes[pos * 4 + 3] = (next() % 255) as u8;
            }
            assert_eq!(bgra_pixels_are_opaque(&bytes), reference(&bytes));
        }
    }
}
