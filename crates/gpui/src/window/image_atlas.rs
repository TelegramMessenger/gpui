use super::HitTest;
use super::frame_records::{FrameRecords, FreedRecords};
use crate::{
    App, AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, BufferRelease, DevicePixels,
    ImageId, ParsedSvg, PlatformAtlas, RenderImage, RenderImageParams, Size, TextCacheTrimMode,
    TileId, Window, WindowVisibility,
    arena::ArenaTrimMode,
    assets::{DrawId, StreamedFrame},
    buffer_retention::{BufferRetention, min_capacity_for, shrink_map},
};
use anyhow::Result;
use gpui_util::{
    ResultExt,
    collections::{FxHashMap, FxHashSet},
};
use std::{
    borrow::Cow,
    collections::hash_map::Entry,
    rc::Rc,
    sync::{Arc, Weak},
};

pub(super) const MAX_INACTIVE_IMAGE_ATLAS_BYTES: usize = 64 * 1024 * 1024;

/// Unused glyphs and SVGs stay in the atlas until at least this many bytes are added.
pub(super) const MIN_SPRITE_EVICTION_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SpriteEvictionMode {
    OnBudgetExceeded,
    Idle,
    Hidden,
}

fn shared_atlas_painted_image_params(
    sprite_atlas: &Rc<dyn PlatformAtlas>,
    cx: &App,
) -> FxHashSet<RenderImageParams> {
    let mut protected = FxHashSet::default();
    for other in cx.windows.values().flatten() {
        if !Rc::ptr_eq(&other.sprite_atlas, sprite_atlas) {
            continue;
        }
        for key in other
            .rendered_frame
            .painted_images
            .iter()
            .chain(other.rendered_frame.records.painted_image_keys())
        {
            if let Some(tile) = other.image_atlas_cache.resident_tiles.get(key) {
                protected.insert(tile.params);
            }
        }
    }
    protected
}

/// A few short-circuiting searches cost less than marking every paint in a frame.
const SMALL_DROP_LIMIT: usize = 8;

/// Identifies an image tile in [`WindowImageAtlasCache`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ImageTileKey {
    Frame(RenderImageParams),
    Svg(SvgRasterKey),
}

impl ImageTileKey {
    #[cfg(test)]
    pub(super) fn frame_id(self) -> (ImageId, usize) {
        match self {
            Self::Frame(params) => (params.image_id, params.frame_index),
            Self::Svg(key) => (key.image_id, 0),
        }
    }

    fn image_id(self) -> ImageId {
        match self {
            Self::Frame(params) => params.image_id,
            Self::Svg(key) => key.image_id,
        }
    }
}

/// An SVG image rasterized at the size it is painted at.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SvgRasterKey {
    image_id: ImageId,
    size: Size<DevicePixels>,
}

/// A size at which an SVG image was painted with a raster of another size.
struct SvgRasterRequest {
    image: std::sync::Weak<RenderImage>,
    svg: Arc<ParsedSvg>,
    size: Size<DevicePixels>,
    views: FxHashMap<crate::EntityId, RequestedSizes>,
    task: Option<crate::Task<()>>,
}

/// The sizes that a view asked for in the last frame that drew it, to draw it again when a
/// raster is ready.
#[derive(Default)]
struct RequestedSizes {
    frame: u64,
    sizes: gpui_util::collections::FxHashSet<Size<DevicePixels>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ImageAllocation {
    Texture(AtlasTextureId),
    Tile(TileId),
}

struct ResidentImageTile {
    /// Where the tile is stored in the sprite atlas.
    params: RenderImageParams,
    tile: AtlasTile,
    atlas_generation: u64,
    allocation: ImageAllocation,
    bytes: usize,
    last_used_frame: u64,
    drop_requested: bool,
    pinned_for_reap: bool,
    animation_over_budget: bool,
}

#[derive(Default)]
struct InactiveTextureGroup {
    has_active: bool,
    has_inactive: bool,
    max_last_used_frame: u64,
    bytes: usize,
    eviction_index: Option<usize>,
}

struct ImageOwner {
    id: ImageId,
    image: Weak<RenderImage>,
    tiles: usize,
}

#[derive(Default)]
struct ImageOwners {
    indices: FxHashMap<ImageId, usize>,
    entries: Vec<ImageOwner>,
    checked_generation: usize,
    retention: BufferRetention,
}

impl ImageOwners {
    fn trim(&mut self) {
        // The index and the dense owner list always have the same number of entries.
        if let Some(target) = self.retention.shrink_target(
            self.entries.len(),
            self.entries.capacity(),
            min_capacity_for::<(ImageOwner, (ImageId, usize))>(),
        ) {
            self.entries.shrink_to(target);
            self.indices.shrink_to(target);
        }
    }

    fn add_tile(&mut self, data: &Arc<RenderImage>) {
        let index = self.indices.entry(data.id).or_insert_with(|| {
            let index = self.entries.len();
            self.entries.push(ImageOwner {
                id: data.id,
                image: Arc::downgrade(data),
                tiles: 0,
            });
            index
        });
        self.entries[*index].tiles += 1;
    }

    fn remove_tile(&mut self, key: ImageTileKey) {
        let id = key.image_id();
        let index = self.indices[&id];
        let owner = &mut self.entries[index];
        owner.tiles -= 1;
        if owner.tiles == 0 {
            self.indices.remove(&id);
            self.entries.swap_remove(index);
            if let Some(moved) = self.entries.get(index) {
                self.indices.insert(moved.id, index);
            }
        }
    }

    fn is_dropped(&self, key: ImageTileKey) -> bool {
        self.entries[self.indices[&key.image_id()]]
            .image
            .strong_count()
            == 0
    }

    fn has_expired_owner(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.image.strong_count() == 0)
    }

    fn count_dropped_tiles_until_batch(&mut self) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        let generation = RenderImage::drop_generation();
        if self.checked_generation == generation {
            return 0;
        }
        let mut dropped = 0;
        for owner in &self.entries {
            if owner.image.strong_count() == 0 {
                dropped += owner.tiles;
                if dropped > SMALL_DROP_LIMIT {
                    break;
                }
            }
        }
        // A paint record may still pin a dropped tile. Retry even without another drop.
        if dropped == 0 {
            self.checked_generation = generation;
        }
        dropped
    }
}

/// What the resident tiles add up to. It tells most frames that no tile has to go without a look
/// at each of them.
#[derive(Default)]
struct ResidentTotals {
    textures: FxHashMap<AtlasTextureId, ResidentTexture>,
    /// The sum of [`ResidentTexture::bytes`] and the individually stored tiles.
    bytes: usize,
    drop_requested: usize,
    animation_over_budget: usize,
}

#[derive(Default)]
struct ResidentTexture {
    tiles: usize,
    tile_bytes: usize,
    texture_bytes: usize,
    last_active_frame: u64,
}

impl ResidentTexture {
    /// The most that the texture can count as while it is inactive.
    fn bytes(&self) -> usize {
        self.tile_bytes.max(self.texture_bytes)
    }
}

impl ResidentTotals {
    fn add(&mut self, tile: &ResidentImageTile, sprite_atlas: &dyn PlatformAtlas) {
        self.drop_requested += usize::from(tile.drop_requested);
        self.animation_over_budget += usize::from(tile.animation_over_budget);
        let ImageAllocation::Texture(id) = tile.allocation else {
            self.bytes += tile.bytes;
            return;
        };
        let texture = self.textures.entry(id).or_default();
        self.bytes -= texture.bytes();
        texture.tiles += 1;
        texture.tile_bytes += tile.bytes;
        texture.texture_bytes = sprite_atlas.texture_bytes(id);
        self.bytes += texture.bytes();
    }

    fn remove(&mut self, tile: &ResidentImageTile) {
        self.drop_requested -= usize::from(tile.drop_requested);
        self.animation_over_budget -= usize::from(tile.animation_over_budget);
        let ImageAllocation::Texture(id) = tile.allocation else {
            self.bytes -= tile.bytes;
            return;
        };
        let Entry::Occupied(mut entry) = self.textures.entry(id) else {
            debug_assert!(false, "a resident tile was not counted");
            return;
        };
        let texture = entry.get_mut();
        self.bytes -= texture.bytes();
        texture.tiles -= 1;
        texture.tile_bytes -= tile.bytes;
        if texture.tiles == 0 {
            entry.remove();
        } else {
            self.bytes += texture.bytes();
        }
    }
}

#[derive(Clone, Copy)]
enum IdleCompaction {
    Ready,
    RedrawPending,
    Redrawn,
}

const HOT_IMAGE_SLOTS: usize = 256;
const HOT_IMAGE_MASK: usize = HOT_IMAGE_SLOTS - 1;

#[derive(Clone, Copy)]
struct HotImageTile {
    key: ImageTileKey,
    tile: AtlasTile,
    atlas_generation: u64,
    root_painted_frame: Option<u64>,
    hot_generation: u32,
}

impl HotImageTile {
    const EMPTY: Self = Self {
        key: ImageTileKey::Frame(RenderImageParams {
            image_id: ImageId(0),
            frame_index: 0,
        }),
        tile: AtlasTile {
            texture_id: AtlasTextureId {
                index: 0,
                kind: crate::AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(0),
            padding: 0,
            bounds: crate::Bounds {
                origin: crate::Point {
                    x: DevicePixels(0),
                    y: DevicePixels(0),
                },
                size: Size {
                    width: DevicePixels(0),
                    height: DevicePixels(0),
                },
            },
        },
        atlas_generation: 0,
        root_painted_frame: None,
        hot_generation: 0,
    };
}

#[cold]
fn alloc_hot_image_tiles() -> Box<[HotImageTile; HOT_IMAGE_SLOTS]> {
    vec![HotImageTile::EMPTY; HOT_IMAGE_SLOTS]
        .into_boxed_slice()
        .try_into()
        .ok()
        .expect("hot image table length matches HOT_IMAGE_SLOTS")
}

#[inline(always)]
fn hot_image_slot(key: ImageTileKey) -> usize {
    let raw = match key {
        ImageTileKey::Frame(params) => {
            (params.image_id.0 as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ (params.frame_index as u64)
        }
        ImageTileKey::Svg(svg) => {
            (svg.image_id.0 as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ ((svg.size.width.0 as u64) << 16)
                ^ (svg.size.height.0 as u64)
                ^ 1
        }
    };
    ((raw >> 12) ^ raw) as usize & HOT_IMAGE_MASK
}

pub(super) struct WindowImageAtlasCache {
    compaction: IdleCompaction,
    frame_counter: u64,
    svg_requests: FxHashMap<ImageId, SvgRasterRequest>,
    max_inactive_bytes: usize,
    resident_tiles: FxHashMap<ImageTileKey, ResidentImageTile>,
    hot_tiles: Option<Box<[HotImageTile; HOT_IMAGE_SLOTS]>>,
    hot_generation: u32,
    cached_max_dimension: Option<(u64, DevicePixels)>,
    /// Changes with each tile that `resident_tiles` gets or loses.
    totals: ResidentTotals,
    tile_retention: BufferRetention,
    owners: ImageOwners,
}

impl WindowImageAtlasCache {
    pub(super) fn new(max_inactive_bytes: usize) -> Self {
        Self {
            compaction: IdleCompaction::Ready,
            frame_counter: 0,
            svg_requests: FxHashMap::default(),
            max_inactive_bytes,
            resident_tiles: FxHashMap::default(),
            hot_tiles: None,
            hot_generation: 1,
            cached_max_dimension: None,
            totals: ResidentTotals::default(),
            tile_retention: BufferRetention::default(),
            owners: ImageOwners::default(),
        }
    }

    #[inline]
    fn invalidate_hot_tiles(&mut self) {
        self.hot_generation = self.hot_generation.wrapping_add(1);
        if self.hot_generation == 0 {
            self.hot_tiles = None;
            self.hot_generation = 1;
        }
    }

    #[inline]
    fn max_texture_dimension(
        &mut self,
        atlas_generation: u64,
        sprite_atlas: &dyn PlatformAtlas,
    ) -> DevicePixels {
        if let Some((generation, dimension)) = self.cached_max_dimension
            && generation == atlas_generation
        {
            return dimension;
        }
        let dimension = sprite_atlas.max_texture_dimension();
        self.cached_max_dimension = Some((atlas_generation, dimension));
        dimension
    }

    #[inline]
    fn release_hot_cache(&mut self) {
        self.hot_tiles = None;
        self.hot_generation = 1;
        self.cached_max_dimension = None;
    }

    #[inline]
    fn cached_tile(
        &mut self,
        key: ImageTileKey,
        atlas_generation: u64,
        at_root: bool,
    ) -> Option<(AtlasTile, bool)> {
        let slot = hot_image_slot(key);
        let frame_counter = self.frame_counter;
        let hot_generation = self.hot_generation;
        if let Some(hot_tiles) = self.hot_tiles.as_deref_mut() {
            let hot = &mut hot_tiles[slot];
            if hot.hot_generation == hot_generation
                && hot.atlas_generation == atlas_generation
                && hot.key == key
            {
                let already_at_root = if at_root {
                    let already = hot.root_painted_frame == Some(frame_counter);
                    hot.root_painted_frame = Some(frame_counter);
                    already
                } else {
                    false
                };
                return Some((hot.tile, already_at_root));
            }
        }
        let resident = self.resident_tiles.get_mut(&key)?;
        if resident.atlas_generation != atlas_generation {
            return None;
        }
        resident.last_used_frame = frame_counter;
        resident.pinned_for_reap = false;
        let tile = resident.tile;
        let hot_tiles = self.hot_tiles.get_or_insert_with(alloc_hot_image_tiles);
        hot_tiles[slot] = HotImageTile {
            key,
            tile,
            atlas_generation,
            root_painted_frame: at_root.then_some(frame_counter),
            hot_generation,
        };
        Some((tile, false))
    }

    fn record_tile(
        &mut self,
        data: &Arc<RenderImage>,
        key: ImageTileKey,
        params: RenderImageParams,
        sprite_atlas: &dyn PlatformAtlas,
        tile: AtlasTile,
    ) {
        let atlas_generation = sprite_atlas.images_generation().unwrap_or(0);
        let size = tile.bounds.size;
        let (allocation, bytes) = match sprite_atlas.independent_image_bytes(tile.tile_id) {
            Some(bytes) => (ImageAllocation::Tile(tile.tile_id), bytes),
            None => {
                let tile_bytes = (size.width.0.max(0) as usize)
                    .saturating_mul(size.height.0.max(0) as usize)
                    .saturating_mul(4);
                let bytes = if crate::is_dedicated_atlas_size(size) {
                    sprite_atlas.texture_bytes(tile.texture_id).max(tile_bytes)
                } else {
                    tile_bytes
                };
                (ImageAllocation::Texture(tile.texture_id), bytes)
            }
        };
        // Each paint of an image gets here, nearly always with the tile it already had.
        if let Some(resident) = self.resident_tiles.get_mut(&key)
            && resident.allocation == allocation
            && resident.bytes == bytes
            && resident.params == params
        {
            resident.tile = tile;
            resident.atlas_generation = atlas_generation;
            resident.last_used_frame = self.frame_counter;
            resident.pinned_for_reap = false;
            self.invalidate_hot_tiles();
            return;
        }
        let animation_over_budget = match data.retained_frame_count() {
            _ if data.stream().is_some() => true,
            0 | 1 => false,
            count => bytes.saturating_mul(count) > self.max_inactive_bytes,
        };
        let previous = self.resident_tiles.remove(&key);
        match &previous {
            Some(previous) => self.totals.remove(previous),
            None => self.owners.add_tile(data),
        }
        let resident = ResidentImageTile {
            params,
            tile,
            atlas_generation,
            allocation,
            bytes,
            last_used_frame: self.frame_counter,
            drop_requested: previous.is_some_and(|previous| previous.drop_requested),
            pinned_for_reap: false,
            animation_over_budget,
        };
        self.totals.add(&resident, sprite_atlas);
        self.resident_tiles.insert(key, resident);
        self.invalidate_hot_tiles();
    }

    fn svg_tile(
        &mut self,
        key: SvgRasterKey,
        sprite_atlas: &dyn PlatformAtlas,
    ) -> Option<(ImageTileKey, RenderImageParams, AtlasTile)> {
        let key = ImageTileKey::Svg(key);
        let resident = self.resident_tiles.get(&key)?;
        if let Some(generation) = sprite_atlas.images_generation()
            && resident.atlas_generation == generation
        {
            return Some((key, resident.params, resident.tile));
        }
        let params = resident.params;
        let tile = sprite_atlas
            .get_or_insert_with(AtlasKey::from(params), &mut || Ok(None))
            .log_err()
            .flatten();
        if tile.is_none() {
            self.remove_tile(key);
        }
        Some((key, params, tile?))
    }

    /// The raster to stretch over the size of `key`, if there is one that still looks similar.
    fn similar_svg_raster(&self, key: SvgRasterKey) -> Option<SvgRasterKey> {
        /// Smaller images, such as icons, are always rasterized while they are painted.
        const MIN_PIXELS: i64 = 256 * 256;

        let size = key.size.map(|side| i64::from(side.0));
        if size.width * size.height <= MIN_PIXELS {
            return None;
        }
        let similar = |side: i64, other: i64| side <= other * 2 && other <= side * 2;
        self.resident_tiles
            .keys()
            .filter_map(|tile| {
                let ImageTileKey::Svg(tile) = *tile else {
                    return None;
                };
                let other = tile.size.map(|side| i64::from(side.0));
                let distance =
                    (size.width - other.width).abs() + (size.height - other.height).abs();
                (tile.image_id == key.image_id
                    && similar(size.width, other.width)
                    && similar(size.height, other.height))
                .then_some((distance, tile))
            })
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, tile)| tile)
    }

    fn request_drop(
        &mut self,
        data: &RenderImage,
        sprite_atlas: &dyn PlatformAtlas,
        rendered_painted: &[ImageTileKey],
        records: &FrameRecords,
    ) {
        for frame_index in 0..data.retained_frame_count() {
            let params = RenderImageParams {
                image_id: data.id,
                frame_index,
            };
            let key = ImageTileKey::Frame(params);
            if rendered_painted.contains(&key) || records.contains_painted_image(key) {
                if let Some(tile) = self.resident_tiles.get_mut(&key)
                    && !tile.drop_requested
                {
                    tile.drop_requested = true;
                    self.totals.drop_requested += 1;
                }
            } else {
                self.remove_tile(key);
                sprite_atlas.remove(&AtlasKey::from(params));
            }
        }
        if data.svg.is_some() {
            let empty_protected = FxHashSet::default();
            let mut newly_requested = 0;
            self.retain_tiles(sprite_atlas, &empty_protected, |key, tile, _| {
                if !matches!(key, ImageTileKey::Svg(key) if key.image_id == data.id) {
                    return true;
                }
                if rendered_painted.contains(key) || records.contains_painted_image(*key) {
                    newly_requested += usize::from(!tile.drop_requested);
                    tile.drop_requested = true;
                    return true;
                }
                false
            });
            self.totals.drop_requested += newly_requested;
        }
    }

    #[cfg(test)]
    fn finish_frame(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        rendered_painted: &[ImageTileKey],
    ) {
        self.finish_frame_with_protected(sprite_atlas, rendered_painted, FxHashSet::default);
    }

    fn finish_frame_with_protected(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        rendered_painted: &[ImageTileKey],
        protected_images: impl FnOnce() -> FxHashSet<RenderImageParams>,
    ) {
        self.frame_counter = self.frame_counter.wrapping_add(1);
        let used = self.resident_tiles.len();
        shrink_map(&mut self.resident_tiles, &mut self.tile_retention, used);
        self.owners.trim();
        if self.resident_tiles.is_empty() {
            return;
        }
        let current_frame = self.frame_counter;

        let mut active_tiles = 0;
        let mut inactive_bytes = self.totals.bytes;
        let mut last_texture = None;
        for key in rendered_painted {
            if let Some(tile) = self.resident_tiles.get_mut(key)
                && tile.last_used_frame != current_frame
            {
                tile.last_used_frame = current_frame;
                active_tiles += 1;
                inactive_bytes -= tile.bytes;
                // Only the inactive tiles of a texture count while one of its tiles is active.
                if let ImageAllocation::Texture(id) = tile.allocation
                    && last_texture.replace(id) != Some(id)
                    && let Some(texture) = self.totals.textures.get_mut(&id)
                    && texture.last_active_frame != current_frame
                {
                    texture.last_active_frame = current_frame;
                    inactive_bytes -= texture.bytes() - texture.tile_bytes;
                }
            }
        }
        let inactive_tiles = self.resident_tiles.len() - active_tiles;
        if inactive_tiles == 0 {
            return;
        }

        let check_owners = self.owners.has_expired_owner();
        if !check_owners
            && self.totals.drop_requested == 0
            && self.totals.animation_over_budget == 0
            && inactive_bytes <= self.max_inactive_bytes
        {
            return;
        }

        let protected_images = protected_images();
        let mut texture_groups = FxHashMap::<ImageAllocation, InactiveTextureGroup>::default();
        self.retain_tiles(sprite_atlas, &protected_images, |key, tile, owners| {
            let active = tile.last_used_frame == current_frame;
            if !active
                && (tile.drop_requested
                    || tile.animation_over_budget
                    || (check_owners && owners.is_dropped(*key)))
            {
                return false;
            }
            let group = texture_groups.entry(tile.allocation).or_default();
            if active {
                group.has_active = true;
            } else {
                group.has_inactive = true;
                group.max_last_used_frame = group.max_last_used_frame.max(tile.last_used_frame);
                group.bytes = group.bytes.saturating_add(tile.bytes);
            }
            true
        });

        let mut total_inactive_bytes = 0usize;
        for (&allocation, group) in &mut texture_groups {
            if !group.has_active {
                let bytes = match allocation {
                    ImageAllocation::Texture(id) => sprite_atlas.texture_bytes(id),
                    // A scaled copy can expire while its picture is off screen.
                    ImageAllocation::Tile(id) => {
                        sprite_atlas.independent_image_bytes(id).unwrap_or(0)
                    }
                };
                if bytes != 0 {
                    group.bytes = bytes;
                }
            }
            total_inactive_bytes = total_inactive_bytes.saturating_add(group.bytes);
        }
        if total_inactive_bytes <= self.max_inactive_bytes {
            return;
        }

        let mut evictions = texture_groups
            .iter()
            .filter(|(_, group)| group.has_inactive)
            .map(|(&id, group)| (group.max_last_used_frame, id, Vec::new()))
            .collect::<Vec<_>>();
        evictions.sort_unstable_by_key(|(frame, _, _)| *frame);
        for (index, (_, id, _)) in evictions.iter().enumerate() {
            if total_inactive_bytes <= self.max_inactive_bytes {
                break;
            }
            let group = texture_groups.get_mut(id).expect("group from this frame");
            group.eviction_index = Some(index);
            total_inactive_bytes = total_inactive_bytes.saturating_sub(group.bytes);
        }
        for (&key, tile) in &self.resident_tiles {
            if tile.last_used_frame != current_frame
                && let Some(index) = texture_groups[&tile.allocation].eviction_index
            {
                evictions[index].2.push(key);
            }
        }
        for key in evictions.into_iter().flat_map(|(_, _, keys)| keys) {
            if let Some(tile) = self.remove_tile(key)
                && !protected_images.contains(&tile.params)
            {
                sprite_atlas.remove(&AtlasKey::from(tile.params));
            }
        }
    }

    fn clear_all(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        protected_images: &FxHashSet<RenderImageParams>,
    ) {
        self.svg_requests = FxHashMap::default();
        for (_, tile) in self.resident_tiles.drain() {
            if !protected_images.contains(&tile.params) {
                sprite_atlas.remove(&AtlasKey::from(tile.params));
            }
        }
        self.resident_tiles = FxHashMap::default();
        self.release_hot_cache();
        self.totals = ResidentTotals::default();
        self.tile_retention = BufferRetention::default();
        self.owners = ImageOwners::default();
    }

    fn reap_dropped_images(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        rendered_painted: &[ImageTileKey],
        records: &FrameRecords,
    ) {
        let dropped = self.owners.count_dropped_tiles_until_batch();
        if dropped == 0 {
            return;
        }
        let empty_protected = FxHashSet::default();
        if dropped <= SMALL_DROP_LIMIT {
            self.retain_tiles(sprite_atlas, &empty_protected, |key, _, owners| {
                !owners.is_dropped(*key)
                    || rendered_painted.contains(key)
                    || records.contains_painted_image(*key)
            });
            return;
        }
        // A whole grid can lose its last image references in one update.
        // Mark the tiles once instead of rescanning both lists for each owner.
        for key in rendered_painted.iter().chain(records.painted_image_keys()) {
            if let Some(tile) = self.resident_tiles.get_mut(key) {
                tile.pinned_for_reap = true;
            }
        }
        self.retain_tiles(sprite_atlas, &empty_protected, |key, tile, owners| {
            std::mem::take(&mut tile.pinned_for_reap) || !owners.is_dropped(*key)
        });
    }

    fn remove_tile(&mut self, key: ImageTileKey) -> Option<ResidentImageTile> {
        let tile = self.resident_tiles.remove(&key)?;
        self.totals.remove(&tile);
        self.owners.remove_tile(key);
        self.invalidate_hot_tiles();
        Some(tile)
    }

    fn collect_dropped_textures(&self, protected: &mut FxHashSet<AtlasTextureId>) {
        if !self.owners.has_expired_owner() {
            return;
        }
        for (&key, tile) in &self.resident_tiles {
            if let ImageAllocation::Texture(id) = tile.allocation
                && self.owners.is_dropped(key)
            {
                protected.insert(id);
            }
        }
    }

    fn forget_textures(&mut self, textures: &FxHashSet<AtlasTextureId>) -> bool {
        if !textures
            .iter()
            .any(|id| self.totals.textures.contains_key(id))
        {
            return false;
        }
        let mut removed = false;
        self.resident_tiles.retain(|key, tile| {
            let on_reclaimed = matches!(
                tile.allocation,
                ImageAllocation::Texture(id) if textures.contains(&id)
            );
            if !on_reclaimed {
                return true;
            }
            self.totals.remove(tile);
            self.owners.remove_tile(*key);
            removed = true;
            false
        });
        if removed {
            self.invalidate_hot_tiles();
        }
        removed
    }

    fn retain_tiles(
        &mut self,
        sprite_atlas: &dyn PlatformAtlas,
        protected_images: &FxHashSet<RenderImageParams>,
        mut keep: impl FnMut(&ImageTileKey, &mut ResidentImageTile, &ImageOwners) -> bool,
    ) {
        self.resident_tiles.retain(|key, tile| {
            if keep(key, tile, &self.owners) {
                return true;
            }
            self.totals.remove(tile);
            self.owners.remove_tile(*key);
            if !protected_images.contains(&tile.params) {
                sprite_atlas.remove(&AtlasKey::from(tile.params));
            }
            false
        });
        self.invalidate_hot_tiles();
    }
}

/// Shrinks BGRA `pixels` so that neither side is longer than `max_dimension`.
///
/// Each output pixel is the average of the source pixels it covers. Straight-alpha pixels are weighted by their alpha.
fn shrink_to_fit(
    size: Size<DevicePixels>,
    pixels: &[u8],
    premultiplied: bool,
    max_dimension: DevicePixels,
) -> (Size<DevicePixels>, Cow<'_, [u8]>) {
    let longest = size.width.max(size.height);
    if longest <= max_dimension || max_dimension.0 <= 0 {
        return (size, Cow::Borrowed(pixels));
    }
    let shrunk = size.map(|side| {
        let side = i64::from(side.0) * i64::from(max_dimension.0) / i64::from(longest.0);
        DevicePixels(side.max(1) as i32)
    });
    let covered = |index: i32, source: DevicePixels, output: DevicePixels| {
        let edge =
            |index: i32| (i64::from(index) * i64::from(source.0) / i64::from(output.0)) as usize;
        edge(index)..edge(index + 1)
    };

    let row_len = size.width.0 as usize;
    let (pixels, _) = pixels.as_chunks::<4>();
    let mut output = Vec::with_capacity(shrunk.width.0 as usize * shrunk.height.0 as usize * 4);
    for y in 0..shrunk.height.0 {
        let rows = covered(y, size.height, shrunk.height);
        for x in 0..shrunk.width.0 {
            let columns = covered(x, size.width, shrunk.width);
            if rows.len() == 1 && columns.len() == 1 {
                let pixel = pixels[rows.start * row_len + columns.start];
                output.extend(if pixel[3] == 0 { [0; 4] } else { pixel });
                continue;
            }
            let mut color_sum = [0u64; 3];
            let mut alpha_sum = 0u64;
            for row in rows.clone() {
                let row = &pixels[row * row_len..][..row_len];
                for [blue, green, red, alpha] in &row[columns.clone()] {
                    let alpha = u64::from(*alpha);
                    alpha_sum += alpha;
                    let alpha = if premultiplied { 1 } else { alpha };
                    for (sum, channel) in color_sum.iter_mut().zip([blue, green, red]) {
                        *sum += u64::from(*channel) * alpha;
                    }
                }
            }
            let count = (rows.len() * columns.len()) as u64;
            let weight = if premultiplied {
                count
            } else {
                alpha_sum.max(1)
            };
            output.extend(color_sum.map(|sum| ((sum + weight / 2) / weight) as u8));
            output.push(((alpha_sum + count / 2) / count) as u8);
        }
    }
    (shrunk, Cow::Owned(output))
}

/// Multiplies straight-alpha BGRA colors by their alpha, borrowing unchanged images.
fn premultiply(pixels: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    const BLOCK_PIXELS: usize = 128;
    // Keep the opaque scan vectorized. Transparent black is also unchanged, but
    // a fully transparent pixel with hidden color still needs that color cleared.
    let Some(first) = pixels
        .as_chunks::<4>()
        .0
        .chunks(BLOCK_PIXELS)
        .position(|block| {
            block.iter().fold(u8::MAX, |alpha, pixel| alpha & pixel[3]) != u8::MAX
                && block
                    .iter()
                    .any(|pixel| pixel[3] != u8::MAX && *pixel != [0; 4])
        })
    else {
        return pixels;
    };
    let mut pixels = pixels.into_owned();
    for [color @ .., alpha] in &mut pixels.as_chunks_mut::<4>().0[first * BLOCK_PIXELS..] {
        for channel in color {
            *channel = ((u16::from(*channel) * u16::from(*alpha) + 127) / 255) as u8;
        }
    }
    Cow::Owned(pixels)
}

pub(super) enum PaintedFrame {
    Retained(usize),
    Streamed(StreamedFrame),
}

impl Window {
    pub(super) fn image_draw_id(&self) -> DrawId {
        DrawId {
            window: self.handle.window_id(),
            frame: self.image_atlas_cache.frame_counter,
        }
    }

    /// The atlas tile to paint `image` from, in premultiplied BGRA.
    pub(super) fn image_tile_for_paint(
        &mut self,
        image: &Arc<RenderImage>,
        frame: &PaintedFrame,
        svg_size: Option<Size<DevicePixels>>,
    ) -> Result<Option<AtlasTile>> {
        let frame_index = match frame {
            PaintedFrame::Retained(index) => *index,
            PaintedFrame::Streamed(streamed) => streamed.index,
        };
        let atlas_generation = self.sprite_atlas.images_generation();
        if let Some(generation) = atlas_generation {
            let key = match svg_size {
                Some(size) => {
                    let max_dimension = self
                        .image_atlas_cache
                        .max_texture_dimension(generation, self.sprite_atlas.as_ref());
                    ImageTileKey::Svg(SvgRasterKey {
                        image_id: image.id,
                        size: ParsedSvg::paint_raster_size(size, max_dimension),
                    })
                }
                None => ImageTileKey::Frame(RenderImageParams {
                    image_id: image.id,
                    frame_index,
                }),
            };
            let at_root = self.rendered_frame.records.is_at_root();
            if let Some((tile, already_at_root)) =
                self.image_atlas_cache.cached_tile(key, generation, at_root)
            {
                if !already_at_root {
                    self.rendered_frame.records.push_painted_image(key);
                }
                return Ok(Some(tile));
            }
        }
        let raster = svg_size.and_then(|size| self.svg_raster(image, size));
        let (key, params, tile) = match raster {
            Some(raster) => raster,
            None => {
                let params = RenderImageParams {
                    image_id: image.id,
                    frame_index,
                };
                let (premultiplied, size, shared) = match frame {
                    PaintedFrame::Retained(index) => (
                        image.is_premultiplied(*index),
                        image.size(*index),
                        image.shared_pixels(*index),
                    ),
                    PaintedFrame::Streamed(streamed) => (
                        streamed.frame.image.is_premultiplied(),
                        streamed.frame.size(),
                        Some(streamed.frame.image.shared_pixels()),
                    ),
                };
                let mut tile = None;
                if let Some(pixels) = shared {
                    tile = self
                        .sprite_atlas
                        .share_image(params, size, pixels, premultiplied)?;
                }
                if tile.is_none() {
                    let max_dimension = self.sprite_atlas.max_texture_dimension();
                    tile = self
                        .sprite_atlas
                        .get_or_insert_with(params.into(), &mut || {
                            let bytes = match frame {
                                PaintedFrame::Retained(index) => image
                                    .as_bytes(*index)
                                    .expect("It's the caller's job to pass a valid frame index"),
                                PaintedFrame::Streamed(streamed) => streamed.frame.as_bytes(),
                            };
                            let (size, bytes) =
                                shrink_to_fit(size, bytes, premultiplied, max_dimension);
                            let bytes = if premultiplied {
                                bytes
                            } else {
                                premultiply(bytes)
                            };
                            Ok(Some((size, bytes)))
                        })?;
                }
                let Some(tile) = tile else {
                    return Ok(None);
                };
                (ImageTileKey::Frame(params), params, tile)
            }
        };
        if tile.bounds.is_empty() {
            return Ok(None);
        }
        self.rendered_frame.records.push_painted_image(key);
        self.image_atlas_cache
            .record_tile(image, key, params, self.sprite_atlas.as_ref(), tile);
        Ok(Some(tile))
    }

    /// Starts to rasterize the SVG images that this frame drew with a raster of another size.
    pub(super) fn rasterize_requested_svgs(&mut self, cx: &crate::App) {
        let window = self.handle;
        for (&image_id, request) in &mut self.image_atlas_cache.svg_requests {
            if request.task.is_some() {
                continue;
            }
            let (svg, size) = (request.svg.clone(), request.size);
            let raster = cx
                .background_executor()
                .spawn(async move { svg.rasterize_for_paint(size).log_err() });
            request.task = Some(cx.spawn(async move |cx| {
                let raster = raster.await;
                window
                    .update(cx, |_, window, cx| {
                        window.finish_svg_raster(image_id, raster, cx);
                    })
                    .ok();
            }));
        }
    }

    fn finish_svg_raster(
        &mut self,
        image_id: ImageId,
        raster: Option<(Size<DevicePixels>, Vec<u8>)>,
        cx: &mut crate::App,
    ) {
        let sprite_atlas = self.sprite_atlas.as_ref();
        let cache = &mut self.image_atlas_cache;
        let Some(mut request) = cache.svg_requests.remove(&image_id) else {
            return;
        };
        let Some(image) = request.image.upgrade() else {
            return;
        };
        let key = SvgRasterKey {
            image_id,
            size: request.size,
        };
        if !cache.resident_tiles.contains_key(&ImageTileKey::Svg(key)) {
            let raster =
                raster.and_then(|raster| Self::insert_svg_raster(key, raster, sprite_atlas));
            let Some((key, params, tile)) = raster else {
                // The views of this size would only ask for the same raster again.
                request.views.retain(|_, requested| {
                    requested.sizes.remove(&request.size);
                    !requested.sizes.is_empty()
                });
                let next = request.views.values().flat_map(|view| &view.sizes).next();
                if let Some(&size) = next {
                    let request = SvgRasterRequest {
                        size,
                        task: None,
                        ..request
                    };
                    cache.svg_requests.insert(image_id, request);
                    self.rasterize_requested_svgs(cx);
                }
                return;
            };
            cache.record_tile(&image, key, params, sprite_atlas, tile);
        }
        for view in request.views.into_keys() {
            cx.notify(view);
        }
    }

    fn svg_raster(
        &mut self,
        image: &Arc<RenderImage>,
        size: Size<DevicePixels>,
    ) -> Option<(ImageTileKey, RenderImageParams, AtlasTile)> {
        let sprite_atlas = self.sprite_atlas.as_ref();
        let cache = &mut self.image_atlas_cache;
        let key = SvgRasterKey {
            image_id: image.id,
            size: ParsedSvg::paint_raster_size(size, sprite_atlas.max_texture_dimension()),
        };
        if let Some(raster) = cache.svg_tile(key, sprite_atlas) {
            return Some(raster);
        }
        let svg = image.svg.as_ref()?;
        if let Some(view) = self.rendered_entity_stack.last().copied()
            && let Some(similar) = cache.similar_svg_raster(key)
            && let Some(raster) = cache.svg_tile(similar, sprite_atlas)
        {
            // Later sizes wait for the raster in progress, so a slow one is finished too.
            let frame = cache.frame_counter;
            let requested = cache
                .svg_requests
                .entry(image.id)
                .or_insert_with(|| SvgRasterRequest {
                    image: Arc::downgrade(image),
                    svg: svg.clone(),
                    size: key.size,
                    views: FxHashMap::default(),
                    task: None,
                })
                .views
                .entry(view)
                .or_default();
            if requested.frame != frame {
                requested.frame = frame;
                requested.sizes.clear();
            }
            requested.sizes.insert(key.size);
            return Some(raster);
        }
        let raster = svg.rasterize_for_paint(key.size).log_err()?;
        Self::insert_svg_raster(key, raster, sprite_atlas)
    }

    fn insert_svg_raster(
        key: SvgRasterKey,
        (size, bytes): (Size<DevicePixels>, Vec<u8>),
        sprite_atlas: &dyn PlatformAtlas,
    ) -> Option<(ImageTileKey, RenderImageParams, AtlasTile)> {
        let params = RenderImageParams {
            image_id: ImageId::next(),
            frame_index: 0,
        };
        let tile = sprite_atlas
            .get_or_insert_with(AtlasKey::from(params), &mut || {
                Ok(Some((size, Cow::Borrowed(&bytes))))
            })
            .log_err()
            .flatten()?;
        Some((ImageTileKey::Svg(key), params, tile))
    }

    pub(super) fn finish_image_atlas_frame(&mut self, cx: &App) {
        self.image_atlas_cache.finish_frame_with_protected(
            self.sprite_atlas.as_ref(),
            &self.rendered_frame.painted_images,
            || shared_atlas_painted_image_params(&self.sprite_atlas, cx),
        );
    }

    fn collect_painted_tiles(&self, painted: &mut FxHashSet<(AtlasTextureId, TileId)>) {
        // Views that are reused in later frames keep the tiles they were painted with,
        // and uncached root views stream sprites directly into the scene without a record.
        self.rendered_frame.records.collect_painted_tiles(painted);
        painted.extend(
            self.rendered_frame
                .scene
                .monochrome_sprites
                .iter()
                .map(|sprite| (sprite.tile.texture_id, sprite.tile.tile_id)),
        );
        painted.extend(
            self.rendered_frame
                .scene
                .subpixel_sprites
                .iter()
                .map(|sprite| (sprite.tile.texture_id, sprite.tile.tile_id)),
        );
        painted.extend(
            self.rendered_frame
                .scene
                .polychrome_sprites
                .iter()
                .map(|sprite| (sprite.tile.texture_id, sprite.tile.tile_id)),
        );
    }

    pub(super) fn evict_unused_sprites(&mut self, mode: SpriteEvictionMode, cx: &mut App) {
        match mode {
            SpriteEvictionMode::OnBudgetExceeded => {
                if self.glyph_cache.added_tile_bytes <= self.glyph_cache.max_added_tile_bytes {
                    return;
                }
            }
            SpriteEvictionMode::Idle => {
                self.image_atlas_cache.release_hot_cache();
                if !self.glyph_cache.has_evictable_sprites() {
                    return;
                }
            }
            SpriteEvictionMode::Hidden => {
                self.image_atlas_cache.release_hot_cache();
            }
        }

        let mut own_painted = FxHashSet::default();
        match mode {
            SpriteEvictionMode::OnBudgetExceeded | SpriteEvictionMode::Idle => {
                self.collect_painted_tiles(&mut own_painted);
            }
            SpriteEvictionMode::Hidden => {}
        }

        let mut has_shared_windows = false;
        let mut other_painted = FxHashSet::default();
        for other in cx.windows.values().flatten() {
            if Rc::ptr_eq(&other.sprite_atlas, &self.sprite_atlas) {
                has_shared_windows = true;
                other.collect_painted_tiles(&mut other_painted);
            }
        }
        let is_own_painted =
            |tile: AtlasTile| own_painted.contains(&(tile.texture_id, tile.tile_id));

        let mut unused = FxHashSet::default();
        self.sprite_atlas.remove_where(&mut |key| {
            match key {
                AtlasKey::Glyph(_) | AtlasKey::Svg(_) => {
                    unused.insert(key.clone());
                }
                AtlasKey::Image(_) => {}
            }
            false
        });
        let mut own_painted_bytes = 0usize;
        let mut own_kept_sprites = 0usize;
        let mut removed_glyph = false;
        unused.retain(|key| {
            let tile = self
                .sprite_atlas
                .get_or_insert_with(key.clone(), &mut || Ok(None))
                .log_err()
                .flatten();
            let Some(tile) = tile else {
                return true;
            };
            if is_own_painted(tile) {
                let bytes_per_pixel = match key.texture_kind() {
                    AtlasTextureKind::Monochrome => 1,
                    AtlasTextureKind::Polychrome | AtlasTextureKind::Subpixel => 4,
                };
                let size = tile.bounds.size;
                own_painted_bytes +=
                    size.width.0 as usize * size.height.0 as usize * bytes_per_pixel;
                own_kept_sprites += 1;
                return false;
            }
            if other_painted.contains(&(tile.texture_id, tile.tile_id)) {
                return false;
            }
            match key {
                AtlasKey::Glyph(_) => removed_glyph = true,
                AtlasKey::Svg(_) | AtlasKey::Image(_) => {}
            }
            true
        });

        if self.sprite_atlas.take_glyphs_invalidated() {
            self.glyph_cache.clear();
            if has_shared_windows {
                for other in cx.windows.values_mut().flatten() {
                    if Rc::ptr_eq(&other.sprite_atlas, &self.sprite_atlas) {
                        other.glyph_cache.clear();
                    }
                }
            }
        }
        if !unused.is_empty() {
            self.sprite_atlas
                .remove_where(&mut |key| unused.contains(key));
            self.sprite_atlas.take_glyphs_invalidated();
        }
        if has_shared_windows && removed_glyph {
            for other in cx.windows.values_mut().flatten() {
                if Rc::ptr_eq(&other.sprite_atlas, &self.sprite_atlas) {
                    other.glyph_cache.entries.retain(|_, glyph| {
                        glyph.tile.is_none_or(|tile| {
                            other_painted.contains(&(tile.texture_id, tile.tile_id))
                        })
                    });
                    other.glyph_cache.invalidate_hot_cache();
                }
            }
        }

        match mode {
            SpriteEvictionMode::Hidden => {
                self.glyph_cache.clear();
            }
            SpriteEvictionMode::OnBudgetExceeded | SpriteEvictionMode::Idle => {
                self.glyph_cache
                    .entries
                    .retain(|_, glyph| glyph.tile.is_some_and(is_own_painted));
                self.glyph_cache.invalidate_hot_cache();
                if self.glyph_cache.entries.is_empty() {
                    self.glyph_cache.entries.shrink_to_fit();
                    self.glyph_cache.hot_entries = None;
                    self.glyph_cache.hot_generation = 1;
                    self.glyph_cache.font_margins = FxHashMap::default();
                } else {
                    let capacity_limit = match mode {
                        SpriteEvictionMode::OnBudgetExceeded => {
                            1024.max(self.glyph_cache.entries.len().saturating_mul(4))
                        }
                        SpriteEvictionMode::Idle => {
                            64.max(self.glyph_cache.entries.len().saturating_mul(2))
                        }
                        SpriteEvictionMode::Hidden => unreachable!(),
                    };
                    if self.glyph_cache.entries.capacity() > capacity_limit {
                        self.glyph_cache.entries.shrink_to_fit();
                    }
                }
                self.glyph_cache.added_tile_bytes = 0;
                self.glyph_cache.has_atlas_sprites = own_kept_sprites > 0;
                self.glyph_cache.max_added_tile_bytes =
                    own_painted_bytes.max(MIN_SPRITE_EVICTION_BYTES);
            }
        }
    }

    /// Removes an image from the sprite atlas.
    pub fn drop_image(&mut self, data: Arc<RenderImage>) -> Result<()> {
        self.image_atlas_cache.svg_requests.remove(&data.id);
        self.image_atlas_cache.request_drop(
            &data,
            self.sprite_atlas.as_ref(),
            &self.rendered_frame.painted_images,
            &self.rendered_frame.records,
        );

        Ok(())
    }

    fn collect_referenced_textures(&self, textures: &mut FxHashSet<AtlasTextureId>) {
        textures.extend(self.image_atlas_cache.totals.textures.keys().copied());
        textures.extend(
            self.glyph_cache
                .entries
                .values()
                .filter_map(|glyph| glyph.tile.map(|tile| tile.texture_id)),
        );
        let mut painted = FxHashSet::default();
        self.collect_painted_tiles(&mut painted);
        textures.extend(painted.into_iter().map(|(texture_id, _)| texture_id));
    }

    fn paints_any_texture(&self, textures: &FxHashSet<AtlasTextureId>) -> bool {
        let mut painted = FxHashSet::default();
        self.collect_painted_tiles(&mut painted);
        painted
            .into_iter()
            .any(|(texture_id, _)| textures.contains(&texture_id))
    }

    fn forget_reclaimed_textures(&mut self, reclaimed: &FxHashSet<AtlasTextureId>) {
        let removed_images = self.image_atlas_cache.forget_textures(reclaimed);
        let glyphs_before = self.glyph_cache.entries.len();
        self.glyph_cache.entries.retain(|_, glyph| {
            glyph
                .tile
                .is_none_or(|tile| !reclaimed.contains(&tile.texture_id))
        });
        let removed_glyphs = self.glyph_cache.entries.len() != glyphs_before;
        if removed_glyphs {
            self.glyph_cache.invalidate_hot_cache();
        }
        if removed_images || removed_glyphs || self.paints_any_texture(reclaimed) {
            self.image_atlas_cache.compaction = IdleCompaction::RedrawPending;
            self.refresh_glyphs();
        }
    }

    fn reclaim_sparse_packed_pages(&mut self, cx: &mut App) {
        match self.visibility {
            WindowVisibility::Visible => {}
            WindowVisibility::Hidden => return,
        }

        let mut protected: Option<FxHashSet<AtlasTextureId>> = None;
        let sparse = self.sprite_atlas.sparse_packed_textures(&mut |id| {
            let protected = protected.get_or_insert_with(|| {
                let mut textures = FxHashSet::default();
                self.image_atlas_cache
                    .collect_dropped_textures(&mut textures);
                for other in cx.windows.values().flatten() {
                    if !Rc::ptr_eq(&other.sprite_atlas, &self.sprite_atlas) {
                        continue;
                    }
                    match other.visibility {
                        WindowVisibility::Visible => {
                            other
                                .image_atlas_cache
                                .collect_dropped_textures(&mut textures);
                        }
                        WindowVisibility::Hidden => {
                            other.collect_referenced_textures(&mut textures);
                        }
                    }
                }
                textures
            });
            !protected.contains(&id)
        });
        if sparse.is_empty() {
            return;
        }

        let reclaimed: FxHashSet<AtlasTextureId> = sparse.into_iter().collect();
        let mut candidate_keys = Vec::new();
        self.sprite_atlas.remove_where(&mut |key| {
            candidate_keys.push(key.clone());
            false
        });
        let mut evict_keys = FxHashSet::default();
        for key in candidate_keys {
            if let Some(tile) = self
                .sprite_atlas
                .get_or_insert_with(key.clone(), &mut || Ok(None))
                .log_err()
                .flatten()
                && reclaimed.contains(&tile.texture_id)
            {
                evict_keys.insert(key);
            }
        }
        if evict_keys.is_empty() {
            return;
        }

        let prior_glyphs_invalidated = self.sprite_atlas.take_glyphs_invalidated();
        self.sprite_atlas
            .remove_where(&mut |key| evict_keys.contains(key));
        self.sprite_atlas.take_glyphs_invalidated();

        if prior_glyphs_invalidated {
            self.glyph_cache.clear();
        }
        self.forget_reclaimed_textures(&reclaimed);
        for other in cx.windows.values_mut().flatten() {
            if !Rc::ptr_eq(&other.sprite_atlas, &self.sprite_atlas) {
                continue;
            }
            if prior_glyphs_invalidated {
                other.glyph_cache.clear();
            }
            other.forget_reclaimed_textures(&reclaimed);
        }
    }

    pub(super) fn schedule_idle_atlas_eviction(&mut self, cx: &App) {
        self.image_atlas_cache.compaction = match self.image_atlas_cache.compaction {
            IdleCompaction::RedrawPending => IdleCompaction::Redrawn,
            IdleCompaction::Redrawn | IdleCompaction::Ready => IdleCompaction::Ready,
        };
        if self.idle_atlas_eviction.is_some()
            || (self.image_atlas_cache.resident_tiles.is_empty()
                && !self.glyph_cache.has_evictable_sprites()
                && !self.text_system.has_trimmable_caches()
                && !cx.has_trimmable_idle_arenas())
        {
            return;
        }

        // finish_frame advances the counter immediately after this call.
        let mut frame = self.image_atlas_cache.frame_counter.wrapping_add(1);
        self.idle_atlas_eviction = Some(self.spawn(cx, async move |cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(2))
                    .await;
                let again = cx.update(|window, cx| {
                    if frame != window.image_atlas_cache.frame_counter {
                        frame = window.image_atlas_cache.frame_counter;
                        return true;
                    }
                    window.idle_atlas_eviction.take();
                    let budget = window.image_atlas_cache.max_inactive_bytes;
                    window.image_atlas_cache.max_inactive_bytes = 0;
                    // The first trim matches the last frame's new images, and the second one frees
                    // any spare storage left when no frame follows.
                    window.sprite_atlas.trim_tile_index();
                    window.finish_image_atlas_frame(cx);
                    window.image_atlas_cache.max_inactive_bytes = budget;
                    window.evict_unused_sprites(SpriteEvictionMode::Idle, cx);
                    match window.image_atlas_cache.compaction {
                        IdleCompaction::Ready => window.reclaim_sparse_packed_pages(cx),
                        IdleCompaction::RedrawPending | IdleCompaction::Redrawn => {}
                    }
                    window.sprite_atlas.trim_tile_index();
                    window.sprite_atlas.release_spare_textures();
                    window.text_system.trim_idle_caches();
                    let another_visible_window_active =
                        cx.windows.values().flatten().any(|other| {
                            other.is_visible()
                                && other.idle_atlas_eviction.is_some()
                                && other.text_system.shares_text_system(&window.text_system)
                        });
                    if !another_visible_window_active {
                        window
                            .text_system
                            .trim_shared_caches(TextCacheTrimMode::Idle);
                    }
                    let any_other_visible_window_active = cx
                        .windows
                        .values()
                        .flatten()
                        .any(|other| other.is_visible() && other.idle_atlas_eviction.is_some());
                    if !any_other_visible_window_active {
                        cx.trim_arenas(ArenaTrimMode::Idle);
                    }
                    false
                });
                if !matches!(again, Ok(true)) {
                    break;
                }
            }
        }));
    }

    pub(super) fn update_hidden_release(&mut self, cx: &App) {
        let shown = self.is_visible();
        let handle = self.handle;
        let mut async_cx = cx.to_async();
        self.hidden_release
            .keep_while(shown, cx.foreground_executor(), async move {
                let _ = handle.update(&mut async_cx, |_, window, cx| {
                    window.release_hidden_resources(cx);
                });
            });
    }

    fn release_hidden_resources(&mut self, cx: &mut App) {
        match self.visibility {
            WindowVisibility::Visible => return,
            WindowVisibility::Hidden => {}
        }
        self.hidden_release = BufferRelease::default();
        self.idle_atlas_eviction = None;

        self.rendered_frame.release_hidden_buffers();
        self.freed_records = FreedRecords::default();
        self.mouse_hit_test = HitTest::default();
        self.scroll_hit_test = None;
        self.hover_readers.clear_hidden();
        self.text_style_stack.clear_and_shrink();
        self.element_id_stack.shrink_if_empty();
        self.element_offset_stack.shrink_to_fit();
        self.content_mask_stack.shrink_to_fit();
        self.rendered_entity_stack.shrink_to_fit();
        self.image_cache_stack.shrink_to_fit();
        self.pending_drag_over_updates.shrink_to_fit();
        self.dirty_views.shrink_to_fit();
        self.dirty_views_retention.reset();
        if let Some(layout_engine) = self.layout_engine.as_mut() {
            layout_engine.clear_layout_cache();
        }
        self.text_system.release_hidden_caches();
        let any_other_visible_window_sharing_text = cx.windows.values().flatten().any(|other| {
            other.is_visible() && other.text_system.shares_text_system(&self.text_system)
        });
        if !any_other_visible_window_sharing_text {
            self.text_system
                .trim_shared_caches(TextCacheTrimMode::Hidden);
        }
        let any_other_visible_window = cx
            .windows
            .values()
            .flatten()
            .any(|other| other.is_visible());
        if !any_other_visible_window {
            cx.trim_arenas(ArenaTrimMode::Hidden);
        }

        let protected_images = shared_atlas_painted_image_params(&self.sprite_atlas, cx);
        self.sprite_atlas.trim_tile_index();
        self.image_atlas_cache
            .clear_all(self.sprite_atlas.as_ref(), &protected_images);
        self.evict_unused_sprites(SpriteEvictionMode::Hidden, cx);
        self.sprite_atlas.trim_tile_index();
        self.sprite_atlas.release_spare_textures();

        self.frame_released.set(true);
        self.refreshing = true;
        self.needs_present.set(false);
        self.scene_animation_interval.set(None);
    }

    pub(crate) fn reap_dropped_images(&mut self) {
        self.image_atlas_cache.reap_dropped_images(
            self.sprite_atlas.as_ref(),
            &self.rendered_frame.painted_images,
            &self.rendered_frame.records,
        );
    }

    #[cfg(test)]
    pub(crate) fn set_max_inactive_image_atlas_bytes(&mut self, max_bytes: usize) {
        self.image_atlas_cache.max_inactive_bytes = max_bytes;
    }

    #[cfg(test)]
    pub(crate) fn has_atlas_key(&self, key: &AtlasKey) -> bool {
        self.sprite_atlas.contains(key)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[expect(missing_docs)]
    pub fn has_image_frame_atlas_entry(&self, image_id: ImageId, frame_index: usize) -> bool {
        let contains = |params: RenderImageParams| self.sprite_atlas.contains(&params.into());
        contains(RenderImageParams {
            image_id,
            frame_index,
        }) || frame_index == 0
            && self
                .image_atlas_cache
                .resident_tiles
                .iter()
                .any(|(key, tile)| {
                    matches!(key, ImageTileKey::Svg(key) if key.image_id == image_id)
                        && contains(tile.params)
                })
    }

    /// Returns whether every frame of an image is present in the sprite atlas, or any frame of
    /// a streamed animation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_image_atlas_entry(&self, data: &RenderImage) -> bool {
        if data.stream().is_some() {
            return self
                .image_atlas_cache
                .resident_tiles
                .iter()
                .any(|(key, tile)| {
                    key.image_id() == data.id && self.sprite_atlas.contains(&tile.params.into())
                });
        }
        let frame_count = data.retained_frame_count();
        frame_count > 0
            && (0..frame_count).all(|frame| self.has_image_frame_atlas_entry(data.id, frame))
    }
}

#[cfg(test)]
mod tests {
    use crate::window::tests::PaintTestView;
    use crate::{
        AppContext as _, AtlasKey, Bounds, ContentMask, Context, Corners, DevicePixels, Entity,
        FontId, GlyphId, Hsla, IntoElement, ParentElement, Pixels, PlatformAtlas as _, Point,
        Render, RenderGlyphParams, RenderImage, RenderSvgParams, ScaledPixels, SharedString,
        Styled, TestAppContext, TextCacheTrimMode, TimedTransformation, Transformation, Window,
        WindowVisibility, canvas, div, img, point, prelude::FluentBuilder as _, px, red, size, svg,
        transparent_black,
    };
    use std::{
        borrow::Cow,
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Arc,
        time::Duration,
    };

    #[gpui::test]
    fn image_crop_skips_empty_source_tile(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 4, 4);
        let (_, mut cx) = cx.add_window_view(|window, _| {
            let params = crate::RenderImageParams {
                image_id: image.id,
                frame_index: 0,
            };
            let tile = window
                .sprite_atlas
                .get_or_insert_with(AtlasKey::from(params), &mut || {
                    Ok(Some((
                        size(DevicePixels(0), DevicePixels(4)),
                        Cow::Borrowed(&[]),
                    )))
                })
                .unwrap()
                .expect("headless atlas should return a tile");
            assert!(tile.bounds.is_empty());
            AtlasTestView {
                image: Some(image),
                frame_index: Rc::new(Cell::new(0)),
                cached_child: None,
            }
        });

        cx.update(|window, cx| {
            window.draw(cx);
            assert!(window.rendered_frame.scene.polychrome_sprites.is_empty());
        });
    }

    #[gpui::test]
    fn test_large_animated_image_evicts_inactive_frames(cx: &mut TestAppContext) {
        let animation = make_test_render_image(3, 16, 16);
        let animation_id = animation.id;
        let active_frame = Rc::new(Cell::new(0usize));

        let (view, ref mut cx) = cx.add_window_view(|window, _| {
            window.set_max_inactive_image_atlas_bytes(2048);
            AtlasTestView {
                image: Some(animation.clone()),
                frame_index: active_frame.clone(),
                cached_child: None,
            }
        });

        cx.update(|window, cx| window.draw(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));

        active_frame.set(1);
        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| window.draw(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));

        active_frame.set(2);
        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| window.draw(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 2)));
    }

    #[gpui::test]
    fn idle_eviction_waits_for_a_quiet_interval_and_keeps_the_last_image(cx: &mut TestAppContext) {
        use crate::*;

        let first = make_test_render_image(1, 16, 16);
        let second = make_test_render_image(1, 16, 16);
        let (view, ref mut cx) = cx.add_window_view(|_, _| AtlasTestView {
            image: Some(first.clone()),
            frame_index: Rc::new(Cell::new(0)),
            cached_child: None,
        });
        let cx: &mut VisualTestContext = cx;
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let interval = std::time::Duration::from_secs(2);
        cx.advance_clock(interval / 2);
        view.update(cx, |view, cx| {
            view.image = Some(second.clone());
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.advance_clock(interval / 2);
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&first)));
        cx.advance_clock(interval);
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&first)));
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&second)));
    }

    #[gpui::test]
    fn an_idle_window_releases_the_textures_of_closed_images(cx: &mut TestAppContext) {
        use crate::*;

        let atlas = Rc::new(ImageUploadAtlas::default());
        let (view, ref mut cx) = cx.add_window_view(|window, _| {
            window.sprite_atlas = atlas.clone();
            AtlasTestView {
                image: None,
                frame_index: Rc::new(Cell::new(0)),
                cached_child: None,
            }
        });
        let cx: &mut VisualTestContext = cx;
        let show = |cx: &mut VisualTestContext, image: Option<&Arc<RenderImage>>| {
            view.update(cx, |view, cx| {
                view.image = image.cloned();
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let idle = std::time::Duration::from_secs(5);

        // The app keeps the closed photo, so only the idle check removes it.
        let kept = make_test_render_image(1, 16, 16);
        show(cx, Some(&kept));
        show(cx, None);
        assert_eq!(atlas.spare_textures.get(), 0);
        cx.advance_clock(idle);
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&kept)));
        assert_eq!(atlas.spare_textures.get(), 0);

        // The idle check is over when the app drops the only photo, so the draw that removes it
        // has to start another one, although no tiles are left after it.
        show(cx, Some(&make_test_render_image(1, 16, 16)));
        cx.advance_clock(idle);
        show(cx, None);
        assert!(cx.update(|window, _| window.image_atlas_cache.resident_tiles.is_empty()));
        assert_eq!(atlas.spare_textures.get(), 1);
        cx.advance_clock(idle);
        assert_eq!(atlas.spare_textures.get(), 0);

        // A playing video keeps the textures of its last pictures.
        for _ in 0..=100 {
            show(cx, Some(&make_test_render_image(1, 16, 16)));
            cx.advance_clock(idle / 50);
        }
        assert_eq!(atlas.spare_textures.get(), 100);
        cx.advance_clock(idle);
        assert_eq!(atlas.spare_textures.get(), 0);
    }

    #[gpui::test]
    fn test_small_animated_image_retains_frames_within_budget(cx: &mut TestAppContext) {
        let animation = make_test_render_image(3, 4, 4);
        let animation_id = animation.id;
        let active_frame = Rc::new(Cell::new(0usize));

        let (view, ref mut cx) = cx.add_window_view(|window, _| {
            window.set_max_inactive_image_atlas_bytes(4096);
            AtlasTestView {
                image: Some(animation.clone()),
                frame_index: active_frame.clone(),
                cached_child: None,
            }
        });

        for frame_index in 0..3 {
            active_frame.set(frame_index);
            view.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| window.draw(cx));
        }

        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 1)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(animation_id, 2)));
        assert_eq!(Arc::weak_count(&animation), 1);
        cx.update(|window, _| window.drop_image(animation.clone()).unwrap());
        assert_eq!(Arc::weak_count(&animation), 1);
        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(Arc::weak_count(&animation), 0);
    }

    #[gpui::test]
    fn test_inactive_static_images_evict_lru_above_budget(cx: &mut TestAppContext) {
        let image_a = make_test_render_image(1, 16, 16);
        let image_b = make_test_render_image(1, 16, 16);
        let image_c = make_test_render_image(1, 16, 16);
        let frame_index = Rc::new(Cell::new(0usize));

        let (view, ref mut cx) = cx.add_window_view(|window, _| {
            window.set_max_inactive_image_atlas_bytes(1024);
            AtlasTestView {
                image: Some(image_a.clone()),
                frame_index: frame_index.clone(),
                cached_child: None,
            }
        });

        cx.update(|window, cx| window.draw(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_a.id, 0)));

        view.update(cx, |view, cx| {
            view.image = Some(image_b.clone());
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_a.id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_b.id, 0)));

        view.update(cx, |view, cx| {
            view.image = Some(image_c.clone());
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(image_a.id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_b.id, 0)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_c.id, 0)));
        assert_eq!(Arc::weak_count(&image_a), 0);

        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let id = image_c.id;
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(id, 0)));
        drop(image_c);
        cx.update(|_, _| {});
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(id, 0)));
    }

    #[gpui::test]
    fn test_fully_clipped_images_skip_atlas_and_paint_recording(cx: &mut TestAppContext) {
        let (_, mut cx) = cx.add_window_view(|_, _| {
            PaintTestView(Rc::new(|window| {
                let mask = ContentMask {
                    bounds: Bounds::new(point(px(0.), px(0.)), size(px(16.), px(16.))),
                };
                window.with_content_mask(Some(mask), |window| {
                    for (left, visible) in [(12., true), (16., false), (20., false)] {
                        let image = make_test_render_image(1, 8, 8);
                        let image_id = image.id;
                        let bounds = Bounds::new(point(px(left), px(0.)), size(px(8.), px(8.)));
                        let mut painted_buf = Vec::new();
                        window
                            .rendered_frame
                            .records
                            .collect_painted_images(&mut painted_buf);
                        let painted_images = painted_buf.len();
                        let sprites = window.rendered_frame.scene.polychrome_sprites.len();

                        window
                            .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                            .unwrap();

                        window
                            .rendered_frame
                            .records
                            .collect_painted_images(&mut painted_buf);
                        assert_eq!(
                            window.has_image_frame_atlas_entry(image_id, 0),
                            visible,
                            "atlas entry at x={left}"
                        );
                        assert_eq!(
                            painted_buf.len() - painted_images,
                            usize::from(visible),
                            "paint record at x={left}"
                        );
                        assert_eq!(
                            window.rendered_frame.scene.polychrome_sprites.len() - sprites,
                            usize::from(visible),
                            "sprite at x={left}"
                        );
                    }
                });
            }))
        });

        cx.update(|window, cx| window.draw(cx));
    }

    #[gpui::test]
    fn images_and_svgs_without_opacity_are_not_rasterized(cx: &mut TestAppContext) {
        const ICON: &[u8] =
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="4" height="8"/></svg>"#;

        struct Fading {
            opacity: f32,
            icon_color: Hsla,
            image: Arc<RenderImage>,
        }

        impl Render for Fading {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let spin = TimedTransformation::rotation(
                    Duration::from_secs(1),
                    Transformation::default(),
                );
                div()
                    .opacity(self.opacity)
                    .child(img(self.image.clone()).size(px(8.)))
                    .child(
                        svg()
                            .data(ICON)
                            .size(px(8.))
                            .text_color(self.icon_color)
                            .with_timed_transformation(spin),
                    )
            }
        }

        let image = make_test_render_image(1, 8, 8);
        let handle = cx.add_window(|_, _| Fading {
            opacity: 0.,
            icon_color: red(),
            image: image.clone(),
        });
        for (opacity, icon_color, images, icons) in [
            (0., red(), 0, 0),
            (0.5, transparent_black(), 1, 0),
            (0.5, red().opacity(0.5), 1, 1),
        ] {
            handle
                .update(cx, |view, _, cx| {
                    view.opacity = opacity;
                    view.icon_color = icon_color;
                    cx.notify();
                })
                .unwrap();
            cx.update_window(handle.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                let scene = &window.rendered_frame.scene;
                assert_eq!(scene.polychrome_sprites.len(), images);
                assert_eq!(scene.monochrome_sprites.len(), icons);
                assert_eq!(scene.animation_frame_interval().is_some(), icons > 0);
                assert_eq!(window.has_image_frame_atlas_entry(image.id, 0), images > 0);
                let mut masks = 0;
                window.sprite_atlas.remove_where(&mut |key| {
                    masks += usize::from(matches!(key, AtlasKey::Svg(_)));
                    false
                });
                assert_eq!(masks, icons);
            })
            .unwrap();
        }
        cx.update_window(handle.into(), |_, window, _| {
            let scene = &window.rendered_frame.scene;
            assert_eq!(scene.polychrome_sprites[0].opacity, 0.5);
            assert_eq!(scene.monochrome_sprites[0].color.a, 0.25);
        })
        .unwrap();
    }

    #[gpui::test]
    fn test_dropping_last_render_image_arc_reaps_atlas_entry(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let image_id = image.id;
        let frame_index = Rc::new(Cell::new(0usize));

        let (view, ref mut cx) = cx.add_window_view(|_, _| AtlasTestView {
            image: Some(image.clone()),
            frame_index: frame_index.clone(),
            cached_child: None,
        });

        cx.update(|window, cx| window.draw(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        drop(image);
        cx.update(|_, _| {});
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));
    }

    #[gpui::test]
    fn test_drop_image_survives_repaint_until_inactive(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let (view, ref mut cx) = cx.add_window_view(|_, _| AtlasTestView {
            image: Some(image.clone()),
            frame_index: Default::default(),
            cached_child: None,
        });

        cx.update(|window, cx| {
            window.draw(cx);
            window.drop_image(image.clone()).unwrap();
            assert!(window.has_image_atlas_entry(&image));

            window.refresh();
            window.draw(cx);
            assert!(window.has_image_atlas_entry(&image));
        });

        view.update(cx, |view, cx| {
            view.image = None;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx);
            assert!(!window.has_image_atlas_entry(&image));
        });
        assert_eq!(Arc::weak_count(&image), 0);
    }

    #[gpui::test]
    fn test_app_drop_image_with_none_reaches_current_window_and_respects_cached_paint(
        cx: &mut TestAppContext,
    ) {
        let image = make_test_render_image(1, 8, 8);
        let image_id = image.id;
        let frame_index = Rc::new(Cell::new(0usize));
        let child_render_count = Rc::new(Cell::new(0usize));

        let (view, ref mut cx) = cx.add_window_view(|_, cx| {
            let cached_child = cx.new(|_| CachedImageChild {
                image: Some(image.clone()),
                render_count: child_render_count.clone(),
            });
            AtlasTestView {
                image: None,
                frame_index: frame_index.clone(),
                cached_child: Some(cached_child),
            }
        });

        cx.update(|window, cx| window.draw(cx));
        assert_eq!(child_render_count.get(), 1);
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        cx.update(|_, cx| cx.drop_image(image.clone(), None));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(child_render_count.get(), 1);
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        view.update(cx, |view, cx| {
            view.cached_child = None;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx));
        assert!(!cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));
        drop(image);
    }

    #[gpui::test]
    fn test_scale_factor_change_evicts_stale_glyphs_and_svgs(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let image_id = image.id;
        let frame_index = Rc::new(Cell::new(0usize));

        let (_view, mut cx) = cx.add_window_view(|_, _| AtlasTestView {
            image: Some(image.clone()),
            frame_index: frame_index.clone(),
            cached_child: None,
        });

        let initial_scale = cx.update(|window, _| window.scale_factor());
        let stale_glyph = AtlasKey::Glyph(RenderGlyphParams {
            font_id: FontId(0),
            glyph_id: GlyphId(1),
            font_size: px(14.),
            subpixel_variant: Point::default(),
            scale_factor: initial_scale,
            is_emoji: false,
            subpixel_rendering: false,
            dilation: 0,
        });
        let stale_svg = AtlasKey::Svg(RenderSvgParams {
            path: SharedString::from("icons/test.svg"),
            size: size(DevicePixels(32), DevicePixels(32)),
        });

        cx.update(|window, cx| {
            window
                .sprite_atlas
                .get_or_insert_with(stale_glyph.clone(), &mut || {
                    Ok(Some((
                        size(DevicePixels(8), DevicePixels(8)),
                        Cow::Owned(vec![255; 64]),
                    )))
                })
                .unwrap();
            window
                .sprite_atlas
                .get_or_insert_with(stale_svg.clone(), &mut || {
                    Ok(Some((
                        size(DevicePixels(32), DevicePixels(32)),
                        Cow::Owned(vec![255; 32 * 32]),
                    )))
                })
                .unwrap();
            window.draw(cx);
        });

        assert!(cx.update(|window, _| window.has_atlas_key(&stale_glyph)));
        assert!(cx.update(|window, _| window.has_atlas_key(&stale_svg)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));

        cx.update(|window, cx| {
            window.set_scale_factor(initial_scale + 1.0);
            window.draw(cx);
        });

        assert!(!cx.update(|window, _| window.has_atlas_key(&stale_glyph)));
        assert!(!cx.update(|window, _| window.has_atlas_key(&stale_svg)));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(image_id, 0)));
    }

    /// Paints an icon and a glyph at the size in `extent`, in black, and a cached child in white.
    struct SizedSprites {
        extent: Rc<Cell<f32>>,
        child: Option<Entity<SizedSprites>>,
    }

    impl Render for SizedSprites {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let extent = self.extent.get();
            let color = if self.child.is_some() {
                crate::black()
            } else {
                crate::white()
            };
            let sprites = canvas(
                |_, _, _| {},
                move |_, _, window, cx| {
                    let icon = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><path d="M0 0h8v8H0z"/></svg>"#;
                    window
                        .paint_svg(
                            Bounds::new(Point::default(), size(px(extent), px(extent))),
                            "icon.svg".into(),
                            Some(icon),
                            crate::TransformationMatrix::unit(),
                            color,
                            cx,
                        )
                        .unwrap();
                    let origin = point(px(20.), px(20.));
                    window
                        .paint_glyph(origin, FontId(1), GlyphId(1), px(extent), color)
                        .unwrap();
                },
            )
            .size_full();
            let style = crate::StyleRefinement::default().absolute().size_full();
            div()
                .size_full()
                .child(sprites)
                .children(self.child.clone().map(|child| child.cached(style)))
        }
    }

    #[gpui::test]
    fn root_sprites_survive_atlas_eviction(cx: &mut TestAppContext) {
        use crate::TextRenderingMode::{Grayscale, Subpixel};

        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let window = cx.add_window(|_, _| {
            PaintTestView(Rc::new(|window| {
                window
                    .paint_glyph(
                        point(px(4.), px(12.)),
                        FontId(1),
                        GlyphId(1),
                        px(12.),
                        crate::black(),
                    )
                    .unwrap();
                window
                    .paint_emoji(point(px(32.), px(12.)), FontId(1), GlyphId(2), px(12.))
                    .unwrap();
            }))
        });
        cx.platform()
            .expect_window(window.into())
            .simulate_subpixel_rendering_support(true);
        cx.update_window(window.into(), |_, window, cx| {
            for mode in [Grayscale, Subpixel] {
                cx.set_text_rendering_mode(mode);
                window.glyph_cache.added_tile_bytes = super::MIN_SPRITE_EVICTION_BYTES + 1;
                window.draw(cx).clear(cx);
                let scene = &window.rendered_frame.scene;
                let glyph = if mode == Subpixel {
                    scene.subpixel_sprites[0].tile
                } else {
                    scene.monochrome_sprites[0].tile
                };
                for tile in [glyph, scene.polychrome_sprites[0].tile] {
                    assert!(window.sprite_atlas.texture_bytes(tile.texture_id) > 0);
                }
            }
        })
        .unwrap();
        cx.quit();
    }

    #[gpui::test]
    fn sprites_of_past_sizes_leave_the_atlas(cx: &mut TestAppContext) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let extent = Rc::new(Cell::new(0.));
        let (view, mut cx) = test_cx.add_window_view(|_, cx| SizedSprites {
            extent: extent.clone(),
            child: Some(cx.new(|_| SizedSprites {
                extent: Rc::new(Cell::new(16.)),
                child: None,
            })),
        });
        let cx = &mut cx;

        let mut child_tiles = None;
        let mut most_sprites = 0;
        for frame in 0..60 {
            // Every fourth frame returns to the first size, whose sprites may be gone by then.
            let step = if frame % 4 == 3 { 0 } else { frame };
            extent.set(200. + step as f32);
            view.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let mut keys = Vec::new();
                window.sprite_atlas.remove_where(&mut |key| {
                    keys.push(key.clone());
                    false
                });
                most_sprites = most_sprites.max(keys.len());
                let tiles: Vec<_> = keys
                    .into_iter()
                    .filter_map(|key| {
                        window
                            .sprite_atlas
                            .get_or_insert_with(key, &mut || Ok(None))
                            .unwrap()
                    })
                    .collect();
                let painted = &window.rendered_frame.scene.monochrome_sprites;
                assert_eq!(painted.len(), 4);
                assert!(painted.iter().all(|sprite| tiles.contains(&sprite.tile)));
                let child: Vec<_> = painted
                    .iter()
                    .filter(|sprite| sprite.color == crate::white())
                    .map(|sprite| sprite.tile)
                    .collect();
                assert_eq!(child.len(), 2);
                assert_eq!(*child_tiles.get_or_insert(child.clone()), child);
            });
        }
        assert!(
            most_sprites < 60,
            "{most_sprites} sprites stayed in the atlas"
        );
        test_cx.quit();
    }

    #[gpui::test]
    fn sprites_of_past_sizes_take_less_than_4_mib(cx: &mut TestAppContext) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let extent = Rc::new(Cell::new(0.));
        let (view, mut cx) = test_cx.add_window_view(|_, _| SizedSprites {
            extent: extent.clone(),
            child: None,
        });
        let cx = &mut cx;

        let mut added_bytes = 0;
        let mut most_bytes = 0;
        let mut seen = std::collections::HashSet::new();
        for frame in 0..60 {
            extent.set(200. + frame as f32);
            view.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let mut keys = Vec::new();
                window.sprite_atlas.remove_where(&mut |key| {
                    keys.push(key.clone());
                    false
                });
                let mut bytes = 0;
                for key in keys {
                    let tile = window
                        .sprite_atlas
                        .get_or_insert_with(key.clone(), &mut || Ok(None))
                        .unwrap()
                        .unwrap();
                    let size = tile.bounds.size;
                    let tile_bytes = size.width.0 as usize * size.height.0 as usize;
                    bytes += tile_bytes;
                    if seen.insert(key) {
                        added_bytes += tile_bytes;
                    }
                }
                most_bytes = most_bytes.max(bytes);
            });
        }
        // Past sizes leave once 2 MiB are added, so they and the shown ones stay under 4 MiB.
        let limit = 4 * 1024 * 1024;
        assert!(added_bytes > 2 * limit, "{added_bytes} bytes were added");
        assert!(most_bytes < limit, "{most_bytes} bytes stayed in the atlas");
        test_cx.quit();
    }

    #[gpui::test]
    fn evicting_unused_sprites_keeps_uncached_root_sprites(cx: &mut TestAppContext) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let (view, mut cx) = test_cx.add_window_view(|_, _| SizedSprites {
            extent: Rc::new(Cell::new(16.)),
            child: None,
        });
        let cx = &mut cx;
        view.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(window.rendered_frame.scene.monochrome_sprites.len(), 2);
            assert_eq!(window.glyph_cache.entries.len(), 1);

            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites(super::SpriteEvictionMode::OnBudgetExceeded, cx);
            assert_eq!(window.glyph_cache.entries.len(), 1);

            let mut keys = Vec::new();
            window.sprite_atlas.remove_where(&mut |key| {
                keys.push(key.clone());
                false
            });
            let live_tiles: Vec<_> = keys
                .into_iter()
                .filter_map(|key| {
                    window
                        .sprite_atlas
                        .get_or_insert_with(key, &mut || Ok(None))
                        .unwrap()
                })
                .collect();
            for sprite in &window.rendered_frame.scene.monochrome_sprites {
                assert!(live_tiles.contains(&sprite.tile));
            }
        });
        test_cx.quit();
    }

    #[gpui::test]
    fn evicting_unused_sprites_shrinks_oversized_glyph_cache(cx: &mut TestAppContext) {
        struct Empty;
        impl Render for Empty {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let (view, mut cx) = test_cx.add_window_view(|_, _| SizedSprites {
            extent: Rc::new(Cell::new(16.)),
            child: None,
        });
        let cx = &mut cx;
        view.update(cx, |_, cx| cx.notify());

        let fill_stale = |window: &mut Window| {
            let stale = super::super::CachedGlyph {
                raster_bounds: Bounds::default(),
                tile: None,
            };
            for index in 0..4_096u32 {
                window.glyph_cache.entries.insert(
                    RenderGlyphParams {
                        font_id: FontId(1),
                        glyph_id: GlyphId(100 + index),
                        font_size: px(16.),
                        subpixel_variant: Point::default(),
                        scale_factor: 1.0,
                        is_emoji: false,
                        subpixel_rendering: false,
                        dilation: 0,
                    }
                    .key(),
                    stale,
                );
            }
            window.glyph_cache.entries.capacity()
        };

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(window.glyph_cache.entries.len(), 1);

            let peak_capacity = fill_stale(window);
            assert!(peak_capacity >= 4_096);
            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites(super::SpriteEvictionMode::OnBudgetExceeded, cx);
            assert_eq!(window.glyph_cache.entries.len(), 1);
            assert!(
                window.glyph_cache.entries.capacity() < peak_capacity / 4,
                "expected capacity < {}, got {}",
                peak_capacity / 4,
                window.glyph_cache.entries.capacity()
            );

            window.replace_root(cx, |_, _| Empty);
            window.draw(cx).clear(cx);
            let peak_capacity = fill_stale(window);
            assert!(peak_capacity >= 4_096);
            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites(super::SpriteEvictionMode::OnBudgetExceeded, cx);
            assert!(window.glyph_cache.entries.is_empty());
            assert_eq!(window.glyph_cache.entries.capacity(), 0);
        });
        test_cx.quit();
    }

    fn test_svg_image(cx: &TestAppContext) -> Arc<RenderImage> {
        cx.read(crate::App::svg_renderer)
            .render_single_frame(
                br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>"#,
                1.0,
            )
            .unwrap()
    }

    struct CroppedSvg {
        image: Arc<RenderImage>,
        clip: Bounds<Pixels>,
        full: Bounds<Pixels>,
    }

    impl Render for CroppedSvg {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let Self { image, clip, full } = self;
            let (image, clip, full) = (image.clone(), *clip, *full);
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    window
                        .paint_image(clip, full, Corners::default(), image, 0, false)
                        .unwrap();
                },
            )
            .size_full()
        }
    }

    #[gpui::test]
    fn exact_svg_crop_stays_inside_the_fractional_image_edge(cx: &mut TestAppContext) {
        let image = test_svg_image(cx);
        let mut window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.25);
        let full = Bounds::new(Point::default(), size(px(10.8), px(8.)));
        let view = window.update(|window, cx| {
            window.replace_root(cx, |_, _| CroppedSvg {
                image,
                clip: full,
                full,
            })
        });
        window.run_frame();
        window.update(|window, cx| {
            let tile = window.rendered_frame.scene.polychrome_sprites[0].tile;
            assert_eq!(tile.bounds.size, size(DevicePixels(13), DevicePixels(10)));
            view.update(cx, |view, _| {
                view.clip = Bounds::new(point(px(2.1), px(0.)), size(px(20.), px(8.)));
            });
            window.draw(cx);
            let crop = window.rendered_frame.scene.polychrome_sprites[0];
            assert_eq!(crop.tile.bounds.bottom_right(), tile.bounds.bottom_right());
            assert_eq!(
                crop.bounds.origin,
                point(ScaledPixels(3.), ScaledPixels(0.))
            );
            assert_eq!(
                crop.tile.bounds.size,
                size(DevicePixels(10), DevicePixels(10))
            );
            assert_eq!(
                crop.bounds.size.map(DevicePixels::from),
                crop.tile.bounds.size
            );
        });
    }

    #[gpui::test]
    fn capped_svg_crops_include_the_last_texel(cx: &mut TestAppContext) {
        let image = cx.read(crate::App::svg_renderer).render_single_frame(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect x="65" width="35" height="100"/></svg>"#,
            1.,
        ).unwrap();
        let mut window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.);
        let full = Bounds::new(point(px(-1.), px(-9999.)), size(px(2.), px(10000.)));
        let atlas = Rc::new(ImageUploadAtlas::default());
        let view = window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| CroppedSvg {
                image,
                clip: full,
                full,
            })
        });
        window.run_frame();
        window.update(|window, cx| {
            let tile = window.rendered_frame.scene.polychrome_sprites[0].tile;
            assert_eq!(tile.bounds.size, size(DevicePixels(1), DevicePixels(8192)));
            assert!(atlas.uploads.borrow().contains(&(tile.bounds.size, true)));
            view.update(cx, |view, _| {
                view.clip = Bounds::new(Point::default(), size(px(1.), px(1.)));
            });
            window.draw(cx);
            let crop = window.rendered_frame.scene.polychrome_sprites[0].tile;
            assert_eq!(crop.bounds.size, size(DevicePixels(1), DevicePixels(1)));
            assert_eq!(crop.bounds.bottom_right(), tile.bounds.bottom_right());
        });
    }

    #[gpui::test]
    fn equivalent_capped_svg_sizes_reuse_the_raster(cx: &mut TestAppContext) {
        let image = test_svg_image(cx);
        for ((w, h), (w2, h2), (width, height)) in [
            ((5120, 5120), (6144, 6144), (4096, 4096)),
            ((1, 10000), (1, 12000), (1, 8192)),
        ] {
            let mut window = cx.add_empty_window();
            window.simulate_scale_factor_change(1.);
            let full = Bounds::new(Point::default(), size(px(w as f32), px(h as f32)));
            let view = window.update(|window, cx| {
                window.replace_root(cx, |_, _| CroppedSvg {
                    image: image.clone(),
                    clip: full,
                    full,
                })
            });
            window.run_frame();
            window.update(|window, cx| {
                let tile = window.rendered_frame.scene.polychrome_sprites[0].tile;
                assert_eq!(
                    tile.bounds.size,
                    size(DevicePixels(width), DevicePixels(height))
                );
                view.update(cx, |view, _| {
                    view.full.size = size(px(w2 as f32), px(h2 as f32));
                    view.clip = view.full;
                });
                window.draw(cx);
                let sprite = window.rendered_frame.scene.polychrome_sprites[0];
                assert_eq!(
                    sprite.bounds.size.map(DevicePixels::from),
                    size(DevicePixels(w2), DevicePixels(h2))
                );
                assert_eq!(sprite.tile, tile);
            });
        }
    }

    /// Opens a window that shows nothing until [`draw_resized`] gives its image a size.
    fn open_resizable(
        image: &Arc<RenderImage>,
        atlas: &Rc<ImageUploadAtlas>,
        cx: &mut TestAppContext,
    ) -> (Entity<CroppedSvg>, crate::VisualTestContext) {
        let window = cx.add_window(|window, _| {
            window.sprite_atlas = atlas.clone();
            CroppedSvg {
                image: image.clone(),
                clip: Bounds::default(),
                full: Bounds::default(),
            }
        });
        let view = window.root(cx).unwrap();
        let cx = crate::VisualTestContext::from_window(window.into(), cx);
        (view, cx)
    }

    /// Draws the image at a size in device pixels and returns the size of its raster.
    fn draw_resized(
        view: &Entity<CroppedSvg>,
        (width, height): (i32, i32),
        cx: &mut crate::VisualTestContext,
    ) -> (i32, i32) {
        cx.update(|window, cx| {
            let pixels = |side: i32| px(side as f32 / window.scale_factor());
            let full = Bounds::new(Point::default(), size(pixels(width), pixels(height)));
            view.update(cx, |view, cx| {
                view.full = full;
                view.clip = full;
                cx.notify();
            });
            window.draw(cx).clear(cx);
            let sprite = window.rendered_frame.scene.polychrome_sprites[0];
            assert_eq!(
                sprite.bounds.size.map(DevicePixels::from),
                size(DevicePixels(width), DevicePixels(height))
            );
            let raster = sprite.tile.bounds.size;
            (raster.width.0, raster.height.0)
        })
    }

    /// Finishes the rasters in progress and draws the views that wait for them.
    fn finish_rasters(cx: &mut crate::VisualTestContext) {
        for _ in 0..4 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                if window.invalidator.is_dirty() {
                    window.draw(cx).clear(cx);
                }
            });
        }
    }

    fn uploaded_widths(atlas: &ImageUploadAtlas) -> Vec<i32> {
        let uploads = atlas.uploads.borrow();
        uploads.iter().map(|(size, _)| size.width.0).collect()
    }

    #[gpui::test]
    fn resized_svg_image_is_rasterized_in_the_background(cx: &mut TestAppContext) {
        let atlas = Rc::new(ImageUploadAtlas::default());
        let (view, mut cx) = open_resizable(&test_svg_image(cx), &atlas, cx);
        for side in [400, 410, 420, 430] {
            assert_eq!(draw_resized(&view, (side, side), &mut cx), (400, 400));
        }
        assert_eq!(uploaded_widths(&atlas), [400]);

        // Both rasters draw the view again. The second frame asks for the current size.
        finish_rasters(&mut cx);
        assert_eq!(uploaded_widths(&atlas), [400, 410, 430]);
        cx.update(|window, _| {
            let sprite = window.rendered_frame.scene.polychrome_sprites[0];
            assert_eq!(sprite.tile.bounds.size.width, DevicePixels(430));
        });
        assert_eq!(draw_resized(&view, (425, 425), &mut cx), (430, 430));
        assert_eq!(draw_resized(&view, (404, 404), &mut cx), (400, 400));
    }

    #[gpui::test]
    fn svg_image_is_rasterized_at_once_without_a_similar_raster(cx: &mut TestAppContext) {
        // Small rasters are fast. Others are too blurry when a side is stretched by more than 2.
        let growing = [(200, 200), (256, 256), (513, 512), (1026, 1025)];
        let shrinking = [(700, 700), (349, 700), (349, 349)];
        for sizes in [growing.as_slice(), &shrinking] {
            let atlas = Rc::new(ImageUploadAtlas::default());
            let (view, mut window) = open_resizable(&test_svg_image(cx), &atlas, cx);
            for size in sizes {
                assert_eq!(draw_resized(&view, *size, &mut window), *size);
            }
            let other = test_svg_image(cx);
            view.update(&mut window, |view, _| view.image = other);
            assert_eq!(draw_resized(&view, (400, 400), &mut window), (400, 400));
        }
    }

    #[gpui::test]
    fn background_raster_of_svg_image_is_uploaded_once_if_needed(cx: &mut TestAppContext) {
        #[derive(Debug, PartialEq)]
        enum Meanwhile {
            AtlasCleared,
            ImageDropped,
            UploadFails,
        }
        for (meanwhile, expected) in [
            (Meanwhile::AtlasCleared, [400, 410].as_slice()),
            (Meanwhile::ImageDropped, &[400]),
            (Meanwhile::UploadFails, &[400, 410]),
        ] {
            let image = test_svg_image(cx);
            let atlas = Rc::new(ImageUploadAtlas::default());
            let (view, mut cx) = open_resizable(&image, &atlas, cx);
            assert_eq!(draw_resized(&view, (400, 400), &mut cx), (400, 400));
            assert_eq!(draw_resized(&view, (410, 410), &mut cx), (400, 400));
            match meanwhile {
                Meanwhile::AtlasCleared => {
                    // Without a raster to stretch, the next frame doesn't wait for the other one.
                    atlas.remove_where(&mut |_| true);
                    assert_eq!(draw_resized(&view, (410, 410), &mut cx), (410, 410));
                }
                Meanwhile::ImageDropped => {
                    cx.update(|window, _| window.drop_image(image).unwrap());
                }
                Meanwhile::UploadFails => atlas.reject_next.set(true),
            }
            finish_rasters(&mut cx);
            assert_eq!(uploaded_widths(&atlas), expected, "{meanwhile:?}");
        }
    }

    #[gpui::test]
    fn failed_raster_of_svg_image_does_not_hold_up_another_size(cx: &mut TestAppContext) {
        struct Copies {
            image: Arc<RenderImage>,
            sides: Vec<i32>,
        }

        impl Render for Copies {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let (image, sides) = (self.image.clone(), self.sides.clone());
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        for side in &sides {
                            let side = px(*side as f32 / window.scale_factor());
                            let bounds = Bounds::new(Point::default(), size(side, side));
                            let image = image.clone();
                            window
                                .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                                .unwrap();
                        }
                    },
                )
                .size_full()
            }
        }

        // The upload of the raster for 410 fails, once when no view shows that size any more and
        // once when a view shows it beside another one.
        for (sides, uploads) in [
            (vec![430], [400, 410, 430].as_slice()),
            (vec![430, 410], &[400, 410, 430, 410]),
        ] {
            let atlas = Rc::new(ImageUploadAtlas::default());
            let image = test_svg_image(cx);
            let window = cx.add_window(|window, _| {
                window.sprite_atlas = atlas.clone();
                Copies {
                    image,
                    sides: Vec::new(),
                }
            });
            let mut cx = crate::VisualTestContext::from_window(window.into(), cx);
            for sides in [vec![400], vec![410], sides.clone()] {
                window
                    .update(&mut cx, |view, window, cx| {
                        view.sides = sides;
                        window.refresh();
                        cx.notify();
                    })
                    .unwrap();
                cx.update(|window, cx| window.draw(cx).clear(cx));
            }
            atlas.reject_next.set(true);
            finish_rasters(&mut cx);
            assert_eq!(uploaded_widths(&atlas), uploads);
            cx.update(|window, _| {
                let sprites = &window.rendered_frame.scene.polychrome_sprites;
                let drawn: Vec<_> = sprites
                    .iter()
                    .map(|sprite| (sprite.bounds.size.width.0, sprite.tile.bounds.size.width.0))
                    .collect();
                let exact: Vec<_> = sides.iter().map(|side| (*side as f32, *side)).collect();
                assert_eq!(drawn, exact);
            });
        }
    }

    #[gpui::test]
    fn svg_image_respects_atlas_limit(cx: &mut TestAppContext) {
        let image = test_svg_image(cx);
        let mut window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.);
        let atlas = Rc::new(ImageUploadAtlas {
            limit: Some(DevicePixels(32)),
            ..Default::default()
        });
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            let full = Bounds::new(Point::default(), size(px(80.), px(40.)));
            let view = window.replace_root(cx, |_, _| CroppedSvg {
                image: image.clone(),
                clip: full,
                full,
            });
            for width in [80., 80., 100.] {
                view.update(cx, |view, _| {
                    view.full.size = size(px(width), px(width / 2.));
                    view.clip = view.full;
                });
                window.draw(cx);
                let sprite = window.rendered_frame.scene.polychrome_sprites[0];
                assert_eq!(
                    sprite.tile.bounds.size,
                    size(DevicePixels(32), DevicePixels(16))
                );
                assert_eq!(
                    sprite.bounds.size,
                    size(ScaledPixels(width), ScaledPixels(width / 2.))
                );
            }
            assert_eq!(atlas.uploads.borrow().len(), 1);
            atlas.remove_where(&mut |_| true);
            atlas.reject_next.set(true);
            window.draw(cx);
            assert_eq!(
                window.rendered_frame.scene.polychrome_sprites[0]
                    .tile
                    .bounds
                    .size,
                size(DevicePixels(16), DevicePixels(16))
            );
            window.draw(cx);
            assert_eq!(
                window.rendered_frame.scene.polychrome_sprites[0]
                    .tile
                    .bounds
                    .size,
                size(DevicePixels(32), DevicePixels(16))
            );
            assert_eq!(Arc::weak_count(&image), 1);
            window.drop_image(image.clone()).unwrap();
            assert_eq!(Arc::weak_count(&image), 1);
            view.update(cx, |view, _| view.clip = Bounds::default());
            window.draw(cx).clear(cx);
            assert_eq!(Arc::weak_count(&image), 0);
        });
    }

    #[gpui::test]
    fn svg_with_empty_bounds_paints_nothing(cx: &mut TestAppContext) {
        struct Collapsed;
        impl Render for Collapsed {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                canvas(
                    |_, _, _| (),
                    |_, _, window, cx| {
                        for size in [size(px(0.), px(16.)), size(px(16.), px(0.))] {
                            window
                                .paint_svg(
                                    Bounds::new(point(px(0.), px(0.)), size),
                                    "collapsed".into(),
                                    Some(br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#),
                                    crate::TransformationMatrix::unit(),
                                    crate::white(),
                                    cx,
                                )
                                .unwrap();
                        }
                    },
                )
                .size_full()
            }
        }
        let window = &mut cx.add_empty_window();
        window.update(|window, cx| {
            window.replace_root(cx, |_, _| Collapsed);
            window.draw(cx).clear(cx);
            assert!(window.rendered_frame.scene.monochrome_sprites.is_empty());
        });
    }

    #[gpui::test]
    fn monochrome_svg_respects_atlas_limit(cx: &mut TestAppContext) {
        struct Portrait;
        impl Render for Portrait {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                canvas(
                    |_, _, _| (),
                    |_, _, window, cx| {
                        window.paint_svg(
                            Bounds::new(point(px(0.), px(20.)), size(px(30.), px(30.))),
                            "portrait".into(),
                            Some(br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="3"/>"#),
                            crate::TransformationMatrix::unit(),
                            crate::white(),
                            cx,
                        ).unwrap();
                    },
                ).size_full()
            }
        }
        let mut window = cx.add_empty_window();
        window.simulate_scale_factor_change(1.);
        let atlas = Rc::new(ImageUploadAtlas {
            limit: Some(DevicePixels(64)),
            ..Default::default()
        });
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| Portrait);
            for _ in 0..2 {
                window.draw(cx);
                let sprite = &window.rendered_frame.scene.monochrome_sprites[0];
                assert_eq!(
                    sprite.tile.bounds.size,
                    size(DevicePixels(21), DevicePixels(64))
                );
                assert_eq!(
                    sprite.bounds.size,
                    size(ScaledPixels(30.), ScaledPixels(90.))
                );
                assert_eq!(sprite.bounds.origin.y, ScaledPixels(-10.));
            }
            assert_eq!(atlas.uploads.borrow().len(), 1);
            atlas.remove_where(&mut |_| true);
            window.draw(cx);
            assert_eq!(atlas.uploads.borrow().len(), 2);
        });
    }

    #[test]
    fn shrinking_single_pixel_samples_preserves_visible_color_only() {
        let visible = [9, 80, 17, 1];
        let clear = [45, 32, 90, 0];
        let pixels = [visible, clear, visible, clear];
        let (_, result) = super::shrink_to_fit(
            size(DevicePixels(4), DevicePixels(1)),
            pixels.as_flattened(),
            false,
            DevicePixels(3),
        );
        assert_eq!(result.as_ref(), [visible, [0; 4], visible].as_flattened());
    }

    #[gpui::test]
    fn image_larger_than_the_atlas_limit_is_shrunk_to_fit(cx: &mut TestAppContext) {
        let (red, clear_blue, green) = ([0, 0, 255, 255], [255, 0, 0, 0], [0, 255, 0, 255]);
        let pixels = [
            [red, clear_blue, green, green],
            [clear_blue, red, green, green],
        ];
        let frame = crate::ImageFrame::from_bgra(
            4,
            2,
            pixels.as_flattened().as_flattened().to_vec(),
            std::time::Duration::ZERO,
        )
        .unwrap();
        let image = Arc::new(RenderImage::from_frames([frame]));
        let atlas = Rc::new(ImageUploadAtlas {
            limit: Some(DevicePixels(2)),
            ..Default::default()
        });
        let window = &mut cx.add_empty_window();
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| AtlasTestView {
                image: Some(image),
                frame_index: Rc::new(Cell::new(0)),
                cached_child: None,
            });
            window.draw(cx).clear(cx);

            let sprites = &window.rendered_frame.scene.polychrome_sprites;
            assert_eq!(sprites.len(), 1);
            assert_eq!(
                sprites[0].tile.bounds.size,
                size(DevicePixels(2), DevicePixels(1))
            );
            // Transparent pixels lower the alpha, but don't tint the color.
            assert_eq!(
                *atlas.last_pixels.borrow(),
                [0, 0, 128, 128, 0, 255, 0, 255]
            );
        });
    }

    #[gpui::test]
    fn premultiplied_images_upload_their_own_pixels(cx: &mut TestAppContext) {
        let pixels = [100, 50, 25, 128, 0, 0, 0, 0];
        for (limit, expected) in [
            (2, pixels.as_slice()),
            // Averaging needs no weights, because clear pixels hold no color.
            (1, &[50, 25, 13, 64]),
        ] {
            let image = crate::BgraImage::keep_premultiplied(2, 1, pixels.to_vec()).unwrap();
            assert!(image.is_premultiplied());
            let image = Arc::new(RenderImage::from_frames([crate::ImageFrame {
                image,
                delay: std::time::Duration::ZERO,
            }]));
            let atlas = Rc::new(ImageUploadAtlas {
                limit: Some(DevicePixels(limit)),
                ..Default::default()
            });
            let window = &mut cx.add_empty_window();
            window.update(|window, cx| {
                window.sprite_atlas = atlas.clone();
                window.replace_root(cx, |_, _| AtlasTestView {
                    image: Some(image),
                    frame_index: Rc::new(Cell::new(0)),
                    cached_child: None,
                });
                window.draw(cx).clear(cx);
                assert_eq!(*atlas.last_pixels.borrow(), expected);
                assert_eq!(atlas.last_borrowed.get(), limit == 2);
            });
        }
    }

    #[gpui::test]
    fn image_upload_borrows_opaque_pixels_with_clear_gaps(cx: &mut TestAppContext) {
        for (last, expected, borrowed) in [
            ([0; 4], [0; 4], true),
            ([1, 0, 0, 0], [0; 4], false),
            ([200, 100, 50, 128], [100, 50, 25, 128], false),
        ] {
            let mut pixels = [[10, 20, 30, 255]; 129];
            pixels[0] = [0; 4];
            pixels[128] = last;
            let frame = crate::ImageFrame::from_bgra(
                129,
                1,
                pixels.as_flattened().to_vec(),
                std::time::Duration::ZERO,
            )
            .unwrap();
            let image = Arc::new(RenderImage::from_frames([frame]));
            let atlas = Rc::new(ImageUploadAtlas::default());
            let window = &mut cx.add_empty_window();
            window.update(|window, cx| {
                window.sprite_atlas = atlas.clone();
                window.replace_root(cx, |_, _| AtlasTestView {
                    image: Some(image),
                    frame_index: Rc::new(Cell::new(0)),
                    cached_child: None,
                });
                window.draw(cx).clear(cx);
                pixels[128] = expected;
                assert_eq!(*atlas.last_pixels.borrow(), pixels.as_flattened());
                assert_eq!(atlas.last_borrowed.get(), borrowed);
            });
        }
    }

    #[gpui::test]
    fn images_are_uploaded_and_drawn_with_premultiplied_alpha(cx: &mut TestAppContext) {
        let pixels = [[200, 100, 50, 128], [255, 255, 255, 0]].concat();
        let frame = crate::ImageFrame::from_bgra(2, 1, pixels, std::time::Duration::ZERO).unwrap();
        let bitmap = Arc::new(RenderImage::from_frames([frame]));
        let svg = cx.read(crate::App::svg_renderer).render_single_frame(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><rect width="1" height="1" fill="#3264c8" fill-opacity=".5"/></svg>"##,
            1.,
        ).unwrap();
        for (image, expected) in [
            (bitmap, vec![100, 50, 25, 128, 0, 0, 0, 0]),
            (svg, vec![100, 50, 25, 128]),
        ] {
            let bounds = Bounds::new(Point::default(), image.render_size(0));
            let atlas = Rc::new(ImageUploadAtlas::default());
            let window = &mut cx.add_empty_window();
            window.simulate_scale_factor_change(1.);
            window.update(|window, cx| {
                window.sprite_atlas = atlas.clone();
                window.replace_root(cx, |_, _| CroppedSvg {
                    image,
                    clip: bounds,
                    full: bounds,
                });
                window.draw(cx).clear(cx);
                assert_eq!(*atlas.last_pixels.borrow(), expected);
                let sprite = window.rendered_frame.scene.polychrome_sprites[0];
                assert_eq!(sprite, sprite.with_premultiplied_alpha());
            });
        }
    }

    #[derive(Default)]
    struct ImageUploadAtlas {
        atlas: crate::HeadlessAtlas,
        limit: Option<DevicePixels>,
        reject_next: Cell<bool>,
        uploads: RefCell<Vec<(crate::Size<DevicePixels>, bool)>>,
        last_pixels: RefCell<Vec<u8>>,
        last_borrowed: Cell<bool>,
        spare_textures: Cell<usize>,
    }

    impl crate::PlatformAtlas for ImageUploadAtlas {
        fn max_texture_dimension(&self) -> DevicePixels {
            self.limit
                .unwrap_or_else(|| self.atlas.max_texture_dimension())
        }

        fn get_or_insert_with<'a>(
            &self,
            key: AtlasKey,
            build: &mut dyn FnMut() -> anyhow::Result<
                Option<(crate::Size<DevicePixels>, Cow<'a, [u8]>)>,
            >,
        ) -> anyhow::Result<Option<crate::AtlasTile>> {
            let limit = self.max_texture_dimension();
            self.atlas.get_or_insert_with(key, &mut || {
                let Some((size, bytes)) = build()? else {
                    return Ok(None);
                };
                let covered = bytes.chunks_exact(4).any(|pixel| pixel[3] > 0);
                self.uploads.borrow_mut().push((size, covered));
                *self.last_pixels.borrow_mut() = bytes.to_vec();
                self.last_borrowed.set(matches!(bytes, Cow::Borrowed(_)));
                if size.width.max(size.height) > limit || self.reject_next.take() {
                    return Ok(None);
                }
                Ok(Some((size, bytes)))
            })
        }

        fn remove(&self, key: &AtlasKey) {
            self.spare_textures.set(self.spare_textures.get() + 1);
            self.atlas.remove(key);
        }

        fn release_spare_textures(&self) {
            self.spare_textures.set(0);
        }

        fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
            self.atlas.remove_where(predicate);
        }

        fn texture_bytes(&self, texture_id: crate::AtlasTextureId) -> usize {
            self.atlas.texture_bytes(texture_id)
        }

        fn sparse_packed_textures(
            &self,
            can_evict: &mut dyn FnMut(crate::AtlasTextureId) -> bool,
        ) -> Vec<crate::AtlasTextureId> {
            self.atlas.sparse_packed_textures(can_evict)
        }

        fn take_glyphs_invalidated(&self) -> bool {
            self.atlas.take_glyphs_invalidated()
        }
    }

    #[gpui::test]
    fn fully_clipped_svg_skips_requests_and_releases_active_tiles(cx: &mut TestAppContext) {
        struct MaskedImage(Arc<RenderImage>, bool);

        impl Render for MaskedImage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let image = self.0.clone();
                let clipped = self.1;
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let mask = ContentMask {
                            bounds: Bounds::new(bounds.top_right(), bounds.size),
                        };
                        window.with_content_mask(clipped.then_some(mask), |window| {
                            window
                                .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                                .unwrap();
                        });
                    },
                )
                .size(px(32.))
            }
        }

        let image = test_svg_image(cx);
        let (root, ref mut cx) = cx.add_window_view(|_, _| MaskedImage(image.clone(), true));
        cx.update(|window, _| {
            window.set_max_inactive_image_atlas_bytes(0);
            assert!(!window.has_image_atlas_entry(&image));
        });
        for clipped in [false, true] {
            root.update(cx, |root, cx| {
                root.1 = clipped;
                cx.notify();
            });
            cx.run_frame();
            cx.update(|window, _| {
                assert_eq!(window.has_image_atlas_entry(&image), !clipped);
                assert_eq!(window.rendered_frame.painted_images.is_empty(), clipped);
                assert_eq!(Arc::weak_count(&image), usize::from(!clipped));
            });
        }
    }

    #[gpui::test]
    fn test_paint_image_skips_missing_atlas_tile(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 8, 8);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let atlas = Rc::new(FixedTextureBytesAtlas::new(0));
        let mut window = cx.add_empty_window();
        window.update(|window, cx| {
            window.sprite_atlas = atlas.clone();
            window.replace_root(cx, |_, _| AtlasTestView {
                image: Some(image),
                frame_index: Rc::new(Cell::new(0)),
                cached_child: None,
            });

            window.draw(cx);
            assert!(window.rendered_frame.scene.polychrome_sprites.is_empty());
            assert!(window.rendered_frame.painted_images.is_empty());

            atlas.insert_image_on_texture(params, 0).unwrap();
            window.draw(cx);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 1);
        });
    }

    #[test]
    fn dropped_images_survive_only_while_their_tiles_are_painted() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let mut records = super::FrameRecords::default();
        let keys: Vec<_> = (0..64)
            .map(|i| atlas.record(&mut cache, &make_test_render_image(1, 1, 1), i))
            .collect();
        for &key in &keys[16..48] {
            records.push_painted_image(key);
        }
        cache.reap_dropped_images(&atlas, &keys[..32], &records);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(cache.resident_tiles.contains_key(key), i < 48);
        }
        let records = super::FrameRecords::default();
        cache.reap_dropped_images(&atlas, &keys[32..40], &records);
        assert_eq!(cache.resident_tiles.len(), 8);
        for key in &keys[32..40] {
            assert!(cache.resident_tiles.contains_key(key));
        }
        cache.reap_dropped_images(&atlas, &[], &records);
        assert!(cache.resident_tiles.is_empty());
        assert!(atlas.keys.borrow().is_empty());
    }

    #[test]
    fn a_drop_reaches_each_atlas_and_waits_for_the_last_paint() {
        let image = make_test_render_image(1, 8, 8);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let key = super::ImageTileKey::Frame(params);
        let records = super::FrameRecords::default();
        let make_cache = || {
            let atlas = FixedTextureBytesAtlas::new(1024);
            let mut cache = super::WindowImageAtlasCache::new(4096);
            let tile = atlas.insert_image_on_texture(params, 0).unwrap();
            cache.record_tile(&image, key, params, &atlas, tile);
            cache.reap_dropped_images(&atlas, &[], &records);
            assert!(atlas.contains(&params.into()));
            (cache, atlas)
        };
        let (mut first, first_atlas) = make_cache();
        let (mut second, second_atlas) = make_cache();

        drop(image);
        first.reap_dropped_images(&first_atlas, &[key], &records);
        second.reap_dropped_images(&second_atlas, &[], &records);
        assert!(first_atlas.contains(&params.into()));
        assert!(!second_atlas.contains(&params.into()));

        first.reap_dropped_images(&first_atlas, &[], &records);
        assert!(!first_atlas.contains(&params.into()));
    }

    #[test]
    fn an_unwrapped_image_loses_its_inactive_tile_on_the_next_frame() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let image = make_test_render_image(1, 8, 8);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let key = super::ImageTileKey::Frame(params);
        let tile = atlas.insert_image_on_texture(params, 0).unwrap();
        cache.record_tile(&image, key, params, &atlas, tile);
        cache.finish_frame(&atlas, &[key]);

        // Unwrapping invalidates the weak reference without dropping the image.
        let image = Arc::try_unwrap(image).unwrap();
        cache.finish_frame(&atlas, &[]);
        assert!(!atlas.contains(&params.into()));
        drop(image);
    }

    #[test]
    fn duplicate_paints_do_not_hide_an_expired_image_on_the_same_texture() {
        let atlas = FixedTextureBytesAtlas::new(4096);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let visible = make_test_render_image(1, 8, 8);
        let hidden = make_test_render_image(1, 8, 8);
        let a = atlas.record(&mut cache, &visible, 0);
        let b = atlas.record(&mut cache, &hidden, 0);
        cache.finish_frame(&atlas, &[a, b]);
        cache.finish_frame(&atlas, &[a, a]);
        assert_eq!(cache.resident_tiles.len(), 2);

        let hidden = Arc::try_unwrap(hidden).unwrap();
        cache.finish_frame(&atlas, &[a, a]);
        assert!(cache.resident_tiles.contains_key(&a));
        assert!(!cache.resident_tiles.contains_key(&b));
        assert_eq!(atlas.keys.borrow().len(), 1);
        drop(hidden);
    }

    #[test]
    fn dropping_an_animation_releases_its_weak_reference_with_the_last_tile() {
        let atlas = FixedTextureBytesAtlas::new(1024);
        let mut cache = super::WindowImageAtlasCache::new(4096);
        let image = make_test_render_image(2, 8, 8);
        let keys = [0, 1].map(|frame_index| {
            let params = crate::RenderImageParams {
                image_id: image.id,
                frame_index,
            };
            let tile = atlas.insert_image_on_texture(params, 0).unwrap();
            let key = super::ImageTileKey::Frame(params);
            cache.record_tile(&image, key, params, &atlas, tile);
            key
        });

        let records = super::FrameRecords::default();
        cache.request_drop(&image, &atlas, &keys[..1], &records);
        assert!(cache.resident_tiles.contains_key(&keys[0]));
        assert!(!cache.resident_tiles.contains_key(&keys[1]));
        assert_eq!(Arc::weak_count(&image), 1);

        cache.request_drop(&image, &atlas, &[], &records);
        assert!(cache.resident_tiles.is_empty());
        assert_eq!(Arc::weak_count(&image), 0);
    }

    #[test]
    fn test_inactive_budget_accounts_for_retained_texture_bytes() {
        const TEXTURE_BYTES: usize = 4 * 1024 * 1024;
        let atlas = FixedTextureBytesAtlas::new(TEXTURE_BYTES);
        let mut cache = super::WindowImageAtlasCache::new(TEXTURE_BYTES);

        let image_a = make_test_render_image(1, 8, 8);
        let image_b = make_test_render_image(1, 8, 8);
        let params_a = crate::RenderImageParams {
            image_id: image_a.id,
            frame_index: 0,
        };
        let params_b = crate::RenderImageParams {
            image_id: image_b.id,
            frame_index: 0,
        };

        let tile_a = atlas
            .insert_image_on_texture(params_a, 0)
            .expect("tile a inserted");
        let key_a = super::ImageTileKey::Frame(params_a);
        cache.record_tile(&image_a, key_a, params_a, &atlas, tile_a);
        cache.finish_frame(&atlas, &[key_a]);

        let tile_b = atlas
            .insert_image_on_texture(params_b, 1)
            .expect("tile b inserted");
        let key_b = super::ImageTileKey::Frame(params_b);
        cache.record_tile(&image_b, key_b, params_b, &atlas, tile_b);
        cache.finish_frame(&atlas, &[key_b]);

        assert!(atlas.contains(&AtlasKey::from(params_a)));
        assert!(atlas.contains(&AtlasKey::from(params_b)));

        cache.finish_frame(&atlas, &[]);

        assert!(!atlas.contains(&AtlasKey::from(params_a)));
        assert!(atlas.contains(&AtlasKey::from(params_b)));
    }

    #[test]
    fn image_tracking_shrinks_only_after_sustained_low_usage() {
        let capacities = |cache: &super::WindowImageAtlasCache| {
            [
                cache.resident_tiles.capacity(),
                cache.owners.indices.capacity(),
                cache.owners.entries.capacity(),
            ]
        };
        for remaining in [0, 1] {
            let atlas = FixedTextureBytesAtlas::new(1024 * 1024);
            let mut cache = super::WindowImageAtlasCache::new(1024 * 1024);
            let mut images: Vec<_> = (0..4096).map(|_| make_test_render_image(1, 8, 8)).collect();
            let keys: Vec<_> = images
                .iter()
                .map(|image| atlas.record(&mut cache, image, 0))
                .collect();
            cache.finish_frame(&atlas, &keys);
            images.truncate(remaining);
            let visible = &keys[..remaining];
            cache.finish_frame(&atlas, visible);
            assert_eq!(cache.resident_tiles.len(), remaining);
            let retained = capacities(&cache);
            assert!(retained.iter().all(|&slots| slots >= keys.len() / 2));
            for _ in 0..63 {
                cache.finish_frame(&atlas, visible);
            }
            assert_eq!(capacities(&cache), retained);
            cache.finish_frame(&atlas, visible);
            for (before, after) in retained.into_iter().zip(capacities(&cache)) {
                assert!(after < before / 2, "capacity stayed at {after} of {before}");
            }
            if let Some(image) = images.first() {
                assert!(cache.resident_tiles.contains_key(&visible[0]));
                assert_eq!(Arc::weak_count(image), 1);
            }
            drop(images);
            cache.finish_frame(&atlas, &[]);
            assert!(atlas.keys.borrow().is_empty());
        }
    }

    #[test]
    fn mixed_texture_charges_only_inactive_tiles_and_keeps_its_painted_tile() {
        let atlas = FixedTextureBytesAtlas::new(4096);
        let mut cache = super::WindowImageAtlasCache::new(2 * 8 * 8 * 4);
        let images = std::array::from_fn::<_, 3, _>(|_| make_test_render_image(1, 8, 8));
        let [a, b, active] = images
            .each_ref()
            .map(|image| atlas.record(&mut cache, image, 0));
        cache.finish_frame(&atlas, &[a, b, active]);
        cache.finish_frame(&atlas, &[active]);
        assert_eq!(cache.resident_tiles.len(), 3);

        cache.max_inactive_bytes -= 1;
        cache.finish_frame(&atlas, &[active]);
        assert_eq!(cache.resident_tiles.len(), 1);
        assert!(cache.resident_tiles.contains_key(&active));
        assert!(atlas.contains(&AtlasKey::from(cache.resident_tiles[&active].params)));
        assert_eq!(atlas.keys.borrow().len(), 1);
    }

    #[test]
    fn large_photos_on_one_texture_id_only_count_the_photo_that_left_the_screen() {
        let photo_bytes = 640 * 480 * 4;
        let atlas = FixedTextureBytesAtlas {
            independent_bytes: Some(photo_bytes),
            ..FixedTextureBytesAtlas::new(2 * photo_bytes)
        };
        let mut cache = super::WindowImageAtlasCache::new(photo_bytes);
        let photos = [(); 2].map(|_| make_test_render_image(1, 640, 480));
        let [first, second] = photos
            .each_ref()
            .map(|photo| atlas.record(&mut cache, photo, 0));
        cache.finish_frame(&atlas, &[first, second]);
        cache.finish_frame(&atlas, &[second]);
        assert_eq!(atlas.keys.borrow().len(), 2);

        cache.finish_frame(&atlas, &[]);
        assert_eq!(atlas.keys.borrow().len(), 1);
        assert!(cache.resident_tiles.contains_key(&second));
    }

    #[test]
    fn independently_stored_photos_leave_in_order_of_last_use() {
        let atlas = FixedTextureBytesAtlas {
            independent_bytes: Some(256),
            ..FixedTextureBytesAtlas::new(768)
        };
        let mut cache = super::WindowImageAtlasCache::new(256);
        let images = [(); 3].map(|_| make_test_render_image(1, 8, 8));
        let [a, b, c] = images
            .each_ref()
            .map(|image| atlas.record(&mut cache, image, 0));
        cache.finish_frame(&atlas, &[a, b, c]);
        cache.finish_frame(&atlas, &[a, c]);
        cache.finish_frame(&atlas, &[c]);
        assert!(cache.resident_tiles.contains_key(&a));
        assert!(!cache.resident_tiles.contains_key(&b));
        assert!(cache.resident_tiles.contains_key(&c));
        cache.finish_frame(&atlas, &[]);
        assert_eq!(atlas.keys.borrow().len(), 1);
        assert!(cache.resident_tiles.contains_key(&c));
    }

    #[test]
    fn inactive_textures_are_evicted_together_by_their_most_recent_tile() {
        let atlas = FixedTextureBytesAtlas::new(4096);
        let mut cache = super::WindowImageAtlasCache::new(4096 + 8 * 8 * 4);
        let images = std::array::from_fn::<_, 4, _>(|_| make_test_render_image(1, 8, 8));
        let [a, b, c, d] =
            [0, 1, 2, 3].map(|i| atlas.record(&mut cache, &images[i], (i / 2) as u32));
        cache.finish_frame(&atlas, &[a, b, c, d]);
        cache.finish_frame(&atlas, &[b, c, d]);
        cache.finish_frame(&atlas, &[b]);
        assert_eq!(cache.resident_tiles.len(), 4);
        cache.finish_frame(&atlas, &[]);
        assert_eq!(cache.resident_tiles.len(), 2);
        assert!(cache.resident_tiles.contains_key(&a));
        assert!(cache.resident_tiles.contains_key(&b));
        assert_eq!(atlas.keys.borrow().len(), 2);
    }

    #[test]
    fn a_frame_within_the_budget_does_not_look_at_the_inactive_tiles() {
        let atlas = FixedTextureBytesAtlas::new(4096);
        let mut cache = super::WindowImageAtlasCache::new(2 * 4096 + 8 * 8 * 4);
        let images = std::array::from_fn::<_, 4, _>(|_| make_test_render_image(1, 8, 8));
        let [a, b, c, d] = [(0, 0), (1, 0), (2, 1), (3, 2)]
            .map(|(image, texture)| atlas.record(&mut cache, &images[image], texture));
        cache.finish_frame(&atlas, &[a, b, c, d]);
        // A scan asks for the size of each texture without an active tile.
        let scans = |cache: &mut super::WindowImageAtlasCache, painted: &[_]| {
            let before = atlas.size_queries.get();
            cache.finish_frame(&atlas, painted);
            atlas.size_queries.get() > before
        };
        // Two inactive textures and the inactive tile of the first one just fit.
        assert!(!scans(&mut cache, &[a, a]));
        assert!(!scans(&mut cache, &[b, c, d]));
        assert_eq!(cache.resident_tiles.len(), 4);
        assert!(scans(&mut cache, &[]));
        assert!(cache.resident_tiles.len() < 4);
    }

    #[test]
    fn frames_evict_the_same_tiles_as_with_a_scan_of_all_of_them() {
        use rand::{Rng as _, SeedableRng as _, rngs::StdRng};

        const TEXTURE_BYTES: usize = 1024;
        for seed in 0..200 {
            let mut rng = StdRng::seed_from_u64(seed);
            let budget = rng.random_range(0..5 * TEXTURE_BYTES);
            let mut caches = [(); 2].map(|_| {
                let atlas = FixedTextureBytesAtlas::new(TEXTURE_BYTES);
                (super::WindowImageAtlasCache::new(budget), atlas)
            });
            // A drop that is never done makes each frame of the second cache scan its tiles.
            caches[1].0.totals.drop_requested = 1;
            let records = super::FrameRecords::default();
            let mut images: Vec<Arc<RenderImage>> = Vec::new();
            for _ in 0..60 {
                if images.len() < 24 && rng.random_bool(0.7) {
                    let frames = if rng.random_bool(0.1) { 20 } else { 1 };
                    images.push(make_test_render_image(frames, 8, 8));
                }
                let mut painted = Vec::new();
                for image in &images {
                    if rng.random_bool(0.3) {
                        // An evicted image can come back in another texture.
                        let texture = rng.random_range(0..6);
                        let tiles = caches
                            .each_mut()
                            .map(|(cache, atlas)| atlas.record(cache, image, texture));
                        assert!(tiles[0] == tiles[1]);
                        painted.push(tiles[0]);
                    }
                }
                if !images.is_empty() && rng.random_bool(0.2) {
                    let image = images.swap_remove(rng.random_range(0..images.len()));
                    if rng.random_bool(0.5) {
                        for (cache, atlas) in &mut caches {
                            cache.request_drop(&image, atlas, &painted, &records);
                        }
                    }
                }
                for (cache, atlas) in &mut caches {
                    cache.reap_dropped_images(atlas, &painted, &records);
                    cache.finish_frame(atlas, &painted);
                }
                let [(cache, _), (scanning, _)] = &caches;
                assert_eq!(cache.resident_tiles.len(), scanning.resident_tiles.len());
                for key in cache.resident_tiles.keys() {
                    assert!(scanning.resident_tiles.contains_key(key), "seed {seed}");
                }

                let mut counted = super::ResidentTotals::default();
                for tile in cache.resident_tiles.values() {
                    counted.add(tile, &caches[0].1);
                }
                let sums = |totals: &super::ResidentTotals| {
                    [
                        totals.bytes,
                        totals.drop_requested,
                        totals.animation_over_budget,
                        totals.textures.len(),
                    ]
                };
                assert_eq!(sums(&cache.totals), sums(&counted), "seed {seed}");
            }
        }
    }

    #[test]
    fn unavailable_texture_size_falls_back_to_the_inactive_tile_bytes() {
        let atlas = FixedTextureBytesAtlas::new(0);
        let mut cache = super::WindowImageAtlasCache::new(8 * 8 * 4);
        let image = make_test_render_image(1, 8, 8);
        atlas.record(&mut cache, &image, 0);
        cache.finish_frame(&atlas, &[]);
        assert_eq!(cache.resident_tiles.len(), 1);
        cache.max_inactive_bytes -= 1;
        cache.finish_frame(&atlas, &[]);
        assert!(cache.resident_tiles.is_empty());
        assert!(atlas.keys.borrow().is_empty());
    }

    #[test]
    fn test_large_animated_frame_is_charged_for_its_whole_texture() {
        const TEXTURE_BYTES: usize = 4 * 1024 * 1024;
        let atlas = FixedTextureBytesAtlas::new(TEXTURE_BYTES);
        let mut cache = super::WindowImageAtlasCache::new(TEXTURE_BYTES);

        // The frames' own pixels fit the budget, but their two textures don't.
        let image = make_test_render_image(2, 513, 1);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let mut tile = atlas
            .insert_image_on_texture(params, 0)
            .expect("tile inserted");
        tile.bounds.size = image.size(0);
        let key = super::ImageTileKey::Frame(params);
        cache.record_tile(&image, key, params, &atlas, tile);
        cache.finish_frame(&atlas, &[key]);
        assert!(atlas.contains(&AtlasKey::from(params)));

        cache.finish_frame(&atlas, &[]);
        assert!(!atlas.contains(&AtlasKey::from(params)));
    }

    struct FixedTextureBytesAtlas {
        independent_bytes: Option<usize>,
        texture_bytes: usize,
        size_queries: Cell<usize>,
        keys: RefCell<super::FxHashMap<AtlasKey, crate::AtlasTile>>,
    }

    impl FixedTextureBytesAtlas {
        fn record(
            &self,
            cache: &mut super::WindowImageAtlasCache,
            image: &Arc<RenderImage>,
            texture_index: u32,
        ) -> super::ImageTileKey {
            let params = crate::RenderImageParams {
                image_id: image.id,
                frame_index: 0,
            };
            let key = super::ImageTileKey::Frame(params);
            let mut tile = self.insert_image_on_texture(params, texture_index).unwrap();
            if self.independent_bytes.is_some() {
                tile.bounds.size = image.size(0);
            }
            cache.record_tile(image, key, params, self, tile);
            key
        }

        fn new(texture_bytes: usize) -> Self {
            Self {
                texture_bytes,
                independent_bytes: None,
                size_queries: Cell::default(),
                keys: RefCell::default(),
            }
        }

        fn insert_image_on_texture(
            &self,
            params: crate::RenderImageParams,
            texture_index: u32,
        ) -> Option<crate::AtlasTile> {
            let tile = crate::AtlasTile {
                texture_id: crate::AtlasTextureId {
                    index: texture_index,
                    kind: crate::AtlasTextureKind::Polychrome,
                },
                tile_id: crate::TileId(params.image_id.0 as u32),
                padding: 0,
                bounds: crate::Bounds {
                    origin: Point::default(),
                    size: size(DevicePixels(8), DevicePixels(8)),
                },
            };
            self.keys.borrow_mut().insert(AtlasKey::from(params), tile);
            Some(tile)
        }
    }

    impl crate::PlatformAtlas for FixedTextureBytesAtlas {
        fn get_or_insert_with<'a>(
            &self,
            key: AtlasKey,
            _build: &mut dyn FnMut() -> anyhow::Result<
                Option<(crate::Size<DevicePixels>, Cow<'a, [u8]>)>,
            >,
        ) -> anyhow::Result<Option<crate::AtlasTile>> {
            Ok(self.keys.borrow().get(&key).copied())
        }

        fn remove(&self, key: &AtlasKey) {
            self.keys.borrow_mut().remove(key);
        }

        fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
            self.keys.borrow_mut().retain(|key, _| !predicate(key));
        }

        fn independent_image_bytes(&self, _tile: crate::TileId) -> Option<usize> {
            self.independent_bytes
        }

        fn texture_bytes(&self, texture_id: crate::AtlasTextureId) -> usize {
            self.size_queries.set(self.size_queries.get() + 1);
            let has_tile = self
                .keys
                .borrow()
                .values()
                .any(|tile| tile.texture_id == texture_id);
            if has_tile { self.texture_bytes } else { 0 }
        }

        fn sparse_packed_textures(
            &self,
            _can_evict: &mut dyn FnMut(crate::AtlasTextureId) -> bool,
        ) -> Vec<crate::AtlasTextureId> {
            Vec::new()
        }

        fn take_glyphs_invalidated(&self) -> bool {
            false
        }

        fn contains(&self, key: &AtlasKey) -> bool {
            self.keys.borrow().contains_key(key)
        }
    }

    struct AtlasTestView {
        image: Option<Arc<RenderImage>>,
        frame_index: Rc<Cell<usize>>,
        cached_child: Option<Entity<CachedImageChild>>,
    }

    impl Render for AtlasTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let image = self.image.clone();
            let frame_index = self.frame_index.get();
            div()
                .size(px(64.))
                .when_some(image, |element, image| {
                    element.child(
                        crate::canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| {
                                window
                                    .paint_image(
                                        bounds,
                                        bounds,
                                        Corners::default(),
                                        image,
                                        frame_index,
                                        false,
                                    )
                                    .unwrap();
                            },
                        )
                        .size(px(64.)),
                    )
                })
                .when_some(self.cached_child.clone(), |element, child| {
                    element.child(child.cached(crate::StyleRefinement::default().size(px(32.))))
                })
        }
    }

    struct CachedImageChild {
        image: Option<Arc<RenderImage>>,
        render_count: Rc<Cell<usize>>,
    }

    impl Render for CachedImageChild {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);
            let image = self.image.clone();
            div().size(px(32.)).when_some(image, |element, image| {
                element.child(
                    crate::canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _| {
                            window
                                .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                                .unwrap();
                        },
                    )
                    .size(px(32.)),
                )
            })
        }
    }

    /// Draws every large image from the pixels it is given.
    #[derive(Default)]
    struct SharingAtlas {
        tiles: crate::HeadlessAtlas,
        /// The pixels, and whether their colors are premultiplied.
        shared: RefCell<Vec<(AtlasKey, Arc<Vec<u8>>, bool)>>,
    }

    impl crate::PlatformAtlas for SharingAtlas {
        fn get_or_insert_with<'a>(
            &self,
            key: AtlasKey,
            build: &mut dyn FnMut() -> anyhow::Result<
                Option<(crate::Size<DevicePixels>, Cow<'a, [u8]>)>,
            >,
        ) -> anyhow::Result<Option<crate::AtlasTile>> {
            self.tiles.get_or_insert_with(key, build)
        }

        fn share_image(
            &self,
            key: crate::RenderImageParams,
            size: crate::Size<DevicePixels>,
            pixels: &Arc<Vec<u8>>,
            is_premultiplied: bool,
        ) -> anyhow::Result<Option<crate::AtlasTile>> {
            if size.width.0 < 512 {
                return Ok(None);
            }
            let key = AtlasKey::from(key);
            if !self.tiles.contains(&key) {
                let shared = (key.clone(), pixels.clone(), is_premultiplied);
                self.shared.borrow_mut().push(shared);
            }
            self.tiles
                .get_or_insert_with(key, &mut || Ok(Some((size, Cow::Borrowed(&[])))))
        }

        fn remove(&self, key: &AtlasKey) {
            self.tiles.remove(key);
            self.shared
                .borrow_mut()
                .retain(|(shared, _, _)| shared != key);
        }

        fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
            self.tiles.remove_where(predicate);
        }

        fn texture_bytes(&self, texture_id: crate::AtlasTextureId) -> usize {
            self.tiles.texture_bytes(texture_id)
        }

        fn sparse_packed_textures(
            &self,
            can_evict: &mut dyn FnMut(crate::AtlasTextureId) -> bool,
        ) -> Vec<crate::AtlasTextureId> {
            self.tiles.sparse_packed_textures(can_evict)
        }

        fn take_glyphs_invalidated(&self) -> bool {
            self.tiles.take_glyphs_invalidated()
        }
    }

    #[gpui::test]
    fn an_atlas_that_shares_pixels_gives_them_back_with_the_image(cx: &mut TestAppContext) {
        let atlas = Rc::new(SharingAtlas::default());
        let small = make_test_render_image(1, 16, 16);
        let large = make_test_render_image(1, 1024, 512);
        let premultiplied =
            crate::BgraImage::keep_premultiplied(1024, 512, vec![7; 1024 * 512 * 4]);
        let premultiplied = Arc::new(RenderImage::from_frames([crate::ImageFrame {
            image: premultiplied.unwrap(),
            delay: Duration::ZERO,
        }]));
        let (view, ref mut cx) = cx.add_window_view(|window, _| {
            window.sprite_atlas = atlas.clone();
            AtlasTestView {
                image: Some(small),
                frame_index: Rc::default(),
                cached_child: None,
            }
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(atlas.shared.borrow().is_empty());

        for (image, is_premultiplied) in [(large, false), (premultiplied, true)] {
            let address = image.as_bytes(0).unwrap().as_ptr();
            view.update(cx, |view, cx| {
                view.image = Some(image);
                cx.notify();
            });
            for _ in 0..2 {
                view.update(cx, |_, cx| cx.notify());
                cx.update(|window, cx| window.draw(cx).clear(cx));
                let shared = atlas.shared.borrow();
                assert_eq!(shared.len(), 1);
                assert_eq!(shared[0].1.as_ptr(), address);
                assert_eq!(shared[0].2, is_premultiplied);
            }

            // The atlas keeps the pixels alive, but not the image.
            let pixels = Arc::downgrade(&atlas.shared.borrow()[0].1);
            view.update(cx, |view, cx| {
                view.image = None;
                cx.notify();
            });
            for _ in 0..2 {
                cx.update(|window, cx| window.draw(cx).clear(cx));
            }
            assert!(pixels.upgrade().is_none());
        }
    }

    fn make_test_render_image(frame_count: usize, width: u32, height: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::for_test(frame_count, width, height))
    }

    #[gpui::test]
    fn evicting_unused_sprites_invalidates_l1_before_resolve_glyph_and_resolve_run(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::Ordering;

        struct Empty;
        impl Render for Empty {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        let platform =
            Arc::new(crate::text_system::font_resolution_tests::CountingTextSystem::new(1));
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(platform.clone())
            .build();
        let (_, mut cx) = test_cx.add_window_view(|_, _| Empty);
        let cx = &mut cx;

        cx.update(|window, cx| {
            window.draw(cx).clear(cx);

            let mask = Bounds::new(Point::default(), size(ScaledPixels(64.), ScaledPixels(64.)));
            let run = super::super::PreparedGlyphRun {
                content_mask: crate::ContentMask { bounds: mask },
                color: crate::black(),
                params: RenderGlyphParams {
                    font_id: FontId(1),
                    glyph_id: GlyphId(0),
                    font_size: px(16.),
                    subpixel_variant: Point::default(),
                    scale_factor: 1.0,
                    is_emoji: false,
                    subpixel_rendering: false,
                    dilation: 0,
                },
            };

            let mut painted = Vec::new();
            window
                .glyph_cache
                .resolve_run(
                    &run,
                    [(point(px(2.), px(10.)), GlyphId(42))],
                    &window.text_system,
                    window.sprite_atlas.as_ref(),
                    |bounds, tile| painted.push((bounds, tile)),
                )
                .unwrap();
            assert_eq!(painted.len(), 1);
            let evicted_tile = painted[0].1;
            assert_eq!(window.glyph_cache.entries.len(), 1);
            assert_eq!(platform.rasterize_calls.load(Ordering::SeqCst), 1);

            // Evict the glyph because it is not present in the rendered scene.
            window.glyph_cache.added_tile_bytes = window.glyph_cache.max_added_tile_bytes + 1;
            window.evict_unused_sprites(super::SpriteEvictionMode::OnBudgetExceeded, cx);
            assert!(window.glyph_cache.entries.is_empty());

            // Resolve one new glyph via `resolve_glyph`, restoring `entries.len() == 1`.
            let new_params = RenderGlyphParams {
                glyph_id: GlyphId(44),
                ..run.params
            };
            let resolved = window
                .glyph_cache
                .resolve_glyph(
                    new_params,
                    point(ScaledPixels(16.), ScaledPixels(10.)),
                    mask,
                    &window.text_system,
                    window.sprite_atlas.as_ref(),
                )
                .unwrap();
            assert!(resolved.is_some());
            assert_eq!(window.glyph_cache.entries.len(), 1);
            assert_eq!(platform.rasterize_calls.load(Ordering::SeqCst), 2);

            // Painting the evicted glyph via `resolve_run` must miss L1 and re-rasterize.
            painted.clear();
            window
                .glyph_cache
                .resolve_run(
                    &run,
                    [(point(px(2.), px(10.)), GlyphId(42))],
                    &window.text_system,
                    window.sprite_atlas.as_ref(),
                    |bounds, tile| painted.push((bounds, tile)),
                )
                .unwrap();
            assert_eq!(painted.len(), 1);
            assert_ne!(painted[0].1.tile_id, evicted_tile.tile_id);
            assert_eq!(platform.rasterize_calls.load(Ordering::SeqCst), 3);
            assert_eq!(window.glyph_cache.entries.len(), 2);
        });
        test_cx.quit();
    }

    #[derive(Default)]
    struct MeasuringAtlas {
        atlas: crate::HeadlessAtlas,
        live_bytes_by_key: RefCell<gpui_util::collections::FxHashMap<AtlasKey, usize>>,
        spare_textures: Cell<usize>,
        release_spare_calls: Cell<usize>,
        remove_where_calls: Cell<usize>,
    }

    impl MeasuringAtlas {
        fn live_key_count(&self) -> usize {
            self.live_bytes_by_key.borrow().len()
        }

        fn live_bytes(&self) -> usize {
            self.live_bytes_by_key.borrow().values().sum()
        }

        fn live_counts_by_kind(&self) -> (usize, usize, usize) {
            let mut glyphs = 0;
            let mut svgs = 0;
            let mut images = 0;
            for key in self.live_bytes_by_key.borrow().keys() {
                match key {
                    AtlasKey::Glyph(_) => glyphs += 1,
                    AtlasKey::Svg(_) => svgs += 1,
                    AtlasKey::Image(_) => images += 1,
                }
            }
            (glyphs, svgs, images)
        }
    }

    impl crate::PlatformAtlas for MeasuringAtlas {
        fn get_or_insert_with<'a>(
            &self,
            key: AtlasKey,
            build: &mut dyn FnMut() -> anyhow::Result<
                Option<(crate::Size<DevicePixels>, Cow<'a, [u8]>)>,
            >,
        ) -> anyhow::Result<Option<crate::AtlasTile>> {
            let mut inserted_bytes = None;
            let tile = self.atlas.get_or_insert_with(key.clone(), &mut || {
                let Some((size, bytes)) = build()? else {
                    return Ok(None);
                };
                inserted_bytes = Some(bytes.len());
                Ok(Some((size, bytes)))
            })?;
            if let Some(bytes) = inserted_bytes {
                self.live_bytes_by_key.borrow_mut().insert(key, bytes);
            }
            Ok(tile)
        }

        fn remove(&self, key: &AtlasKey) {
            if self.live_bytes_by_key.borrow_mut().remove(key).is_some()
                && matches!(key, AtlasKey::Image(_))
            {
                self.spare_textures.set(self.spare_textures.get() + 1);
            }
            self.atlas.remove(key);
        }

        fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
            self.remove_where_calls
                .set(self.remove_where_calls.get() + 1);
            let mut removed = Vec::new();
            self.atlas.remove_where(&mut |key| {
                let remove = predicate(key);
                if remove {
                    removed.push(key.clone());
                }
                remove
            });
            let mut live = self.live_bytes_by_key.borrow_mut();
            for key in removed {
                live.remove(&key);
            }
        }

        fn texture_bytes(&self, texture_id: crate::AtlasTextureId) -> usize {
            self.atlas.texture_bytes(texture_id)
        }

        fn sparse_packed_textures(
            &self,
            can_evict: &mut dyn FnMut(crate::AtlasTextureId) -> bool,
        ) -> Vec<crate::AtlasTextureId> {
            self.atlas.sparse_packed_textures(can_evict)
        }

        fn release_spare_textures(&self) {
            self.release_spare_calls
                .set(self.release_spare_calls.get() + 1);
            self.spare_textures.set(0);
        }

        fn take_glyphs_invalidated(&self) -> bool {
            self.atlas.take_glyphs_invalidated()
        }

        fn contains(&self, key: &AtlasKey) -> bool {
            self.atlas.contains(key)
        }
    }

    struct SpriteAndImageView {
        image: Option<Arc<RenderImage>>,
        glyph_id: Option<GlyphId>,
        svg_name: Option<SharedString>,
        glyph_size: f32,
        cached_child: Option<Entity<SpriteAndImageView>>,
        remembered_state: Rc<Cell<usize>>,
    }

    impl Render for SpriteAndImageView {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let image = self.image.clone();
            let glyph_id = self.glyph_id;
            let svg_name = self.svg_name.clone();
            let glyph_size = self.glyph_size;
            let remembered_state = self.remembered_state.clone();
            let canvas_el = canvas(
                move |_, window, _| {
                    window.with_global_id(
                        crate::ElementId::Name("persisted-state".into()),
                        |id, window| {
                            window.with_element_state::<usize, _>(id, |state, _| {
                                let value = state.unwrap_or_else(|| remembered_state.get() + 42);
                                remembered_state.set(value);
                                ((), value)
                            });
                        },
                    );
                },
                move |_, _, window, cx| {
                    if let Some(image) = image {
                        let bounds = Bounds::new(Point::default(), size(px(16.), px(16.)));
                        window
                            .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                            .unwrap();
                    }
                    if let Some(svg_name) = svg_name {
                        let icon = format!(
                            r#"<svg xmlns="http://www.w3.org/2000/svg" id="{svg_name}" viewBox="0 0 8 8"><path d="M0 0h8v8H0z"/></svg>"#
                        );
                        window
                            .paint_svg(
                                Bounds::new(
                                    point(px(20.), px(0.)),
                                    size(px(glyph_size), px(glyph_size)),
                                ),
                                svg_name,
                                Some(icon.as_bytes()),
                                crate::TransformationMatrix::unit(),
                                crate::black(),
                                cx,
                            )
                            .unwrap();
                    }
                    if let Some(glyph_id) = glyph_id {
                        window
                            .paint_glyph(
                                point(px(40.), px(20.)),
                                FontId(1),
                                glyph_id,
                                px(glyph_size),
                                crate::black(),
                            )
                            .unwrap();
                    }
                },
            )
            .size_full();
            let style = crate::StyleRefinement::default().absolute().size_full();
            let _ = window;
            div()
                .size_full()
                .child(canvas_el)
                .children(self.cached_child.clone().map(|child| child.cached(style)))
        }
    }

    #[gpui::test]
    fn idle_eviction_reclaims_unused_glyphs_and_svgs_without_images_and_stays_asleep(
        cx: &mut TestAppContext,
    ) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let atlas = Rc::new(MeasuringAtlas::default());
        let (view, mut cx) = test_cx.add_window_view(|window, _| {
            window.sprite_atlas = atlas.clone();
            SpriteAndImageView {
                image: None,
                glyph_id: Some(GlyphId(1)),
                svg_name: Some("icon-a.svg".into()),
                glyph_size: 16.,
                cached_child: None,
                remembered_state: Rc::new(Cell::new(0)),
            }
        });
        let cx = &mut cx;

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.update(|window, _| window.image_atlas_cache.resident_tiles.is_empty()));
        assert_eq!(atlas.live_counts_by_kind(), (1, 1, 0));

        view.update(cx, |view, cx| {
            view.glyph_id = Some(GlyphId(2));
            view.svg_name = Some("icon-b.svg".into());
            view.glyph_size = 20.;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.glyph_cache.added_tile_bytes < super::MIN_SPRITE_EVICTION_BYTES);
            assert_eq!(window.glyph_cache.entries.len(), 2);
        });
        let before_keys = atlas.live_key_count();
        let before_bytes = atlas.live_bytes();
        assert_eq!(atlas.live_counts_by_kind(), (2, 2, 0));
        assert!(before_bytes > 0);

        cx.advance_clock(Duration::from_secs(2));
        assert_eq!(atlas.live_counts_by_kind(), (2, 2, 0));
        cx.advance_clock(Duration::from_secs(2));
        let after_idle_keys = atlas.live_key_count();
        let after_idle_bytes = atlas.live_bytes();
        assert_eq!(atlas.live_counts_by_kind(), (1, 1, 0));
        assert!(after_idle_keys < before_keys);
        assert!(after_idle_bytes < before_bytes);
        cx.update(|window, _| {
            assert_eq!(window.glyph_cache.entries.len(), 1);
            assert_eq!(window.glyph_cache.added_tile_bytes, 0);
        });

        let remove_calls = atlas.remove_where_calls.get();
        let spare_calls = atlas.release_spare_calls.get();
        assert!(spare_calls >= 1);
        cx.advance_clock(Duration::from_secs(60));
        assert_eq!(atlas.remove_where_calls.get(), remove_calls);
        assert_eq!(atlas.release_spare_calls.get(), spare_calls);

        view.update(cx, |view, cx| {
            view.glyph_id = None;
            view.svg_name = None;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(window.glyph_cache.added_tile_bytes, 0);
        });
        cx.advance_clock(Duration::from_secs(2));
        assert_eq!(atlas.live_key_count(), 0);
        assert_eq!(atlas.live_bytes(), 0);
        cx.update(|window, _| {
            assert!(window.glyph_cache.entries.is_empty());
            assert_eq!(window.glyph_cache.entries.capacity(), 0);
            assert!(window.glyph_cache.hot_entries.is_none());
        });

        let remove_calls = atlas.remove_where_calls.get();
        let spare_calls = atlas.release_spare_calls.get();
        cx.advance_clock(Duration::from_secs(60));
        assert_eq!(atlas.remove_where_calls.get(), remove_calls);
        assert_eq!(atlas.release_spare_calls.get(), spare_calls);

        test_cx.quit();
    }

    #[gpui::test]
    fn hidden_window_releases_frame_and_atlas_after_delay_and_redraws_on_show(
        cx: &mut TestAppContext,
    ) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let atlas = Rc::new(MeasuringAtlas::default());
        let root_image = make_test_render_image(1, 32, 32);
        let child_image = make_test_render_image(1, 24, 24);
        let remembered = Rc::new(Cell::new(0usize));
        let (window_handle, mut cx) = {
            let remembered = remembered.clone();
            let atlas = atlas.clone();
            let handle = test_cx.add_window(move |window, cx| {
                window.sprite_atlas = atlas;
                let child = cx.new(|_| SpriteAndImageView {
                    image: Some(child_image),
                    glyph_id: Some(GlyphId(11)),
                    svg_name: Some("child.svg".into()),
                    glyph_size: 16.,
                    cached_child: None,
                    remembered_state: Rc::new(Cell::new(0)),
                });
                SpriteAndImageView {
                    image: Some(root_image),
                    glyph_id: Some(GlyphId(10)),
                    svg_name: Some("root.svg".into()),
                    glyph_size: 18.,
                    cached_child: Some(child),
                    remembered_state: remembered,
                }
            });
            let cx = crate::VisualTestContext::from_window(handle.into(), &test_cx);
            (handle, cx)
        };
        let cx = &mut cx;

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(remembered.get(), 42);
        assert_eq!(atlas.live_counts_by_kind(), (2, 2, 2));
        let before_bytes = atlas.live_bytes();
        assert!(before_bytes > 0);
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.monochrome_sprites.len(), 4);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 2);
            assert!(!window.rendered_frame.painted_images.is_empty());
            assert!(!window.rendered_frame.records.painted_tiles().is_empty());
            assert_eq!(window.image_atlas_cache.resident_tiles.len(), 2);
            assert_eq!(window.glyph_cache.entries.len(), 2);
        });

        let test_window = test_cx.platform().expect_window(window_handle.into());
        test_window.simulate_visibility_change(crate::WindowVisibility::Hidden);

        cx.advance_clock(Duration::from_secs(29));
        assert_eq!(atlas.live_counts_by_kind(), (2, 2, 2));
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.monochrome_sprites.len(), 4);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 2);
        });

        cx.advance_clock(Duration::from_secs(1));
        assert_eq!(atlas.live_key_count(), 0);
        assert_eq!(atlas.live_bytes(), 0);
        assert_eq!(atlas.spare_textures.get(), 0);
        cx.update(|window, _| {
            assert!(window.rendered_frame.scene.monochrome_sprites.is_empty());
            assert!(window.rendered_frame.scene.polychrome_sprites.is_empty());
            assert!(window.rendered_frame.painted_images.is_empty());
            assert!(window.rendered_frame.records.painted_tiles().is_empty());
            assert!(window.image_atlas_cache.resident_tiles.is_empty());
            assert!(window.glyph_cache.entries.is_empty());
            assert!(window.glyph_cache.hot_entries.is_none());
            assert!(!window.invalidator.is_dirty());
        });

        let remove_calls = atlas.remove_where_calls.get();
        let spare_calls = atlas.release_spare_calls.get();
        cx.advance_clock(Duration::from_secs(120));
        assert_eq!(atlas.remove_where_calls.get(), remove_calls);
        assert_eq!(atlas.release_spare_calls.get(), spare_calls);

        test_window.simulate_visibility_change(crate::WindowVisibility::Visible);
        assert!(cx.update(|window, _| window.invalidator.is_dirty()));
        remembered.set(1);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(remembered.get(), 42);
        assert_eq!(atlas.live_counts_by_kind(), (2, 2, 2));
        assert_eq!(atlas.live_bytes(), before_bytes);
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.monochrome_sprites.len(), 4);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 2);
            assert_eq!(window.image_atlas_cache.resident_tiles.len(), 2);
            assert_eq!(window.glyph_cache.entries.len(), 2);
        });

        test_cx.quit();
    }

    #[gpui::test]
    fn showing_window_before_hidden_delay_cancels_release(cx: &mut TestAppContext) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let atlas = Rc::new(MeasuringAtlas::default());
        let image = make_test_render_image(1, 24, 24);
        let handle = test_cx.add_window(|window, _| {
            window.sprite_atlas = atlas.clone();
            SpriteAndImageView {
                image: Some(image.clone()),
                glyph_id: Some(GlyphId(1)),
                svg_name: Some("icon.svg".into()),
                glyph_size: 16.,
                cached_child: None,
                remembered_state: Rc::new(Cell::new(0)),
            }
        });
        let mut cx = crate::VisualTestContext::from_window(handle.into(), &test_cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(atlas.live_counts_by_kind(), (1, 1, 1));

        let test_window = test_cx.platform().expect_window(handle.into());
        test_window.simulate_visibility_change(crate::WindowVisibility::Hidden);
        assert!(cx.update(|window, _| window.hidden_release.is_hidden()));
        cx.advance_clock(Duration::from_secs(20));
        test_window.simulate_visibility_change(crate::WindowVisibility::Visible);
        assert!(cx.update(|window, _| !window.hidden_release.is_hidden()));
        cx.advance_clock(Duration::from_secs(60));

        assert_eq!(atlas.live_counts_by_kind(), (1, 1, 1));
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.monochrome_sprites.len(), 2);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 1);
            assert_eq!(window.image_atlas_cache.resident_tiles.len(), 1);
            assert_eq!(window.glyph_cache.entries.len(), 1);
        });

        test_window.simulate_visibility_change(crate::WindowVisibility::Hidden);
        cx.advance_clock(Duration::from_secs(20));
        test_window.simulate_visibility_change(crate::WindowVisibility::Visible);
        cx.advance_clock(Duration::from_secs(5));
        test_window.simulate_visibility_change(crate::WindowVisibility::Hidden);
        cx.advance_clock(Duration::from_secs(20));
        assert_eq!(atlas.live_counts_by_kind(), (1, 1, 1));
        cx.advance_clock(Duration::from_secs(10));
        assert_eq!(atlas.live_key_count(), 0);
        assert_eq!(atlas.live_bytes(), 0);

        test_cx.quit();
    }

    #[gpui::test]
    fn hidden_release_redraws_if_presentation_requested_before_visibility_restore(
        cx: &mut TestAppContext,
    ) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let atlas = Rc::new(MeasuringAtlas::default());
        let image = make_test_render_image(1, 24, 24);
        let handle = test_cx.add_window(|window, _| {
            window.sprite_atlas = atlas.clone();
            SpriteAndImageView {
                image: Some(image.clone()),
                glyph_id: Some(GlyphId(1)),
                svg_name: Some("icon.svg".into()),
                glyph_size: 16.,
                cached_child: None,
                remembered_state: Rc::new(Cell::new(0)),
            }
        });
        let mut cx = crate::VisualTestContext::from_window(handle.into(), &test_cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let test_window = test_cx.platform().expect_window(handle.into());
        test_window.simulate_visibility_change(crate::WindowVisibility::Hidden);
        cx.advance_clock(Duration::from_secs(30));
        assert_eq!(atlas.live_key_count(), 0);
        assert!(cx.update(|window, _| window.rendered_frame.scene.polychrome_sprites.is_empty()));

        test_window.simulate_frame_request(crate::RequestFrameOptions {
            require_presentation: true,
            ..Default::default()
        });
        assert_eq!(atlas.live_counts_by_kind(), (1, 1, 1));
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.monochrome_sprites.len(), 2);
            assert_eq!(window.rendered_frame.scene.polychrome_sprites.len(), 1);
        });

        test_cx.quit();
    }

    #[gpui::test]
    fn shared_atlas_protects_other_visible_window_during_idle_and_hidden_eviction(
        cx: &mut TestAppContext,
    ) {
        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let shared_atlas = Rc::new(MeasuringAtlas::default());
        let shared_image = make_test_render_image(1, 24, 24);
        let only_a_image = make_test_render_image(1, 32, 32);

        let window_a = test_cx.add_window(|window, _| {
            window.sprite_atlas = shared_atlas.clone();
            SpriteAndImageView {
                image: Some(shared_image.clone()),
                glyph_id: Some(GlyphId(1)),
                svg_name: Some("shared.svg".into()),
                glyph_size: 16.,
                cached_child: None,
                remembered_state: Rc::new(Cell::new(0)),
            }
        });
        let window_b = test_cx.add_window(|window, _| {
            window.sprite_atlas = shared_atlas.clone();
            SpriteAndImageView {
                image: Some(shared_image.clone()),
                glyph_id: Some(GlyphId(3)),
                svg_name: Some("shared.svg".into()),
                glyph_size: 16.,
                cached_child: None,
                remembered_state: Rc::new(Cell::new(0)),
            }
        });

        let view_a = window_a.root(&mut test_cx).unwrap();
        let view_b = window_b.root(&mut test_cx).unwrap();
        let mut cx_a = crate::VisualTestContext::from_window(window_a.into(), &test_cx);
        let mut cx_b = crate::VisualTestContext::from_window(window_b.into(), &test_cx);

        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        view_a.update(&mut cx_a, |view, cx| {
            view.image = Some(only_a_image.clone());
            view.glyph_id = Some(GlyphId(2));
            view.svg_name = Some("only-a.svg".into());
            cx.notify();
        });
        cx_a.update(|window, cx| window.draw(cx).clear(cx));

        cx_a.advance_clock(Duration::from_secs(3));

        cx_b.update(|window, cx| window.draw(cx).clear(cx));
        view_b.update(&mut cx_b, |view, cx| {
            view.glyph_id = Some(GlyphId(1));
            cx.notify();
        });
        cx_b.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(cx_b.update(|window, _| window.glyph_cache.entries.len()), 2);
        assert_eq!(shared_atlas.live_counts_by_kind(), (3, 2, 2));

        cx_a.advance_clock(Duration::from_secs(1));
        assert!(cx_b.update(|window, _| window.has_image_atlas_entry(&shared_image)));
        assert_eq!(shared_atlas.live_counts_by_kind(), (2, 2, 2));
        assert_eq!(cx_b.update(|window, _| window.glyph_cache.entries.len()), 1);

        let platform_a = test_cx.platform().expect_window(window_a.into());
        let platform_b = test_cx.platform().expect_window(window_b.into());
        platform_a.simulate_visibility_change(crate::WindowVisibility::Hidden);
        cx_a.advance_clock(Duration::from_secs(30));

        assert!(!cx_a.update(|window, _| window.has_image_atlas_entry(&only_a_image)));
        assert!(cx_b.update(|window, _| window.has_image_atlas_entry(&shared_image)));
        assert_eq!(shared_atlas.live_counts_by_kind(), (1, 1, 1));

        platform_b.simulate_visibility_change(crate::WindowVisibility::Hidden);
        cx_b.advance_clock(Duration::from_secs(30));
        assert_eq!(shared_atlas.live_key_count(), 0);
        assert_eq!(shared_atlas.live_bytes(), 0);

        test_cx.quit();
    }

    #[gpui::test]
    fn idle_and_hidden_eviction_reclaim_scrolled_workload_footprint(cx: &mut TestAppContext) {
        struct ScrollableChatView {
            glyph_range: std::ops::Range<u32>,
            svg_range: std::ops::Range<usize>,
            images: Vec<Arc<RenderImage>>,
        }

        impl Render for ScrollableChatView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let glyph_range = self.glyph_range.clone();
                let svg_range = self.svg_range.clone();
                let images = self.images.clone();
                canvas(
                    |_, _, _| {},
                    move |_, _, window, cx| {
                        for glyph_id in glyph_range {
                            window
                                .paint_glyph(
                                    point(px(4.), px(20.)),
                                    FontId(1),
                                    GlyphId(glyph_id),
                                    px(16.),
                                    crate::black(),
                                )
                                .unwrap();
                        }
                        for svg_ix in svg_range {
                            let icon = format!(
                                r#"<svg xmlns="http://www.w3.org/2000/svg" id="chat-icon-{svg_ix}" viewBox="0 0 8 8"><path d="M0 0h8v8H0z"/></svg>"#
                            );
                            window
                                .paint_svg(
                                    Bounds::new(point(px(24.), px(0.)), size(px(24.), px(24.))),
                                    SharedString::from(format!("chat-icon-{svg_ix}.svg")),
                                    Some(icon.as_bytes()),
                                    crate::TransformationMatrix::unit(),
                                    crate::black(),
                                    cx,
                                )
                                .unwrap();
                        }
                        for image in images {
                            let bounds = Bounds::new(point(px(60.), px(0.)), size(px(64.), px(64.)));
                            window
                                .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                                .unwrap();
                        }
                    },
                )
                .size_full()
            }
        }

        let text_system = crate::text_system::font_resolution_tests::CountingTextSystem::new(1);
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(Arc::new(text_system))
            .build();
        let atlas = Rc::new(MeasuringAtlas::default());
        let all_images: Vec<_> = (0..4)
            .map(|_| make_test_render_image(1, 256, 256))
            .collect();
        let handle = test_cx.add_window(|window, _| {
            window.sprite_atlas = atlas.clone();
            ScrollableChatView {
                glyph_range: 1..65,
                svg_range: 0..12,
                images: all_images.clone(),
            }
        });
        let view = handle.root(&mut test_cx).unwrap();
        let mut cx = crate::VisualTestContext::from_window(handle.into(), &test_cx);

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let peak_counts = atlas.live_counts_by_kind();
        let peak_keys = atlas.live_key_count();
        let peak_bytes = atlas.live_bytes();
        assert_eq!(peak_counts, (64, 12, 4));
        assert_eq!(peak_keys, 80);

        view.update(&mut cx, |view, cx| {
            view.glyph_range = 1..17;
            view.svg_range = 0..3;
            view.images = vec![all_images[0].clone()];
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.glyph_cache.added_tile_bytes < super::MIN_SPRITE_EVICTION_BYTES);
        });
        assert_eq!(atlas.live_key_count(), peak_keys);
        assert_eq!(atlas.live_bytes(), peak_bytes);

        cx.advance_clock(Duration::from_secs(4));
        let idle_counts = atlas.live_counts_by_kind();
        let idle_keys = atlas.live_key_count();
        let idle_bytes = atlas.live_bytes();
        assert_eq!(idle_counts, (16, 3, 1));
        assert_eq!(idle_keys, 20);
        assert!(idle_bytes * 4 <= peak_bytes);
        cx.update(|window, _| {
            assert_eq!(window.glyph_cache.entries.len(), 16);
            assert_eq!(window.image_atlas_cache.resident_tiles.len(), 1);
        });

        let test_window = test_cx.platform().expect_window(handle.into());
        test_window.simulate_visibility_change(crate::WindowVisibility::Hidden);
        cx.advance_clock(Duration::from_secs(30));
        assert_eq!(atlas.live_counts_by_kind(), (0, 0, 0));
        assert_eq!(atlas.live_key_count(), 0);
        assert_eq!(atlas.live_bytes(), 0);

        test_cx.quit();
    }

    #[derive(Default)]
    struct PackedPageTestBackend {
        storage: crate::AtlasTextureStorage<crate::AtlasPage>,
        uploads: usize,
    }

    impl crate::AtlasBackend for PackedPageTestBackend {
        fn insert(
            &mut self,
            kind: crate::AtlasTextureKind,
            is_image: bool,
            size: crate::Size<DevicePixels>,
            _bytes: &[u8],
        ) -> anyhow::Result<crate::AtlasTile> {
            self.uploads += 1;
            let dedicated = crate::is_dedicated_atlas_size(size);
            if !dedicated
                && let Some(tile) = self.storage[kind]
                    .iter_mut()
                    .rev()
                    .filter(|page| page.can_pack(is_image))
                    .find_map(|page| page.allocate(size))
            {
                return Ok(tile);
            }
            let page_size = if dedicated {
                size
            } else {
                crate::DEFAULT_ATLAS_SIZE
            };
            let mut page = self
                .storage
                .new_page(kind, page_size, dedicated, is_image, false);
            let tile = page
                .allocate(size)
                .ok_or_else(|| anyhow::anyhow!("tile did not fit test page"))?;
            self.storage[kind].insert_at_next_index(page);
            Ok(tile)
        }

        fn remove(&mut self, tile: crate::AtlasTile) {
            let id = tile.texture_id;
            let Some(page) = self.storage.get_mut(id) else {
                return;
            };
            page.deallocate(tile.tile_id, tile.bounds.size);
            if page.is_unreferenced() {
                self.storage.remove_slot(id);
            }
        }

        fn texture_bytes(&self, texture_id: crate::AtlasTextureId) -> usize {
            self.storage.get(texture_id).map_or(0, |page| {
                crate::atlas_texture_byte_size(texture_id.kind, page.size())
            })
        }

        fn sparse_packed_textures(
            &self,
            can_evict: &mut dyn FnMut(crate::AtlasTextureId) -> bool,
        ) -> Vec<crate::AtlasTextureId> {
            self.storage.sparse_packed_textures(|page| page, can_evict)
        }
    }

    #[derive(Default)]
    struct PackedPageTestAtlas {
        state: crate::SharedAtlas<PackedPageTestBackend>,
    }

    impl PackedPageTestAtlas {
        fn live_packed_pages(&self, kind: crate::AtlasTextureKind) -> usize {
            self.state.borrow().backend.storage[kind]
                .iter()
                .filter(|page| !page.dedicated)
                .count()
        }

        fn live_packed_bytes(&self, kind: crate::AtlasTextureKind) -> usize {
            self.state.borrow().backend.storage[kind]
                .iter()
                .filter(|page| !page.dedicated)
                .map(|page| crate::atlas_texture_byte_size(kind, page.size()))
                .sum()
        }

        fn upload_count(&self) -> usize {
            self.state.borrow().backend.uploads
        }

        fn live_tile_count(&self, kind: crate::AtlasTextureKind) -> u32 {
            self.state.borrow().backend.storage[kind]
                .iter()
                .map(|page| page.allocated_tiles())
                .sum()
        }

        fn texture_for_image(&self, image: &RenderImage) -> Option<crate::AtlasTextureId> {
            let key = AtlasKey::from(crate::RenderImageParams {
                image_id: image.id,
                frame_index: 0,
            });
            self.get_or_insert_with(key, &mut || Ok(None))
                .ok()
                .flatten()
                .map(|tile| tile.texture_id)
        }
    }

    crate::delegate_platform_atlas!(
        PackedPageTestAtlas,
        state,
        fn contains(&self, key: &AtlasKey) -> bool {
            self.state.borrow().contains(key)
        }
    );

    struct MultiImageView {
        images: Vec<Arc<RenderImage>>,
        cached_child: Option<Entity<CachedImageChild>>,
    }

    impl Render for MultiImageView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let images = self.images.clone();
            div()
                .size_full()
                .child(
                    canvas(
                        |_, _, _| {},
                        move |_, _, window, _| {
                            for image in images {
                                let bounds =
                                    Bounds::new(point(px(0.), px(0.)), size(px(64.), px(64.)));
                                window
                                    .paint_image(
                                        bounds,
                                        bounds,
                                        Corners::default(),
                                        image,
                                        0,
                                        false,
                                    )
                                    .unwrap();
                            }
                        },
                    )
                    .size(px(64.)),
                )
                .when_some(self.cached_child.clone(), |element, child| {
                    element.child(child.cached(crate::StyleRefinement::default().size(px(32.))))
                })
        }
    }

    #[gpui::test]
    fn idle_compaction_reclaims_fragmented_packed_pages_once_without_looping(
        cx: &mut TestAppContext,
    ) {
        let atlas = Rc::new(PackedPageTestAtlas::default());
        let all_images: Vec<_> = (0..64)
            .map(|_| make_test_render_image(1, 256, 256))
            .collect();

        let (view, ref mut cx) = cx.add_window_view(|window, _| {
            window.sprite_atlas = atlas.clone();
            MultiImageView {
                images: all_images.clone(),
                cached_child: None,
            }
        });
        let cx: &mut crate::VisualTestContext = cx;

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            4
        );
        assert_eq!(
            atlas.live_packed_bytes(crate::AtlasTextureKind::Polychrome),
            16 * 1024 * 1024
        );

        // Keep exactly 1 surviving image on each of the 4 packed pages.
        let mut by_page =
            gpui_util::collections::FxHashMap::<crate::AtlasTextureId, Arc<RenderImage>>::default();
        for image in &all_images {
            let texture = atlas.texture_for_image(image).expect("image uploaded");
            by_page.entry(texture).or_insert_with(|| image.clone());
        }
        assert_eq!(by_page.len(), 4);
        let survivors: Vec<_> = by_page.into_values().collect();

        view.update(cx, |view, cx| {
            view.images = survivors.clone();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            4
        );

        // After a quiet idle interval, idle eviction removes the 60 inactive images, detects
        // 4 fragmented sparse pages, reclaims them, and requests one redraw to repack the 4
        // surviving images.
        cx.advance_clock(Duration::from_secs(4));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            0
        );
        assert!(cx.update(|window, _| window.invalidator.is_dirty()));

        // That single redraw repacks all 4 surviving images into 1 page (16 MiB -> 4 MiB).
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            1
        );
        assert_eq!(
            atlas.live_packed_bytes(crate::AtlasTextureKind::Polychrome),
            4 * 1024 * 1024
        );
        for image in &survivors {
            assert!(cx.update(|window, _| window.has_image_atlas_entry(image)));
        }

        // Subsequent idle ticks must NOT request any redraw or re-upload any tile.
        let uploads_after_compaction = atlas.upload_count();
        cx.update(|window, _| {
            window.invalidator.set_dirty(
                false,
                #[cfg(feature = "profiler")]
                || window.window_profiler.now(),
            );
        });
        cx.advance_clock(Duration::from_secs(4));
        assert!(!cx.update(|window, _| window.invalidator.is_dirty()));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            1
        );
        assert_eq!(atlas.upload_count(), uploads_after_compaction);

        cx.advance_clock(Duration::from_secs(10));
        assert!(!cx.update(|window, _| window.invalidator.is_dirty()));
        assert_eq!(atlas.upload_count(), uploads_after_compaction);
    }

    #[gpui::test]
    fn idle_compaction_skips_sparse_pages_with_dropped_images(cx: &mut TestAppContext) {
        let atlas = Rc::new(PackedPageTestAtlas::default());
        let all_images: Vec<_> = (0..48)
            .map(|_| make_test_render_image(1, 256, 256))
            .collect();
        let child_renders = Rc::new(Cell::new(0usize));

        let (view, ref mut cx) = cx.add_window_view(|window, cx| {
            window.sprite_atlas = atlas.clone();
            let cached_child = cx.new(|_| CachedImageChild {
                image: None,
                render_count: child_renders.clone(),
            });
            MultiImageView {
                images: all_images.clone(),
                cached_child: Some(cached_child),
            }
        });
        let cx: &mut crate::VisualTestContext = cx;

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            3
        );

        // Pick 1 surviving image from each of the 3 pages.
        let mut by_page =
            gpui_util::collections::FxHashMap::<crate::AtlasTextureId, Arc<RenderImage>>::default();
        for image in &all_images {
            let texture = atlas.texture_for_image(image).expect("image uploaded");
            by_page.entry(texture).or_insert_with(|| image.clone());
        }
        assert_eq!(by_page.len(), 3);
        let mut survivors: Vec<_> = by_page.into_iter().collect();
        survivors.sort_by_key(|(id, _)| id.index);
        let (_dropped_page_id, dropped_image) = survivors.remove(0);
        let dropped_image_id = dropped_image.id;
        let live_survivors: Vec<_> = survivors.into_iter().map(|(_, img)| img).collect();

        // Pin `dropped_image` in a cached child view, then drop every Arc<RenderImage> handle
        // while keeping the cached child's recorded paint intact.
        let cached_child = view.read_with(cx, |view, _| view.cached_child.clone().unwrap());
        cached_child.update(cx, |child, cx| {
            child.image = Some(dropped_image);
            cx.notify();
        });
        view.update(cx, |view, cx| {
            view.images = live_survivors.clone();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        drop(all_images);
        // Remove the last Arc<RenderImage> from the child WITHOUT notifying it so its cached
        // paint record still references the dropped tile on `dropped_page_id`.
        cached_child.update(cx, |child, _| {
            child.image = None;
        });

        // Idle fires: the page holding the dropped image MUST be preserved while the other 2
        // sparse pages are reclaimed for compaction.
        cx.advance_clock(Duration::from_secs(4));
        assert!(cx.update(|window, _| window.has_image_frame_atlas_entry(dropped_image_id, 0)));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            1
        );
        assert_eq!(
            atlas.live_tile_count(crate::AtlasTextureKind::Polychrome),
            1
        );
        assert!(cx.update(|window, _| window.invalidator.is_dirty()));

        // One redraw repacks the 2 live survivors into 1 fresh page (and full_refresh re-renders
        // the cached child without the dropped image, releasing the old page).
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            1
        );
        for image in &live_survivors {
            assert!(cx.update(|window, _| window.has_image_atlas_entry(image)));
        }
    }

    #[gpui::test]
    fn idle_compaction_skips_sparse_pages_referenced_by_hidden_sharing_window(
        cx: &mut TestAppContext,
    ) {
        let mut test_cx = cx.new_app_builder().build();
        let shared_atlas = Rc::new(PackedPageTestAtlas::default());
        let all_images: Vec<_> = (0..32)
            .map(|_| make_test_render_image(1, 256, 256))
            .collect();

        let window_a = test_cx.add_window(|window, _| {
            window.sprite_atlas = shared_atlas.clone();
            MultiImageView {
                images: all_images.clone(),
                cached_child: None,
            }
        });
        let view_a = window_a.root(&mut test_cx).unwrap();
        let mut cx_a = crate::VisualTestContext::from_window(window_a.into(), &test_cx);
        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            shared_atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            2
        );

        let mut by_page =
            gpui_util::collections::FxHashMap::<crate::AtlasTextureId, Arc<RenderImage>>::default();
        for image in &all_images {
            let texture = shared_atlas
                .texture_for_image(image)
                .expect("image uploaded");
            by_page.entry(texture).or_insert_with(|| image.clone());
        }
        assert_eq!(by_page.len(), 2);
        let mut survivors: Vec<_> = by_page.into_values().collect();
        let shared_survivor = survivors[0].clone();
        let only_a_survivor = survivors.pop().unwrap();

        let window_b = test_cx.add_window(|window, _| {
            window.sprite_atlas = shared_atlas.clone();
            MultiImageView {
                images: vec![shared_survivor.clone()],
                cached_child: None,
            }
        });
        let mut cx_b = crate::VisualTestContext::from_window(window_b.into(), &test_cx);
        cx_b.update(|window, cx| window.draw(cx).clear(cx));

        view_a.update(&mut cx_a, |view, cx| {
            view.images = vec![shared_survivor.clone(), only_a_survivor.clone()];
            cx.notify();
        });
        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        cx_a.update(|window, _| {
            window.invalidator.set_dirty(
                false,
                #[cfg(feature = "profiler")]
                || window.window_profiler.now(),
            );
        });

        // Hide window B: during its 30s grace period it still references `shared_survivor`'s page.
        let platform_b = test_cx.platform().expect_window(window_b.into());
        platform_b.simulate_visibility_change(crate::WindowVisibility::Hidden);

        // Idle on window A evicts the 30 inactive images (32 -> 2 tiles), leaving 2 sparse pages,
        // but must NOT reclaim the page referenced by hidden window B (and thus cannot compact a
        // single remaining sparse page).
        cx_a.advance_clock(Duration::from_secs(4));
        assert_eq!(
            shared_atlas.live_tile_count(crate::AtlasTextureKind::Polychrome),
            2
        );
        assert_eq!(
            shared_atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            2
        );
        assert!(!cx_a.update(|window, _| window.invalidator.is_dirty()));
        assert!(cx_a.update(|window, _| window.has_image_atlas_entry(&shared_survivor)));
        assert!(cx_a.update(|window, _| window.has_image_atlas_entry(&only_a_survivor)));

        // After window B's 30s hidden release runs, its references are cleared and window A can
        // compact both sparse pages into 1 page on its next idle tick.
        cx_a.advance_clock(Duration::from_secs(30));
        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        cx_a.advance_clock(Duration::from_secs(2));
        assert_eq!(
            shared_atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            0
        );
        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            shared_atlas.live_packed_pages(crate::AtlasTextureKind::Polychrome),
            1
        );

        test_cx.quit();
    }

    #[gpui::test]
    fn idle_compaction_does_not_loop_on_clipped_svgs(cx: &mut TestAppContext) {
        struct Icons;

        impl Render for Icons {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                canvas(
                    |_, _, _| (),
                    |_, _, window, cx| {
                        let side = px(120. / window.scale_factor());
                        for i in 0..17 {
                            let icon = format!(
                                r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="{}" height="32"/></svg>"#,
                                i + 1
                            );
                            let x = if i % 16 == 0 { px(0.) } else { px(-500.) };
                            window
                                .paint_svg(
                                    Bounds::new(point(x, px(0.)), size(side, side)),
                                    "icon.svg".into(),
                                    Some(icon.as_bytes()),
                                    crate::TransformationMatrix::unit(),
                                    crate::white(),
                                    cx,
                                )
                                .unwrap();
                        }
                    },
                )
                .size_full()
            }
        }

        let atlas = Rc::new(PackedPageTestAtlas::default());
        let (_, ref mut cx) = cx.add_window_view(|window, _| {
            window.sprite_atlas = atlas.clone();
            Icons
        });
        let cx: &mut crate::VisualTestContext = cx;
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            atlas.live_packed_pages(crate::AtlasTextureKind::Monochrome),
            2
        );
        assert_eq!(
            cx.update(|window, _| window.rendered_frame.scene.monochrome_sprites.len()),
            2
        );
        cx.advance_clock(Duration::from_secs(4));
        assert!(cx.update(|window, _| window.invalidator.is_dirty()));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(!cx.update(|window, _| window.invalidator.is_dirty()));
        cx.advance_clock(Duration::from_secs(4));
        assert!(
            !cx.update(|window, _| window.invalidator.is_dirty()),
            "compaction scheduled a second redraw"
        );
        assert_eq!(
            atlas.live_tile_count(crate::AtlasTextureKind::Monochrome),
            2
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.advance_clock(Duration::from_secs(4));
        assert!(cx.update(|window, _| window.invalidator.is_dirty()));
    }

    #[gpui::test]
    fn idle_and_hidden_text_cache_eviction_are_multi_window_safe(cx: &mut TestAppContext) {
        struct ChatTextView {
            lines: Vec<SharedString>,
        }

        impl Render for ChatTextView {
            fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let run_font = crate::font("Test");
                for line in &self.lines {
                    let run = crate::TextRun {
                        len: line.len(),
                        font: run_font.clone(),
                        color: crate::black(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    let _ = window.text_system().shape_text(
                        line.clone(),
                        px(15.),
                        &[run],
                        Some(px(200.)),
                        None,
                    );
                }
                div().size(px(200.)).children(self.lines.iter().cloned())
            }
        }

        let platform_text =
            Arc::new(crate::text_system::font_resolution_tests::CountingTextSystem::new(1));
        let mut test_cx = cx
            .new_app_builder()
            .with_text_system(platform_text.clone())
            .build();

        let make_lines = |prefix: &str, count: usize| -> Vec<SharedString> {
            (0..count)
                .map(|i| SharedString::from(format!("{prefix} message {i} with sample text")))
                .collect()
        };

        let window_a = test_cx.add_window(|_, _| ChatTextView {
            lines: make_lines("alpha", 120),
        });
        let window_b = test_cx.add_window(|_, _| ChatTextView {
            lines: make_lines("beta", 40),
        });
        let view_a = window_a.root(&mut test_cx).unwrap();
        let mut cx_a = crate::VisualTestContext::from_window(window_a.into(), &test_cx);
        let mut cx_b = crate::VisualTestContext::from_window(window_b.into(), &test_cx);

        // Draw window A with 120 lines then shrink to 4 lines so its cache has excess capacity.
        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        view_a.update(&mut cx_a, |view, cx| {
            view.lines = make_lines("alpha-now", 4);
            cx.notify();
        });
        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        let a_before_idle = cx_a.update(|window, _| window.text_system().line_layout_cache_stats());
        assert!(a_before_idle.lines_capacity >= 120);
        assert!(
            a_before_idle
                .lines_current_capacity
                .max(a_before_idle.lines_previous_capacity)
                >= 120
        );

        // First 2 s tick observes that a second frame drew and arms the quiet 2 s countdown (fires at t=4 s).
        cx_a.advance_clock(Duration::from_secs(2));
        // Advance to t=3 s and draw window B so window B's 2 s idle timer stays active until t=5 s.
        cx_a.advance_clock(Duration::from_secs(1));
        cx_b.update(|window, cx| window.draw(cx).clear(cx));

        // Advance to t=4.5 s: window A becomes idle at t=4 s while window B is still active until t=5 s.
        // Window A must trim its own LineLayoutCache WITHOUT trimming shared caches yet.
        cx_a.advance_clock(Duration::from_millis(1500));
        let a_after_idle = cx_a.update(|window, _| window.text_system().line_layout_cache_stats());
        assert_eq!(a_after_idle.lines_current_capacity, 0);
        assert!(a_after_idle.lines_previous_capacity < 64);
        assert!(a_after_idle.lines_capacity < 64);
        assert!(a_after_idle.lines_len >= 4);
        assert!(
            platform_text.trim_calls.lock().is_empty(),
            "shared text caches must not be trimmed while another visible window is active"
        );

        // Advance to t=5.5 s: window B settles idle at t=5 s, so shared caches now trim with Idle.
        cx_b.advance_clock(Duration::from_secs(1));
        assert_eq!(
            *platform_text.trim_calls.lock(),
            vec![TextCacheTrimMode::Idle]
        );

        // Populate shared raster_bounds and wrapper_pool before testing hidden release.
        cx_a.update(|window, _| {
            let _ = window.text_system().raster_bounds(&RenderGlyphParams {
                font_id: FontId(1),
                glyph_id: GlyphId(42),
                font_size: px(15.),
                subpixel_variant: Point::default(),
                scale_factor: 1.,
                is_emoji: false,
                subpixel_rendering: false,
                dilation: 0,
            });
            let _wrapper = window
                .text_system()
                .line_wrapper(crate::font("Test"), px(15.));
        });
        assert!(cx_a.update(|window, _| window.text_system().has_trimmable_caches()));
        platform_text.trim_calls.lock().clear();

        // Hide window A while window B remains visible: A's LineLayoutCache is cleared completely,
        // B's stays intact, and shared caches are NOT cleared with Hidden.
        let platform_a = test_cx.platform().expect_window(window_a.into());
        let platform_b = test_cx.platform().expect_window(window_b.into());
        platform_a.simulate_visibility_change(WindowVisibility::Hidden);
        cx_a.advance_clock(Duration::from_secs(30));

        let a_hidden = cx_a.update(|window, _| window.text_system().line_layout_cache_stats());
        assert_eq!(a_hidden.lines_len, 0);
        assert_eq!(a_hidden.lines_capacity, 0);
        assert_eq!(a_hidden.lines_previous_len, 0);
        assert_eq!(a_hidden.lines_previous_capacity, 0);
        assert_eq!(a_hidden.wrapped_len, 0);
        assert_eq!(a_hidden.wrapped_capacity, 0);
        assert_eq!(a_hidden.retained_bytes, 0);

        let b_still_visible =
            cx_b.update(|window, _| window.text_system().line_layout_cache_stats());
        assert!(b_still_visible.lines_len >= 40);
        assert!(
            platform_text.trim_calls.lock().is_empty(),
            "hiding window A while window B is visible must not clear shared text caches"
        );

        // Hide the last visible window (window B): both B's cache and shared caches release.
        platform_b.simulate_visibility_change(WindowVisibility::Hidden);
        cx_b.advance_clock(Duration::from_secs(30));
        let b_hidden = cx_b.update(|window, _| window.text_system().line_layout_cache_stats());
        assert_eq!(b_hidden.lines_len, 0);
        assert_eq!(b_hidden.lines_capacity, 0);
        assert_eq!(b_hidden.wrapped_len, 0);
        assert_eq!(b_hidden.retained_bytes, 0);
        assert_eq!(
            *platform_text.trim_calls.lock(),
            vec![TextCacheTrimMode::Hidden]
        );
        assert!(!cx_b.update(|window, _| window.text_system().has_trimmable_caches()));

        // Unhide window A and draw again: must re-shape cleanly without panics.
        platform_a.simulate_visibility_change(WindowVisibility::Visible);
        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        let a_restored = cx_a.update(|window, _| window.text_system().line_layout_cache_stats());
        assert!(a_restored.lines_len >= 4);
        assert!(a_restored.wrapped_len >= 4);

        test_cx.quit();
    }

    #[gpui::test]
    fn hidden_and_idle_release_layout_frame_dispatch_and_arenas(cx: &mut TestAppContext) {
        use crate::{
            App, Element, ElementId, EventEmitter, FocusHandle, GlobalElementId,
            InspectorElementId, InteractiveElement as _, LayoutId, StatefulInteractiveElement as _,
            deferred,
        };

        crate::actions!(hidden_trim_test, [HiddenTrimPing]);

        struct BigEvent([u8; 64 * 1024]);
        struct StatefulCounterElement {
            observed: Rc<Cell<usize>>,
        }

        impl Element for StatefulCounterElement {
            type RequestLayoutState = ();
            type PrepaintState = ();

            fn id(&self) -> Option<ElementId> {
                Some(ElementId::Name("stateful-counter".into()))
            }

            fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
                None
            }

            fn request_layout(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                window: &mut Window,
                cx: &mut App,
            ) -> (LayoutId, ()) {
                (window.request_layout(crate::Style::default(), [], cx), ())
            }

            fn prepaint(
                &mut self,
                global_id: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                window: &mut Window,
                _: &mut App,
            ) {
                let value =
                    window.with_element_state(global_id.unwrap(), |state: Option<usize>, _| {
                        match state {
                            Some(existing) => (existing, existing),
                            None => (0, 77),
                        }
                    });
                self.observed.set(value);
            }

            fn paint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                _: &mut (),
                _: &mut Window,
                _: &mut App,
            ) {
            }
        }

        struct CachedLeaf;
        impl Render for CachedLeaf {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("cached-leaf")
                    .size(px(24.))
                    .cursor_pointer()
                    .on_click(|_, _, _| {})
            }
        }

        struct HeavyLayoutView {
            item_count: usize,
            focus_handle: FocusHandle,
            action_hits: Rc<Cell<usize>>,
            observed_state: Rc<Cell<usize>>,
            cached_leaf: Entity<CachedLeaf>,
        }

        impl EventEmitter<BigEvent> for HeavyLayoutView {}

        impl Render for HeavyLayoutView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let hits = self.action_hits.clone();
                div()
                    .id("heavy-root")
                    .flex()
                    .flex_wrap()
                    .size_full()
                    .track_focus(&self.focus_handle)
                    .on_action(move |_: &HiddenTrimPing, _, _| {
                        hits.set(hits.get() + 1);
                    })
                    .child(StatefulCounterElement {
                        observed: self.observed_state.clone(),
                    })
                    .child(
                        self.cached_leaf
                            .clone()
                            .cached(crate::StyleRefinement::default().size(px(24.))),
                    )
                    .child(deferred(
                        div()
                            .id("deferred-overlay")
                            .size(px(16.))
                            .on_click(|_, _, _| {}),
                    ))
                    .children((0..self.item_count).map(|index| {
                        div()
                            .id(index)
                            .size(px(4.))
                            .cursor_pointer()
                            .on_click(|_, _, _| {})
                            .on_action(|_: &HiddenTrimPing, _, _| {})
                    }))
            }
        }

        let action_hits = Rc::new(Cell::new(0usize));
        let observed_state = Rc::new(Cell::new(0usize));
        let mut test_cx = cx.new_app_builder().build();
        let handle = test_cx.add_window(|window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle, cx);
            let cached_leaf = cx.new(|_| CachedLeaf);
            HeavyLayoutView {
                item_count: 1_800,
                focus_handle,
                action_hits: action_hits.clone(),
                observed_state: observed_state.clone(),
                cached_leaf,
            }
        });
        let view = handle.root(&mut test_cx).unwrap();
        let focus_handle = view.read_with(&test_cx, |view, _| view.focus_handle.clone());
        let mut cx = crate::VisualTestContext::from_window(handle.into(), &test_cx);

        let _event_sub = test_cx.update(|cx| {
            cx.subscribe(&view, |_, event: &BigEvent, _| {
                assert!(event.0.iter().all(|&byte| byte == 9));
            })
        });
        view.update(&mut cx, |_, cx| {
            cx.emit(BigEvent([9u8; 64 * 1024]));
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let (
            peak_layout_nodes,
            peak_layout_cap,
            peak_layout_aux,
            peak_records,
            peak_dispatch,
            peak_deferred_cap,
            peak_elem_arena_bytes,
            peak_elem_arena_chunks,
            peak_event_arena_bytes,
        ) = cx.update(|window, cx| {
            (
                window.layout_node_count(),
                window.layout_node_capacity(),
                window.layout_aux_allocated_bytes(),
                window.rendered_frame.records.memory_stats(),
                window.rendered_frame.dispatch_tree.memory_stats(),
                window.rendered_frame.deferred_draws.capacity(),
                cx.element_arena.borrow().capacity(),
                cx.element_arena.borrow().chunk_count(),
                cx.event_arena_capacity(),
            )
        });
        assert_eq!(observed_state.get(), 77);
        assert!(peak_layout_nodes >= 1_800);
        assert!(peak_layout_cap >= 1_800);
        assert!(peak_layout_aux > 0);
        assert!(peak_records.hitboxes_capacity >= 1_800);
        assert!(peak_records.mouse_listeners_capacity >= 1_800);
        assert!(peak_records.layout_scopes_capacity >= 1_800);
        assert!(peak_dispatch.nodes_capacity >= 1_800);
        assert!(peak_deferred_cap > 0);
        assert!(
            peak_elem_arena_chunks >= 2,
            "expected multi-chunk element arena burst, got {peak_elem_arena_chunks} chunks ({peak_elem_arena_bytes} B)"
        );
        assert!(peak_event_arena_bytes > 16 * 1024);

        view.update(&mut cx, |view, cx| {
            view.item_count = 4;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.advance_clock(Duration::from_secs(4));
        cx.update(|_, cx| {
            assert_eq!(
                cx.element_arena.borrow().chunk_count(),
                1,
                "idle trim should retain 1 warm element_arena chunk"
            );
            assert_eq!(cx.element_arena.borrow().capacity(), 1024 * 1024);
            assert!(
                cx.event_arena_capacity() <= 16 * 1024,
                "idle trim should release oversized event_arena chunk, got {}",
                cx.event_arena_capacity()
            );
        });

        let platform_window = test_cx.platform().expect_window(handle.into());
        platform_window.simulate_visibility_change(WindowVisibility::Hidden);
        cx.advance_clock(Duration::from_secs(30));

        cx.update(|window, cx| {
            assert_eq!(window.layout_node_count(), 0);
            assert_eq!(window.layout_node_capacity(), 0);
            assert_eq!(window.layout_aux_allocated_bytes(), 0);

            let records = window.rendered_frame.records.memory_stats();
            assert_eq!(records.hitboxes_capacity, 0);
            assert_eq!(records.mouse_listeners_capacity, 0);
            assert_eq!(records.layout_scopes_capacity, 0);
            assert_eq!(records.paint_children_capacity, 0);
            assert_eq!(records.sparse_transient_entries, 0);
            assert_eq!(records.sparse_transient_capacity, 0);
            assert_eq!(records.pool_len, 0);
            assert_eq!(window.rendered_frame.deferred_draws.capacity(), 0);
            assert_eq!(window.rendered_frame.active_deferred_draws.capacity(), 0);
            assert_eq!(window.rendered_frame.window_control_hitboxes.capacity(), 0);

            let dispatch = window.rendered_frame.dispatch_tree.memory_stats();
            assert!(
                dispatch.nodes_capacity < peak_dispatch.nodes_capacity / 4,
                "expected hidden dispatch nodes_capacity to shrink from {}, got {}",
                peak_dispatch.nodes_capacity,
                dispatch.nodes_capacity
            );
            assert_eq!(dispatch.pending_updates_capacity, 0);
            assert_eq!(dispatch.stacks_capacity, 0);
            assert!(focus_handle.is_focused(window));
            assert!(focus_handle.is_rendered(window));

            assert!(window.rendered_frame.element_states.len() >= 1);

            assert_eq!(cx.element_arena.borrow().chunk_count(), 0);
            assert_eq!(cx.element_arena.borrow().capacity(), 0);
            assert_eq!(cx.element_arena.borrow().elements_capacity(), 0);
            assert_eq!(cx.event_arena_chunk_count(), 0);
            assert_eq!(cx.event_arena_capacity(), 0);

            focus_handle.dispatch_action(&HiddenTrimPing, window, cx);
        });
        assert_eq!(action_hits.get(), 1);

        observed_state.set(0);
        platform_window.simulate_visibility_change(WindowVisibility::Visible);
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(observed_state.get(), 77);
            assert!(window.layout_node_count() > 0);
            let records = window.rendered_frame.records.memory_stats();
            assert!(records.hitboxes_capacity > 0);
            assert!(records.mouse_listeners_capacity > 0);
            assert!(focus_handle.is_focused(window));
            let _ = window.rendered_frame.oracle_snapshot();
            focus_handle.dispatch_action(&HiddenTrimPing, window, cx);
        });
        assert_eq!(action_hits.get(), 2);

        test_cx.quit();
    }

    #[gpui::test]
    fn multi_window_arena_and_hidden_layout_trim_isolation(cx: &mut TestAppContext) {
        use crate::{InteractiveElement as _, StatefulInteractiveElement as _};

        struct GridView {
            count: usize,
        }

        impl Render for GridView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("grid-root")
                    .flex()
                    .flex_wrap()
                    .size_full()
                    .children((0..self.count).map(|index| {
                        div()
                            .id(index)
                            .size(px(4.))
                            .cursor_pointer()
                            .on_click(|_, _, _| {})
                    }))
            }
        }

        let mut test_cx = cx.new_app_builder().build();
        let window_a = test_cx.add_window(|_, _| GridView { count: 1_800 });
        let window_b = test_cx.add_window(|_, _| GridView { count: 64 });
        let mut cx_a = crate::VisualTestContext::from_window(window_a.into(), &test_cx);
        let mut cx_b = crate::VisualTestContext::from_window(window_b.into(), &test_cx);

        cx_a.update(|window, cx| window.draw(cx).clear(cx));
        let peak_chunks = cx_a.update(|_, cx| cx.element_arena.borrow().chunk_count());
        assert!(
            peak_chunks >= 2,
            "expected multi-chunk spike, got {peak_chunks}"
        );

        cx_a.advance_clock(Duration::from_secs(2));
        cx_a.advance_clock(Duration::from_secs(1));
        cx_b.update(|window, cx| window.draw(cx).clear(cx));

        cx_a.advance_clock(Duration::from_millis(1_500));
        assert_eq!(
            cx_a.update(|_, cx| cx.element_arena.borrow().chunk_count()),
            peak_chunks,
            "shared element_arena must not trim while another visible window is active"
        );

        cx_b.advance_clock(Duration::from_secs(1));
        assert_eq!(
            cx_b.update(|_, cx| cx.element_arena.borrow().chunk_count()),
            1
        );

        let platform_a = test_cx.platform().expect_window(window_a.into());
        let platform_b = test_cx.platform().expect_window(window_b.into());
        platform_a.simulate_visibility_change(WindowVisibility::Hidden);
        cx_a.advance_clock(Duration::from_secs(30));

        cx_a.update(|window, cx| {
            assert_eq!(window.layout_node_count(), 0);
            assert_eq!(window.layout_node_capacity(), 0);
            assert_eq!(window.layout_aux_allocated_bytes(), 0);
            let records = window.rendered_frame.records.memory_stats();
            assert_eq!(records.hitboxes_capacity, 0);
            assert_eq!(records.mouse_listeners_capacity, 0);
            assert_eq!(records.layout_scopes_capacity, 0);
            assert_eq!(
                cx.element_arena.borrow().chunk_count(),
                1,
                "hiding window A while window B is visible must keep warm shared arena chunk"
            );
        });
        cx_b.update(|window, _| {
            assert!(window.layout_node_count() >= 64);
            let records = window.rendered_frame.records.memory_stats();
            assert!(records.hitboxes_capacity >= 64);
            assert!(records.mouse_listeners_capacity >= 64);
        });

        platform_b.simulate_visibility_change(WindowVisibility::Hidden);
        cx_b.advance_clock(Duration::from_secs(30));
        cx_b.update(|window, cx| {
            assert_eq!(window.layout_node_count(), 0);
            assert_eq!(window.layout_node_capacity(), 0);
            assert_eq!(window.layout_aux_allocated_bytes(), 0);
            let records = window.rendered_frame.records.memory_stats();
            assert_eq!(records.hitboxes_capacity, 0);
            assert_eq!(records.mouse_listeners_capacity, 0);
            assert_eq!(cx.element_arena.borrow().chunk_count(), 0);
            assert_eq!(cx.element_arena.borrow().capacity(), 0);
        });

        platform_a.simulate_visibility_change(WindowVisibility::Visible);
        cx_a.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.layout_node_count() >= 1_800);
            assert!(
                window
                    .rendered_frame
                    .records
                    .memory_stats()
                    .hitboxes_capacity
                    >= 1_800
            );
            assert!(cx.element_arena.borrow().chunk_count() >= 2);
        });

        test_cx.quit();
    }

    #[gpui::test]
    fn resident_image_cache_skips_atlas_lookup_until_eviction_or_clear(cx: &mut TestAppContext) {
        let image = make_test_render_image(1, 16, 16);
        let params = crate::RenderImageParams {
            image_id: image.id,
            frame_index: 0,
        };
        let key = super::ImageTileKey::Frame(params);
        let window = cx.add_window(|_, _| crate::Empty);

        window
            .update(cx, |_, window, _| {
                let atlas = window.sprite_atlas.clone();
                let tile = atlas
                    .get_or_insert_with(params.into(), &mut || {
                        Ok(Some((
                            size(DevicePixels(16), DevicePixels(16)),
                            Cow::Owned(vec![255u8; 16 * 16 * 4]),
                        )))
                    })
                    .unwrap()
                    .unwrap();
                let mut cache =
                    super::WindowImageAtlasCache::new(super::MAX_INACTIVE_IMAGE_ATLAS_BYTES);
                cache.record_tile(&image, key, params, atlas.as_ref(), tile);

                let gen0 = atlas
                    .images_generation()
                    .expect("test atlas backed by SharedAtlas exposes images_generation");
                assert_eq!(cache.cached_tile(key, gen0, true), Some((tile, false)));
                assert_eq!(cache.cached_tile(key, gen0, true), Some((tile, true)));

                atlas.remove(&params.into());
                let gen1 = atlas.images_generation().expect("generation after remove");
                assert_ne!(gen1, gen0);
                assert_eq!(cache.cached_tile(key, gen1, true), None);
            })
            .unwrap();
    }

    #[gpui::test]
    fn resident_image_cache_hits_across_frames_and_invalidates_on_svg_removal(
        cx: &mut TestAppContext,
    ) {
        let image = make_test_render_image(1, 16, 16);
        let params = crate::RenderImageParams {
            image_id: crate::ImageId::next(),
            frame_index: 0,
        };
        let svg_key = super::ImageTileKey::Svg(super::SvgRasterKey {
            image_id: image.id,
            size: size(DevicePixels(16), DevicePixels(16)),
        });
        let window = cx.add_window(|_, _| crate::Empty);

        window
            .update(cx, |_, window, _| {
                let atlas = window.sprite_atlas.clone();
                let tile = atlas
                    .get_or_insert_with(params.into(), &mut || {
                        Ok(Some((
                            size(DevicePixels(16), DevicePixels(16)),
                            Cow::Owned(vec![255u8; 16 * 16 * 4]),
                        )))
                    })
                    .unwrap()
                    .unwrap();
                let mut cache =
                    super::WindowImageAtlasCache::new(super::MAX_INACTIVE_IMAGE_ATLAS_BYTES);
                cache.record_tile(&image, svg_key, params, atlas.as_ref(), tile);

                let gen0 = atlas
                    .images_generation()
                    .expect("test atlas exposes images_generation");
                assert_eq!(cache.cached_tile(svg_key, gen0, true), Some((tile, false)));
                assert_eq!(cache.cached_tile(svg_key, gen0, true), Some((tile, true)));
                assert_eq!(cache.cached_tile(svg_key, gen0, false), Some((tile, false)));

                cache.finish_frame(atlas.as_ref(), &[svg_key]);
                assert_eq!(cache.cached_tile(svg_key, gen0, true), Some((tile, false)));
                assert_eq!(cache.cached_tile(svg_key, gen0, true), Some((tile, true)));

                cache.remove_tile(svg_key);
                assert_eq!(cache.cached_tile(svg_key, gen0, true), None);
            })
            .unwrap();
    }
}
