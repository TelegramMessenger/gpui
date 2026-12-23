use anyhow::Context as _;
use etagere::AtlasAllocator;
use std::cell::RefCell;
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM,
                DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
            },
            DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIDevice,
        },
    },
    core::Interface,
};

use gpui::{
    AtlasBackend, AtlasChanges, AtlasInvalidationFlag, AtlasKey, AtlasState, AtlasTextureId,
    AtlasTextureKind, AtlasTextureList, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point,
    Size,
};

use crate::directx_devices::max_texture_dimension;

const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

const INITIAL_NON_IMAGE_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(512),
    height: DevicePixels(512),
};

const DEDICATED_TEXTURE_THRESHOLD: i32 = 512;
const INITIAL_GLYPH_ROWS: DevicePixels = DevicePixels(128);
const IMAGE_ROW_BYTES: usize = 512 * 4;
const MAX_PACKED_TILES_PER_TEXTURE: u32 = 16_384;
const HARDWARE_MAX_COALESCED_TILE_BYTES: usize = 128 * 1024;
const SOFTWARE_MAX_COALESCED_MONO_BYTES: usize = 4 * 1024;
const INITIAL_HARDWARE_STAGING_CAPACITY: usize = 256 * 1024;
/// Maximum row pitch for coalesced strips (528 color pixels = 33 cache lines).
/// Keeps every open shelf strip compact in L1/L2 cache while avoiding 4 KiB set aliasing.
const MAX_STRIP_ROW_PITCH: usize = 528 * 4;
const MAX_ACTIVE_STAGING_BYTES: usize = 1024 * 1024;
const MIN_STAGING_BUFFER_CAPACITY: usize = 16 * 1024;
const STAGING_BUFFER_SHRINK_DIVISOR: usize = 4;
const STAGING_BUFFER_SHRINK_FRAMES: u32 = 64;
const OPEN_SHELF_SLOTS: usize = 16;

fn texture_format(kind: AtlasTextureKind) -> (DXGI_FORMAT, u8) {
    match kind {
        AtlasTextureKind::Monochrome => (DXGI_FORMAT_R8_UNORM, 1),
        AtlasTextureKind::Polychrome => (DXGI_FORMAT_B8G8R8A8_UNORM, 4),
        AtlasTextureKind::Subpixel => (DXGI_FORMAT_R8G8B8A8_UNORM, 4),
    }
}

fn is_dedicated_size(size: Size<DevicePixels>) -> bool {
    size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
}

fn is_software_device(device: &ID3D11Device) -> bool {
    let Ok(dxgi_device) = device.cast::<IDXGIDevice>() else {
        return false;
    };
    // SAFETY: `dxgi_device` is a live COM interface queried from `device`.
    let Ok(adapter) = (unsafe { dxgi_device.GetAdapter() }) else {
        return false;
    };
    let Ok(adapter1) = adapter.cast::<IDXGIAdapter1>() else {
        return false;
    };
    // SAFETY: `adapter1` is a live COM interface.
    unsafe { adapter1.GetDesc1() }
        .is_ok_and(|desc| (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0)
}

fn max_coalesced_bytes_by_kind(device: &ID3D11Device) -> [usize; 3] {
    if is_software_device(device) {
        // WARP textures already reside in CPU memory, so only 1-byte-per-pixel masks and
        // glyphs amortize an extra L1 staging copy over WARP's lightweight per-box copy.
        [SOFTWARE_MAX_COALESCED_MONO_BYTES, 0, 0]
    } else {
        [HARDWARE_MAX_COALESCED_TILE_BYTES; 3]
    }
}

fn kind_index(kind: AtlasTextureKind) -> usize {
    match kind {
        AtlasTextureKind::Monochrome => 0,
        AtlasTextureKind::Polychrome => 1,
        AtlasTextureKind::Subpixel => 2,
    }
}

fn optimal_strip_row_pitch(remaining_width: DevicePixels, bytes_per_pixel: usize) -> usize {
    let max_row_bytes = (remaining_width.0.max(1) as usize)
        .saturating_mul(bytes_per_pixel)
        .min(MAX_STRIP_ROW_PITCH);
    if max_row_bytes < 512 {
        max_row_bytes
    } else {
        // Round up to an odd multiple of 64-byte cache lines so consecutive rows do not
        // alias the same 4 KiB L1 data cache set across tall shelves.
        let cache_lines = max_row_bytes.div_ceil(64);
        ((cache_lines | 1) * 64).min(MAX_STRIP_ROW_PITCH)
    }
}

#[derive(Clone, Copy, Debug)]
struct ActiveStrip {
    texture_id: AtlasTextureId,
    origin: Point<DevicePixels>,
    width: DevicePixels,
    height: DevicePixels,
    reserved_rows: DevicePixels,
    row_pitch: usize,
    bytes_per_pixel: usize,
}

#[derive(Default)]
struct StripSlot {
    reserved: std::ops::Range<usize>,
    active: Option<ActiveStrip>,
    last_used_tick: u64,
}

#[derive(Default)]
struct UploadStaging {
    bytes: Vec<u8>,
    used: usize,
    tick: u64,
    frame_peak_bytes: usize,
    low_usage_frames: u32,
    peak_low_bytes: usize,
    slots: [StripSlot; OPEN_SHELF_SLOTS],
}

enum SlotReservation {
    Ready(usize),
    FlushSlotThenUse(usize),
    FlushAllThenUseZero,
}

impl UploadStaging {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn find_shelf_slot(&self, texture_id: AtlasTextureId, shelf_y: DevicePixels) -> Option<usize> {
        self.slots.iter().position(|slot| {
            slot.active
                .is_some_and(|active| active.texture_id == texture_id && active.origin.y == shelf_y)
        })
    }

    fn plan_slot_for_new_strip(&self, needed: usize) -> SlotReservation {
        // 1. Best-fit inactive slot whose existing reserved region already fits `needed`.
        let mut best_reuse: Option<(usize, usize)> = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.active.is_none() && slot.reserved.len() >= needed {
                if best_reuse.is_none_or(|(_, best_len)| slot.reserved.len() < best_len) {
                    best_reuse = Some((index, slot.reserved.len()));
                }
            }
        }
        if let Some((index, _)) = best_reuse {
            return SlotReservation::Ready(index);
        }

        // 2. Inactive slot at the top of `self.used` or unreserved, within the active pool cap.
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.active.is_none() {
                if slot.reserved.end == self.used {
                    let new_used = slot.reserved.start + needed;
                    if new_used <= MAX_ACTIVE_STAGING_BYTES || self.used == 0 {
                        return SlotReservation::Ready(index);
                    }
                } else if slot.reserved.is_empty() {
                    let new_used = self.used + needed;
                    if new_used <= MAX_ACTIVE_STAGING_BYTES {
                        return SlotReservation::Ready(index);
                    }
                }
            }
        }

        // 3. If all slots are active, check if the LRU active slot already has enough space.
        if let Some((lru_index, lru_slot)) = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.active.is_some())
            .min_by_key(|(_, slot)| slot.last_used_tick)
            && lru_slot.reserved.len() >= needed
        {
            return SlotReservation::FlushSlotThenUse(lru_index);
        }

        SlotReservation::FlushAllThenUseZero
    }

    fn reserve_slot(&mut self, slot_index: usize, needed: usize) -> std::ops::Range<usize> {
        debug_assert!(self.slots[slot_index].active.is_none());
        let current = self.slots[slot_index].reserved.clone();
        let range = if current.len() >= needed {
            current
        } else if current.end == self.used {
            let range = current.start..current.start + needed;
            self.slots[slot_index].reserved = range.clone();
            self.used = range.end;
            range
        } else {
            debug_assert!(current.is_empty());
            let range = self.used..self.used + needed;
            self.slots[slot_index].reserved = range.clone();
            self.used = range.end;
            range
        };
        if self.bytes.len() < self.used {
            if self.bytes.capacity() == 0 && self.used > MIN_STAGING_BUFFER_CAPACITY {
                self.bytes
                    .reserve(self.used.max(INITIAL_HARDWARE_STAGING_CAPACITY));
            }
            self.bytes.resize(self.used, 0);
        }
        self.frame_peak_bytes = self.frame_peak_bytes.max(self.used);
        range
    }

    fn start_strip(
        &mut self,
        slot_index: usize,
        texture_id: AtlasTextureId,
        bounds: Bounds<DevicePixels>,
        reserved_rows: DevicePixels,
        row_pitch: usize,
        bytes_per_pixel: usize,
        src_bytes: &[u8],
    ) {
        let tick = self.next_tick();
        let tile_w = bounds.size.width.0 as usize;
        let tile_h = bounds.size.height.0 as usize;
        let row_bytes = tile_w * bytes_per_pixel;
        let needed = (reserved_rows.0 as usize).saturating_mul(row_pitch);
        let reserved = self.reserve_slot(slot_index, needed);
        let dst_base = &mut self.bytes[reserved.start..reserved.start + tile_h * row_pitch];
        for (dst_row, src_row) in dst_base
            .chunks_exact_mut(row_pitch)
            .zip(src_bytes.chunks_exact(row_bytes))
        {
            dst_row[..row_bytes].copy_from_slice(src_row);
        }
        self.slots[slot_index].last_used_tick = tick;
        self.slots[slot_index].active = Some(ActiveStrip {
            texture_id,
            origin: bounds.origin,
            width: bounds.size.width,
            height: bounds.size.height,
            reserved_rows,
            row_pitch,
            bytes_per_pixel,
        });
    }

    fn append_to_strip(
        &mut self,
        slot_index: usize,
        bounds: Bounds<DevicePixels>,
        src_bytes: &[u8],
    ) {
        let tick = self.next_tick();
        let reserved_start = self.slots[slot_index].reserved.start;
        let active = self.slots[slot_index]
            .active
            .expect("append_to_strip requires an active strip");
        let bpp = active.bytes_per_pixel;
        let row_pitch = active.row_pitch;
        let old_h = active.height.0 as usize;
        let tile_w = bounds.size.width.0 as usize;
        let tile_h = bounds.size.height.0 as usize;
        let row_bytes = tile_w * bpp;
        let col_start = (active.width.0 as usize) * bpp;
        let col_end = col_start + row_bytes;
        let new_h = old_h.max(tile_h);

        let dst_base = &mut self.bytes[reserved_start..reserved_start + new_h * row_pitch];
        if tile_h > old_h {
            for dst_row in
                dst_base[old_h * row_pitch..tile_h * row_pitch].chunks_exact_mut(row_pitch)
            {
                dst_row[..col_start].fill(0);
            }
        }
        for (dst_row, src_row) in dst_base[..tile_h * row_pitch]
            .chunks_exact_mut(row_pitch)
            .zip(src_bytes.chunks_exact(row_bytes))
        {
            dst_row[col_start..col_end].copy_from_slice(src_row);
        }
        if tile_h < old_h {
            for dst_row in
                dst_base[tile_h * row_pitch..old_h * row_pitch].chunks_exact_mut(row_pitch)
            {
                dst_row[col_start..col_end].fill(0);
            }
        }

        self.slots[slot_index].last_used_tick = tick;
        let active = self.slots[slot_index]
            .active
            .as_mut()
            .expect("active strip still present");
        active.width += bounds.size.width;
        active.height = DevicePixels(new_h as i32);
    }

    fn reset_active_allocations(&mut self) {
        self.used = 0;
        for slot in &mut self.slots {
            slot.reserved = 0..0;
        }
    }

    fn finish_frame(&mut self) {
        let peak_used = std::mem::take(&mut self.frame_peak_bytes);
        let capacity = self.bytes.capacity();
        if capacity > MIN_STAGING_BUFFER_CAPACITY
            && peak_used <= capacity / STAGING_BUFFER_SHRINK_DIVISOR
        {
            self.peak_low_bytes = self.peak_low_bytes.max(peak_used);
            self.low_usage_frames += 1;
            if self.low_usage_frames >= STAGING_BUFFER_SHRINK_FRAMES {
                let target = self
                    .peak_low_bytes
                    .saturating_mul(2)
                    .checked_next_power_of_two()
                    .unwrap_or(capacity)
                    .max(MIN_STAGING_BUFFER_CAPACITY);
                self.low_usage_frames = 0;
                self.peak_low_bytes = 0;
                if target < capacity {
                    self.bytes.truncate(target);
                    self.bytes.shrink_to(target);
                }
            }
        } else {
            self.low_usage_frames = 0;
            self.peak_low_bytes = 0;
        }
    }

    fn reset_on_device_lost(&mut self) {
        for slot in &mut self.slots {
            slot.active = None;
            slot.reserved = 0..0;
            slot.last_used_tick = 0;
        }
        self.used = 0;
        self.tick = 0;
        self.frame_peak_bytes = 0;
        self.low_usage_frames = 0;
        self.peak_low_bytes = 0;
    }
}

pub(crate) struct DirectXAtlas {
    state: RefCell<AtlasState<DirectXAtlasTextures>>,
    glyphs_invalidated: AtlasInvalidationFlag,
}

struct DirectXAtlasTextures {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    monochrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    polychrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    subpixel_textures: AtlasTextureList<DirectXAtlasTexture>,
    max_size: Size<DevicePixels>,
    max_coalesced_by_kind: [usize; 3],
    changes: AtlasChanges,
    image_strip: Option<(AtlasTextureId, Bounds<DevicePixels>)>,
    strip_bytes: Vec<u8>,
    last_image: Option<(AtlasTextureId, Bounds<DevicePixels>)>,
    strip_used_in_frame: bool,
    strip_low_frames: u32,
    staging: UploadStaging,
    #[cfg(test)]
    upload_calls: usize,
}

struct DirectXAtlasTexture {
    id: AtlasTextureId,
    size: Size<DevicePixels>,
    dedicated: bool,
    is_image: bool,
    allocator: AtlasAllocator,
    backing: AtlasBacking,
    live_atlas_keys: u32,
}

struct AtlasBacking {
    size: Size<DevicePixels>,
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

impl DirectXAtlas {
    pub(crate) fn new(device: &ID3D11Device, device_context: &ID3D11DeviceContext) -> Self {
        let state = AtlasState::new(DirectXAtlasTextures {
            device: device.clone(),
            device_context: device_context.clone(),
            monochrome_textures: Default::default(),
            polychrome_textures: Default::default(),
            subpixel_textures: Default::default(),
            max_size: max_texture_size(device),
            max_coalesced_by_kind: max_coalesced_bytes_by_kind(device),
            changes: AtlasChanges::default(),
            image_strip: None,
            strip_bytes: Vec::new(),
            last_image: None,
            strip_used_in_frame: false,
            strip_low_frames: 0,
            staging: UploadStaging::default(),
            #[cfg(test)]
            upload_calls: 0,
        });
        let glyphs_invalidated = state.glyphs_invalidated_flag();
        DirectXAtlas {
            state: RefCell::new(state),
            glyphs_invalidated,
        }
    }

    /// Flushes queued shelf uploads and updates staging buffer retention for the frame.
    pub(crate) fn before_frame(&self) {
        self.state.borrow_mut().backend.finish_frame();
    }

    /// Returns the view backing `id`, or `None` once every tile in it has been
    /// removed. A scene can still reference such a texture when a cached view
    /// replays a paint from before the image was dropped, so callers must skip
    /// those sprites rather than assume the texture exists.
    pub(crate) fn get_texture_view(
        &self,
        id: AtlasTextureId,
    ) -> Option<[Option<ID3D11ShaderResourceView>; 1]> {
        let mut state = self.state.borrow_mut();
        state.backend.last_image = None;
        if state
            .backend
            .image_strip
            .is_some_and(|(target, _)| target == id)
        {
            state.backend.flush_image_strip();
        }
        state.backend.flush_texture(id);
        let texture = state.backend.texture(id)?;
        Some([Some(texture.backing.view.clone())])
    }

    /// Whether the atlas changed since [`take_changes`](Self::take_changes) was last called.
    pub(crate) fn has_changes(&self) -> bool {
        !self.state.borrow().backend.changes.is_empty()
    }

    /// Returns what changed in the atlas since the last call.
    pub(crate) fn take_changes(&self) -> AtlasChanges {
        let mut state = self.state.borrow_mut();
        state.backend.flush_all_strips();
        std::mem::take(&mut state.backend.changes)
    }

    pub(crate) fn handle_device_lost(
        &self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
    ) {
        self.state.borrow_mut().clear(|textures| {
            textures.staging.reset_on_device_lost();
            textures.device = device.clone();
            textures.device_context = device_context.clone();
            textures.monochrome_textures = AtlasTextureList::default();
            textures.polychrome_textures = AtlasTextureList::default();
            textures.subpixel_textures = AtlasTextureList::default();
            textures.max_size = max_texture_size(device);
            textures.max_coalesced_by_kind = max_coalesced_bytes_by_kind(device);
            textures.changes = AtlasChanges::Everything;
            textures.image_strip = None;
            textures.last_image = None;
            textures.strip_used_in_frame = false;
            textures.strip_low_frames = 0;
        });
    }
}

impl PlatformAtlas for DirectXAtlas {
    fn get_or_insert_svg_with(
        &self,
        key: gpui::RenderSvgParams,
        build: &mut dyn FnMut() -> anyhow::Result<Option<gpui::SvgAlphaMask>>,
    ) -> anyhow::Result<Option<gpui::AtlasEntry>> {
        self.state.borrow_mut().get_or_insert_svg_with(key, build)
    }

    fn max_texture_dimension(&self) -> DevicePixels {
        self.state.borrow().backend.max_size.width
    }

    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<AtlasTile>> {
        self.state.borrow_mut().get_or_insert_with(key, build)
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

    fn take_glyphs_invalidated(&self) -> bool {
        self.glyphs_invalidated.take()
    }
}

impl AtlasBackend for DirectXAtlasTextures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> anyhow::Result<AtlasTile> {
        // `UpdateSubresource` trusts the size of the tile, so the driver would read past the end
        // of a shorter slice.
        let (_, bytes_per_pixel) = texture_format(kind);
        let bytes_per_pixel = bytes_per_pixel as usize;
        let row_bytes = (size.width.0.max(0) as usize).saturating_mul(bytes_per_pixel);
        let required = row_bytes.saturating_mul(size.height.0.max(0) as usize);
        anyhow::ensure!(
            bytes.len() >= required,
            "atlas tile needs {required} bytes, got {}",
            bytes.len()
        );
        let (tile, shelf_height) = self.allocate(size, kind, is_image)?;
        if is_image {
            if kind == AtlasTextureKind::Polychrome
                && size.width.0 <= 128
                && size.height.0 <= 64
                && self.follows_image(tile)

            {
                self.stage_image(tile, &bytes[..required]);
            } else {
                if self
                    .image_strip
                    .is_some_and(|(target, _)| target == tile.texture_id)
                {
                    self.flush_image_strip();
                }
                let texture = self
                    .texture(tile.texture_id)
                    .ok_or_else(|| anyhow::anyhow!("allocated tile refers to a missing texture"))?;
                texture.upload(
                    &self.device_context,
                    tile.bounds,
                    bytes,
                    size.width.to_bytes(bytes_per_pixel as u8),
                );
                #[cfg(test)]
                {
                    self.upload_calls += 1;
                }
            }
            self.changes.add(tile.texture_id, tile.bounds);
            return Ok(tile);
        }

        let (dedicated, page_size) = {
            let texture = self
                .texture(tile.texture_id)
                .ok_or_else(|| anyhow::anyhow!("allocated tile refers to a missing texture"))?;
            (texture.dedicated, texture.size)
        };
        let pixels = &bytes[..required];
        let max_coalesced = self.max_coalesced_by_kind[kind_index(kind)];
        let existing_slot = if !dedicated && required <= max_coalesced {
            self.staging
                .find_shelf_slot(tile.texture_id, tile.bounds.top())
        } else {
            None
        };

        let appended = if let Some(slot_index) = existing_slot {
            let can_append = self.staging.slots[slot_index].active.is_some_and(|active| {
                tile.bounds.left() == active.origin.x + active.width
                    && tile.bounds.size.height <= active.reserved_rows
                    && (active.width.0 as usize + size.width.0 as usize) * bytes_per_pixel
                        <= active.row_pitch
            });
            if can_append {
                self.staging
                    .append_to_strip(slot_index, tile.bounds, pixels);
                if self.staging.slots[slot_index]
                    .active
                    .is_some_and(|active| active.origin.x + active.width >= page_size.width)
                {
                    self.flush_strip_slot(slot_index);
                }
                true
            } else {
                // Non-contiguous upload on the same shelf: commit the earlier strip first.
                self.flush_strip_slot(slot_index);
                false
            }
        } else {
            false
        };

        if !appended {
            if !dedicated
                && required <= max_coalesced
                && tile.bounds.right() < page_size.width
                && row_bytes <= MAX_STRIP_ROW_PITCH / 2
            {
                let remaining_width = page_size.width - tile.bounds.left();
                let row_pitch = optimal_strip_row_pitch(remaining_width, bytes_per_pixel);
                let reserved_rows = shelf_height.max(tile.bounds.size.height);
                let needed = (reserved_rows.0 as usize).saturating_mul(row_pitch);
                let slot_index = match self.staging.plan_slot_for_new_strip(needed) {
                    SlotReservation::Ready(index) => index,
                    SlotReservation::FlushSlotThenUse(index) => {
                        self.flush_strip_slot(index);
                        index
                    }
                    SlotReservation::FlushAllThenUseZero => {
                        self.flush_all_strips();
                        0
                    }
                };
                self.staging.start_strip(
                    slot_index,
                    tile.texture_id,
                    tile.bounds,
                    reserved_rows,
                    row_pitch,
                    bytes_per_pixel,
                    pixels,
                );
            } else {
                self.flush_overlapping_strips(tile.texture_id, tile.bounds);
                let texture = self
                    .texture(tile.texture_id)
                    .ok_or_else(|| anyhow::anyhow!("allocated tile refers to a missing texture"))?;
                texture.upload(&self.device_context, tile.bounds, pixels, row_bytes as u32);
                #[cfg(test)]
                {
                    self.upload_calls += 1;
                }
            }
        }

        self.changes.add(tile.texture_id, tile.bounds);
        Ok(tile)
    }

    fn remove(&mut self, tile: AtlasTile) {
        let id = tile.texture_id;
        let should_discard = self
            .texture(id)
            .is_some_and(|texture| texture.live_atlas_keys <= 1);
        if should_discard {
            self.discard_texture_strips(id);
        } else {
            self.flush_texture(id);
        }

        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };

        let Some(texture_slot) = textures.textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            texture.deallocate(tile);
            if texture.is_unreferenced() {
                if self.image_strip.is_some_and(|(target, _)| target == id) {
                    self.image_strip = None;
                }
                if self.last_image.is_some_and(|(target, _)| target == id) {
                    self.last_image = None;
                }
                textures.free_list.push(texture.id.index as usize);
                self.changes.add_texture(texture.id);
            } else {
                *texture_slot = Some(texture);
            }
        }
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.texture(texture_id).map_or(0, |texture| {
            let size = texture.backing.size;
            let (_, bytes_per_pixel) = texture_format(texture_id.kind);
            size.width.0 as usize * size.height.0 as usize * bytes_per_pixel as usize
        })
    }
}

impl DirectXAtlasTextures {
    fn follows_image(&mut self, tile: AtlasTile) -> bool {
        let bounds = tile.bounds;
        let Some((id, last)) = self.last_image.replace((tile.texture_id, bounds)) else {
            return false;
        };
        if id != tile.texture_id || last.size.height != bounds.size.height {
            return false;
        }
        let same_row = last.top() == bounds.top() && last.right() == bounds.left();
        let next_row =
            self.image_strip.is_some() && last.bottom() == bounds.top() && bounds.left().0 == 0;
        same_row || next_row
    }

    fn stage_image(&mut self, tile: AtlasTile, bytes: &[u8]) {
        self.strip_used_in_frame = true;
        let row_bytes = tile.bounds.size.width.0 as usize * 4;
        let offset = if let Some((id, strip)) = &mut self.image_strip
            && *id == tile.texture_id
            && strip.right() == tile.bounds.left()
            && strip.top() == tile.bounds.top()
            && strip.size.height == tile.bounds.size.height
            && strip.size.width.0 as usize * 4 + row_bytes <= IMAGE_ROW_BYTES
        {
            let offset = strip.size.width.0 as usize * 4;
            strip.size.width += tile.bounds.size.width;
            offset
        } else {
            self.flush_image_strip();
            self.image_strip = Some((tile.texture_id, tile.bounds));
            let length = IMAGE_ROW_BYTES * tile.bounds.size.height.0 as usize;
            if self.strip_bytes.len() < length {
                self.strip_bytes
                    .reserve_exact(length - self.strip_bytes.len());
                self.strip_bytes.resize(length, 0);
            }
            0
        };
        for (row, src) in self
            .strip_bytes
            .chunks_exact_mut(IMAGE_ROW_BYTES)
            .zip(bytes.chunks_exact(row_bytes))
        {
            row[offset..offset + row_bytes].copy_from_slice(src);
        }
    }

    fn flush_image_strip(&mut self) {
        if let Some((id, bounds)) = self.image_strip.take() {
            let texture = self.texture(id).expect("pending image page was released");
            texture.upload(
                &self.device_context,
                bounds,
                &self.strip_bytes,
                IMAGE_ROW_BYTES as u32,
            );
            #[cfg(test)]
            {
                self.upload_calls += 1;
            }
        }
    }

    fn flush_strip_slot(&mut self, slot_index: usize) {
        let Some(strip) = self.staging.slots[slot_index].active.take() else {
            return;
        };
        let reserved = self.staging.slots[slot_index].reserved.clone();
        let slice = &self.staging.bytes[reserved];
        if let Some(texture) = self.texture(strip.texture_id) {
            let bounds = Bounds {
                origin: strip.origin,
                size: Size {
                    width: strip.width,
                    height: strip.height,
                },
            };
            texture.upload(&self.device_context, bounds, slice, strip.row_pitch as u32);
            #[cfg(test)]
            {
                self.upload_calls += 1;
            }
        }
        if self.staging.slots.iter().all(|slot| slot.active.is_none()) {
            self.staging.reset_active_allocations();
        }
    }

    fn flush_texture(&mut self, id: AtlasTextureId) {
        for slot_index in 0..OPEN_SHELF_SLOTS {
            if self.staging.slots[slot_index]
                .active
                .is_some_and(|strip| strip.texture_id == id)
            {
                self.flush_strip_slot(slot_index);
            }
        }
    }

    fn flush_overlapping_strips(&mut self, id: AtlasTextureId, bounds: Bounds<DevicePixels>) {
        for slot_index in 0..OPEN_SHELF_SLOTS {
            let overlaps = self.staging.slots[slot_index].active.is_some_and(|strip| {
                if strip.texture_id != id {
                    return false;
                }
                let strip_bounds = Bounds {
                    origin: strip.origin,
                    size: Size {
                        width: strip.width,
                        height: strip.reserved_rows.max(strip.height),
                    },
                };
                strip_bounds.intersects(&bounds)
            });
            if overlaps {
                self.flush_strip_slot(slot_index);
            }
        }
    }

    fn flush_all_strips(&mut self) {
        for slot_index in 0..OPEN_SHELF_SLOTS {
            self.flush_strip_slot(slot_index);
        }
    }

    fn discard_texture_strips(&mut self, id: AtlasTextureId) {
        let mut any_discarded = false;
        for slot in &mut self.staging.slots {
            if slot.active.is_some_and(|strip| strip.texture_id == id) {
                slot.active = None;
                any_discarded = true;
            }
        }
        if any_discarded && self.staging.slots.iter().all(|slot| slot.active.is_none()) {
            self.staging.reset_active_allocations();
        }
    }

    fn finish_frame(&mut self) {
        self.last_image = None;
        self.flush_image_strip();
        self.flush_all_strips();
        self.staging.finish_frame();
        let strip_used = std::mem::take(&mut self.strip_used_in_frame);
        if !strip_used && !self.strip_bytes.is_empty() {
            self.strip_low_frames += 1;
            if self.strip_low_frames >= STAGING_BUFFER_SHRINK_FRAMES {
                self.strip_bytes = Vec::new();
                self.strip_low_frames = 0;
            }
        } else {
            self.strip_low_frames = 0;
        }
    }
    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
        is_image: bool,
    ) -> anyhow::Result<(AtlasTile, DevicePixels)> {
        anyhow::ensure!(
            size.width.0 > 0
                && size.height.0 > 0
                && size.width <= self.max_size.width
                && size.height <= self.max_size.height,
            "invalid atlas tile size: {size:?}"
        );
        let dedicated = is_dedicated_size(size);
        if !dedicated {
            let textures = match texture_kind {
                AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
                AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
                AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
            };

            let mut allocated = None;
            let mut grow_id = None;
            for texture in textures
                .iter_mut()
                .rev()
                .filter(|texture| !texture.dedicated && texture.is_image == is_image)
            {
                let Some((tile, shelf_height)) = texture.allocate(size) else {
                    continue;
                };
                if tile.bounds.bottom() > texture.backing.size.height {
                    grow_id = Some(tile.texture_id);
                }
                allocated = Some((tile, shelf_height));
                break;
            }
            if let Some((tile, shelf_height)) = allocated {
                if let Some(texture_id) = grow_id {
                    self.flush_texture(texture_id);
                    let textures = match texture_kind {
                        AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
                        AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
                        AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
                    };
                    let texture = textures
                        .textures
                        .get_mut(texture_id.index as usize)
                        .and_then(Option::as_mut)
                        .context("allocated tile refers to a missing texture")?;
                    if let Err(err) = texture
                        .backing
                        .grow(&self.device, &self.device_context, texture_kind)
                    {
                        texture.deallocate(tile);
                        return Err(err);
                    }
                }
                return Ok((tile, shelf_height));
            }
            self.flush_kind_strips(texture_kind, is_image);
        }

        self.push_texture(size, texture_kind, dedicated, is_image)
    }

    fn flush_kind_strips(&mut self, kind: AtlasTextureKind, is_image: bool) {
        for slot_index in 0..OPEN_SHELF_SLOTS {
            let should_flush = self.staging.slots[slot_index].active.is_some_and(|strip| {
                strip.texture_id.kind == kind
                    && self
                        .texture(strip.texture_id)
                        .is_some_and(|texture| texture.is_image == is_image)
            });
            if should_flush {
                self.flush_strip_slot(slot_index);
            }
        }
    }

    fn packed_page_size(
        &self,
        kind: AtlasTextureKind,
        is_image: bool,
        tile_width: DevicePixels,
    ) -> Size<DevicePixels> {
        let textures = match kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
        };
        let mut pages = textures
            .textures
            .iter()
            .flatten()
            .filter(|texture| !texture.dedicated && texture.is_image == is_image);
        if !is_image && pages.next().is_none() {
            return INITIAL_NON_IMAGE_ATLAS_SIZE;
        }
        let half_width = DEFAULT_ATLAS_SIZE.width.0 / 2;
        if is_image
            && tile_width.0 >= 16
            && half_width % tile_width.0 == 0
            && pages.nth(1).is_none()
        {
            return Size {
                width: DevicePixels(half_width),
                ..DEFAULT_ATLAS_SIZE
            };
        }
        DEFAULT_ATLAS_SIZE
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        kind: AtlasTextureKind,
        dedicated: bool,
        is_image: bool,
    ) -> anyhow::Result<(AtlasTile, DevicePixels)> {
        let size = if dedicated {
            min_size.min(&self.max_size)
        } else {
            self.packed_page_size(kind, is_image, min_size.width)
                .min(&self.max_size)
        };
        // Keep the allocator's full page so the tile positions and batch boundaries
        // are independent of how many rows currently have storage on the device.
        let mut backing_size = size;
        if !dedicated
            && !is_image
            && size == INITIAL_NON_IMAGE_ATLAS_SIZE
            && min_size.height <= INITIAL_GLYPH_ROWS
        {
            backing_size.height = INITIAL_GLYPH_ROWS;
        }
        let texture_list = match kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };
        let index = texture_list
            .free_list
            .last()
            .copied()
            .unwrap_or(texture_list.textures.len());
        let mut texture = DirectXAtlasTexture {
            id: AtlasTextureId {
                index: index as u32,
                kind,
            },
            size,
            dedicated,
            is_image,
            allocator: AtlasAllocator::new(device_size_to_etagere(size)),
            backing: AtlasBacking::new(&self.device, kind, backing_size)?,
            live_atlas_keys: 0,
        };
        let tile = texture
            .allocate(min_size)
            .context("tile did not fit a new atlas page")?;
        self.changes.add_texture(texture.id);
        if let Some(ix) = texture_list.free_list.pop() {
            texture_list.textures[ix] = Some(texture);
        } else {
            texture_list.textures.push(Some(texture));
        }
        Ok(tile)
    }

    fn texture(&self, id: AtlasTextureId) -> Option<&DirectXAtlasTexture> {
        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
        };
        textures.textures.get(id.index as usize)?.as_ref()
    }
}

impl AtlasBacking {
    fn new(
        device: &ID3D11Device,
        kind: AtlasTextureKind,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<Self> {
        let (pixel_format, _) = texture_format(kind);
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: size.width.0 as u32,
            Height: size.height.0 as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: pixel_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        let mut view = None;
        // SAFETY: the descriptor and both out parameters live through the calls. The
        // default view covers the single mip of this shader-readable texture.
        unsafe {
            device.CreateTexture2D(&texture_desc, None, Some(&mut texture))?;
            let texture = texture.context("CreateTexture2D returned no atlas texture")?;
            device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            let view = view.context("CreateShaderResourceView returned no atlas view")?;
            Ok(Self {
                size,
                texture,
                view,
            })
        }
    }

    fn grow(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        kind: AtlasTextureKind,
    ) -> anyhow::Result<()> {
        let new = Self::new(device, kind, INITIAL_NON_IMAGE_ATLAS_SIZE)?;
        // SAFETY: only the short first page can grow. Both textures have the same
        // format and width and the old mip fits in the taller one at (0, 0).
        unsafe {
            context.CopySubresourceRegion(&new.texture, 0, 0, 0, 0, &self.texture, 0, None);
        }
        // Recorded sprites use texel coordinates and shaders query the current view's
        // dimensions. Copy before uploading the tile that crosses the old bottom.
        *self = new;
        Ok(())
    }
}

impl DirectXAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<(AtlasTile, DevicePixels)> {
        if !self.dedicated && self.live_atlas_keys >= MAX_PACKED_TILES_PER_TEXTURE {
            return None;
        }
        let allocation = self.allocator.allocate(device_size_to_etagere(size))?;
        let shelf_height = DevicePixels::from(allocation.rectangle.height());
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            bounds: Bounds {
                origin: etagere_point_to_device(allocation.rectangle.min),
                size,
            },
            padding: 0,
        };
        self.live_atlas_keys += 1;
        Some((tile, shelf_height))
    }

    fn upload(
        &self,
        device_context: &ID3D11DeviceContext,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
        src_row_pitch: u32,
    ) {
        let (_, bytes_per_pixel) = texture_format(self.id.kind);
        let row_bytes = (bounds.size.width.0.max(0) as usize) * (bytes_per_pixel as usize);
        let height = bounds.size.height.0.max(0) as usize;
        if row_bytes == 0 || height == 0 {
            return;
        }
        let pitch = src_row_pitch as usize;
        assert!(
            pitch >= row_bytes,
            "upload row pitch {pitch} is smaller than row bytes {row_bytes}"
        );
        let min_required = (height - 1) * pitch + row_bytes;
        assert!(
            bytes.len() >= min_required,
            "atlas upload needs {min_required} bytes, got {}",
            bytes.len()
        );
        // SAFETY: `bounds` was allocated inside `self.size`, `pitch >= row_bytes`, and the
        // assertions above guarantee `bytes` is readable across every row of `D3D11_BOX`.
        // `UpdateSubresource` copies the source memory synchronously before returning.
        unsafe {
            device_context.UpdateSubresource(
                &self.backing.texture,
                0,
                Some(&D3D11_BOX {
                    left: bounds.left().0 as u32,
                    top: bounds.top().0 as u32,
                    front: 0,
                    right: bounds.right().0 as u32,
                    bottom: bounds.bottom().0 as u32,
                    back: 1,
                }),
                bytes.as_ptr().cast(),
                src_row_pitch,
                0,
            );
        }
    }

    fn deallocate(&mut self, tile: AtlasTile) {
        self.allocator.deallocate(tile.tile_id.into());
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&self) -> bool {
        self.live_atlas_keys == 0
    }
}

fn max_texture_size(device: &ID3D11Device) -> Size<DevicePixels> {
    let dimension = DevicePixels(max_texture_dimension(device) as i32);
    Size::new(dimension, dimension)
}

fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
    etagere::Size::new(size.width.into(), size.height.into())
}

fn etagere_point_to_device(value: etagere::Point) -> Point<DevicePixels> {
    Point {
        x: DevicePixels::from(value.x),
        y: DevicePixels::from(value.y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ImageId, RenderImageParams};
    use std::borrow::Cow;
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_1},
            Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice},
        },
    };

    fn create_atlas() -> DirectXAtlas {
        create_atlas_at(None)
    }

    fn create_atlas_at(feature_levels: Option<&[D3D_FEATURE_LEVEL]>) -> DirectXAtlas {
        let mut device: Option<ID3D11Device> = None;
        let mut device_context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                feature_levels,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut device_context),
            )
        }
        .expect("failed to create a WARP Direct3D 11 device");
        DirectXAtlas::new(
            &device.expect("D3D11CreateDevice returned no device"),
            &device_context.expect("D3D11CreateDevice returned no device context"),
        )
    }

    fn make_image_key(image_id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(image_id),
            frame_index: 0,
        })
    }

    fn insert_tile(atlas: &DirectXAtlas, key: AtlasKey, size: Size<DevicePixels>) -> AtlasTile {
        atlas
            .get_or_insert_with(key, &mut || {
                let byte_count = (size.width.0 as usize) * (size.height.0 as usize) * 4;
                Ok(Some((size, Cow::Owned(vec![0u8; byte_count]))))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some")
    }

    #[test]
    fn separate_images_skip_the_copy() {
        let atlas = create_atlas();
        for index in 1..=8 {
            let size = Size::new(
                DevicePixels(64),
                DevicePixels(if index % 2 == 0 { 32 } else { 64 }),
            );
            insert_tile(&atlas, make_image_key(index), size);
        }
        let state = atlas.state.borrow();
        assert!(state.backend.image_strip.is_none());
        assert!(state.backend.strip_bytes.is_empty());
    }

    #[test]
    fn adjacent_images_share_a_write_until_the_page_is_sampled() -> anyhow::Result<()> {
        let atlas = create_atlas();
        let size = Size::new(DevicePixels(64), DevicePixels(64));
        let insert = |key, value| {
            atlas.get_or_insert_with(make_image_key(key), &mut || {
                Ok(Some((size, Cow::Owned(vec![value; 64 * 64 * 4 + 8]))))
            })
        };
        let single = insert(0, 17)?.unwrap();
        assert!(atlas.state.borrow().backend.strip_bytes.is_empty());
        let first = insert(1, 37)?.unwrap();
        assert_eq!(single.texture_id, first.texture_id);
        let next = insert(2, 91)?.unwrap();
        assert_eq!(first.texture_id, next.texture_id);
        {
            let state = atlas.state.borrow();
            let (id, bounds) = state.backend.image_strip.unwrap();
            assert_eq!(id, first.texture_id);
            assert_eq!(bounds.origin, first.bounds.origin);
            assert_eq!(bounds.size, Size::new(DevicePixels(128), DevicePixels(64)));
            for row in state
                .backend
                .strip_bytes
                .chunks_exact(IMAGE_ROW_BYTES)
                .take(64)
            {
                assert_eq!(&row[..256], &[37; 256]);
                assert_eq!(&row[256..512], &[91; 256]);
            }
        }
        assert!(atlas.get_texture_view(first.texture_id).is_some());
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        insert(3, 73)?;
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        Ok(())
    }

    #[test]
    fn image_writes_do_not_survive_page_or_device_replacement() {
        let atlas = create_atlas();
        let key = make_image_key(1);
        let small = Size::new(DevicePixels(64), DevicePixels(64));
        insert_tile(&atlas, make_image_key(2), small);
        let first = insert_tile(&atlas, key.clone(), small);
        assert!(atlas.state.borrow().backend.image_strip.is_some());
        atlas.remove(&key);
        atlas.remove(&make_image_key(2));
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        let next = insert_tile(&atlas, key, small);
        assert_eq!(first.texture_id, next.texture_id);
        insert_tile(&atlas, make_image_key(3), small);
        assert!(atlas.state.borrow().backend.image_strip.is_some());
        let replacement = create_atlas();
        let state = replacement.state.borrow();
        atlas.handle_device_lost(&state.backend.device, &state.backend.device_context);
        assert!(atlas.state.borrow().backend.image_strip.is_none());
        assert!(atlas.get_texture_view(next.texture_id).is_none());
    }

    #[test]
    fn short_image_upload_leaves_the_key_free_for_a_retry() -> anyhow::Result<()> {
        let atlas = create_atlas();
        let key = make_image_key(1);
        let size = Size::new(DevicePixels(2), DevicePixels(2));
        let result = atlas.get_or_insert_with(key.clone(), &mut || {
            Ok(Some((size, Cow::Borrowed(&[0; 15]))))
        });
        assert!(result.is_err());

        let mut built_again = false;
        let tile = atlas.get_or_insert_with(key, &mut || {
            built_again = true;
            Ok(Some((size, Cow::Borrowed(&[0; 16]))))
        })?;
        assert!(built_again && tile.is_some());
        Ok(())
    }

    #[test]
    fn incomplete_upload_does_not_grow_the_page_or_cache_the_key() -> anyhow::Result<()> {
        let atlas = create_atlas();
        let size = gpui::size(DevicePixels(256), DevicePixels(128));
        let key = |path: &'static str| {
            AtlasKey::Svg(gpui::RenderSvgParams {
                path: path.into(),
                size,
            })
        };
        let first = insert_tile(&atlas, key("left"), size);
        insert_tile(&atlas, key("right"), size);
        let before = atlas.texture_bytes(first.texture_id);
        assert_eq!(before, 512 * 128);
        atlas.take_changes();

        let next = key("next shelf");
        let bytes = vec![255; 256 * 128];
        let result = atlas.get_or_insert_with(next.clone(), &mut || {
            Ok(Some((size, Cow::Borrowed(&bytes[1..]))))
        });
        assert!(result.is_err());
        assert!(atlas.take_changes().is_empty());
        assert_eq!(atlas.texture_bytes(first.texture_id), before);
        let tile = atlas
            .get_or_insert_with(next, &mut || Ok(Some((size, Cow::Borrowed(&bytes)))))?
            .expect("missing replacement tile");
        assert_eq!(tile.texture_id, first.texture_id);
        assert_eq!(tile.bounds.left(), DevicePixels(0));
        assert_eq!(tile.bounds.top(), size.height);
        assert_eq!(atlas.texture_bytes(tile.texture_id), 512 * 512);
        for name in ["left", "right", "next shelf"] {
            atlas.remove(&key(name));
        }
        assert_eq!(atlas.texture_bytes(tile.texture_id), 0);
        let reused = insert_tile(&atlas, key("reused"), size);
        assert_eq!(reused.texture_id, first.texture_id);
        assert_eq!(atlas.texture_bytes(reused.texture_id), before);
        Ok(())
    }

    #[test]
    fn texture_limit_follows_the_feature_level() {
        let atlas = create_atlas_at(Some(&[D3D_FEATURE_LEVEL_10_1]));
        let largest = atlas.max_texture_dimension();
        assert_eq!(largest, DevicePixels(8192));
        insert_tile(
            &atlas,
            make_image_key(1),
            Size::new(largest, DevicePixels(1)),
        );
        assert_eq!(create_atlas().max_texture_dimension(), DevicePixels(16384));
    }

    #[test]
    fn test_oversized_tiles_use_dedicated_exact_size_textures() {
        let atlas = create_atlas();

        let wide = Size {
            width: DevicePixels(1400),
            height: DevicePixels(300),
        };
        let small = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };

        let wide_key = make_image_key(1);
        let small_key = make_image_key(2);

        let wide_tile = insert_tile(&atlas, wide_key.clone(), wide);
        let small_tile = insert_tile(&atlas, small_key, small);

        assert_ne!(wide_tile.texture_id, small_tile.texture_id);
        atlas.remove(&wide_key);
        assert!(atlas.get_texture_view(wide_tile.texture_id).is_none());
        assert!(atlas.get_texture_view(small_tile.texture_id).is_some());
    }

    #[test]
    fn test_non_image_pages_start_at_512_grow_to_1024_and_reset_after_eviction() {
        use gpui::{FontId, GlyphId, Pixels, RenderGlyphParams, RenderSvgParams, SharedString};

        let atlas = create_atlas();

        let subpixel_key = AtlasKey::Glyph(RenderGlyphParams {
            font_id: FontId(0),
            glyph_id: GlyphId(1),
            font_size: Pixels::from(14.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: false,
            subpixel_rendering: true,
            dilation: 0,
        });
        let emoji_key = AtlasKey::Glyph(RenderGlyphParams {
            font_id: FontId(1),
            glyph_id: GlyphId(2),
            font_size: Pixels::from(18.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        });
        let svg_key = |index: usize| {
            AtlasKey::Svg(RenderSvgParams {
                path: SharedString::from(format!("svg-{index}")),
                size: Size {
                    width: DevicePixels(256),
                    height: DevicePixels(256),
                },
            })
        };

        let subpixel_tile = insert_tile(
            &atlas,
            subpixel_key.clone(),
            Size {
                width: DevicePixels(12),
                height: DevicePixels(18),
            },
        );
        let emoji_tile = insert_tile(
            &atlas,
            emoji_key.clone(),
            Size {
                width: DevicePixels(24),
                height: DevicePixels(24),
            },
        );
        let first_svg_tile = atlas
            .get_or_insert_with(svg_key(0), &mut || {
                Ok(Some((
                    Size {
                        width: DevicePixels(256),
                        height: DevicePixels(256),
                    },
                    Cow::Owned(vec![1u8; 256 * 256]),
                )))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some");

        assert_eq!(atlas.texture_bytes(subpixel_tile.texture_id), 512 * 128 * 4);
        assert_eq!(atlas.texture_bytes(emoji_tile.texture_id), 512 * 128 * 4);
        for mut key in [subpixel_key, emoji_key] {
            let AtlasKey::Glyph(params) = &mut key else {
                unreachable!()
            };
            params.glyph_id = GlyphId(3);
            insert_tile(&atlas, key, Size::new(DevicePixels(512), DevicePixels(128)));
        }
        assert_eq!(atlas.texture_bytes(subpixel_tile.texture_id), 512 * 512 * 4);
        assert_eq!(atlas.texture_bytes(emoji_tile.texture_id), 512 * 512 * 4);
        assert_eq!(atlas.texture_bytes(first_svg_tile.texture_id), 512 * 512);

        for index in 1..4 {
            let tile = atlas
                .get_or_insert_with(svg_key(index), &mut || {
                    Ok(Some((
                        Size {
                            width: DevicePixels(256),
                            height: DevicePixels(256),
                        },
                        Cow::Owned(vec![1u8; 256 * 256]),
                    )))
                })
                .expect("allocation should succeed")
                .expect("callback returns Some");
            assert_eq!(tile.texture_id, first_svg_tile.texture_id);
        }

        let grown_svg_tile = atlas
            .get_or_insert_with(svg_key(4), &mut || {
                Ok(Some((
                    Size {
                        width: DevicePixels(256),
                        height: DevicePixels(256),
                    },
                    Cow::Owned(vec![1u8; 256 * 256]),
                )))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some");
        assert_ne!(grown_svg_tile.texture_id, first_svg_tile.texture_id);
        assert_eq!(atlas.texture_bytes(grown_svg_tile.texture_id), 1024 * 1024);

        atlas.remove_where(&mut |key| matches!(key, AtlasKey::Svg(_)));
        assert_eq!(atlas.texture_bytes(first_svg_tile.texture_id), 0);
        assert_eq!(atlas.texture_bytes(grown_svg_tile.texture_id), 0);

        let reset_svg_tile = atlas
            .get_or_insert_with(svg_key(99), &mut || {
                Ok(Some((
                    Size {
                        width: DevicePixels(24),
                        height: DevicePixels(24),
                    },
                    Cow::Owned(vec![1u8; 24 * 24]),
                )))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some");
        assert_eq!(atlas.texture_bytes(reset_svg_tile.texture_id), 512 * 128);
        let next = insert_tile(
            &atlas,
            svg_key(100),
            Size::new(DevicePixels(256), DevicePixels(256)),
        );
        assert_eq!(reset_svg_tile.texture_id, next.texture_id);
        assert_eq!(atlas.texture_bytes(reset_svg_tile.texture_id), 512 * 512);
    }

    #[test]
    fn test_aligned_image_pages_start_at_half_width_and_grow_after_two_pages() {
        let atlas = create_atlas();

        // Dedicated textures should not count toward the packed image page limit.
        let dedicated = insert_tile(
            &atlas,
            make_image_key(0),
            Size {
                width: DevicePixels(600),
                height: DevicePixels(64),
            },
        );
        assert_eq!(atlas.texture_bytes(dedicated.texture_id), 600 * 64 * 4);

        let tile_size = Size {
            width: DevicePixels(256),
            height: DevicePixels(256),
        };
        let first_page = insert_tile(&atlas, make_image_key(1), tile_size).texture_id;
        assert_eq!(atlas.texture_bytes(first_page), 512 * 1024 * 4);
        for id in 2..=8 {
            let tile = insert_tile(&atlas, make_image_key(id), tile_size);
            assert_eq!(tile.texture_id, first_page);
        }

        let second_page = insert_tile(&atlas, make_image_key(9), tile_size).texture_id;
        assert_ne!(second_page, first_page);
        assert_eq!(atlas.texture_bytes(second_page), 512 * 1024 * 4);
        for id in 10..=16 {
            let tile = insert_tile(&atlas, make_image_key(id), tile_size);
            assert_eq!(tile.texture_id, second_page);
        }

        let third_page = insert_tile(&atlas, make_image_key(17), tile_size).texture_id;
        assert_ne!(third_page, first_page);
        assert_ne!(third_page, second_page);
        assert_eq!(atlas.texture_bytes(third_page), 1024 * 1024 * 4);

        // Unaligned widths and widths below 16 pixels still allocate full-width pages.
        let unaligned_atlas = create_atlas();
        let unaligned = insert_tile(
            &unaligned_atlas,
            make_image_key(1),
            Size {
                width: DevicePixels(100),
                height: DevicePixels(100),
            },
        );
        assert_eq!(
            unaligned_atlas.texture_bytes(unaligned.texture_id),
            1024 * 1024 * 4
        );

        let tiny_atlas = create_atlas();
        let tiny = insert_tile(
            &tiny_atlas,
            make_image_key(1),
            Size {
                width: DevicePixels(8),
                height: DevicePixels(8),
            },
        );
        assert_eq!(tiny_atlas.texture_bytes(tiny.texture_id), 1024 * 1024 * 4);
    }

    fn make_emoji_key(id: usize) -> AtlasKey {
        AtlasKey::Glyph(gpui::RenderGlyphParams {
            font_id: gpui::FontId(9),
            glyph_id: gpui::GlyphId(id as u32 + 1),
            font_size: gpui::Pixels::from(24.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        })
    }

    fn create_atlas_with_coalescing(max_coalesced_by_kind: [usize; 3]) -> DirectXAtlas {
        let atlas = create_atlas();
        atlas.state.borrow_mut().backend.max_coalesced_by_kind = max_coalesced_by_kind;
        atlas
    }

    fn readback_atlas_texture(
        atlas: &DirectXAtlas,
        id: AtlasTextureId,
    ) -> (u32, u32, usize, Vec<u8>) {
        // Calling `get_texture_view` exercises the renderer's texture accessor auto-flush path.
        assert!(
            atlas.get_texture_view(id).is_some(),
            "expected live SRV before GPU readback"
        );
        let state = atlas.state.borrow();
        let backend = &state.backend;
        let texture = backend.texture(id).expect("atlas texture must exist");
        let (_, bpp) = texture_format(id.kind);
        let bpp = bpp as usize;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture.backing.texture` is a live `ID3D11Texture2D` created by `backend.device`.
        unsafe { texture.backing.texture.GetDesc(&mut desc) };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: `staging_desc` and `staging` live through `CreateTexture2D`, and both
        // textures belong to `backend.device` with identical dimensions and format.
        unsafe {
            backend
                .device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .expect("failed to create staging texture");
            let staging = staging.as_ref().expect("staging texture missing");
            backend
                .device_context
                .CopyResource(staging, &texture.backing.texture);
        }
        let staging = staging.expect("staging texture missing");
        let mut mapped = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is CPU-readable and remains mapped only while copying each row
        // within `RowPitch * desc.Height`.
        unsafe {
            backend
                .device_context
                .Map(
                    &staging,
                    0,
                    windows::Win32::Graphics::Direct3D11::D3D11_MAP_READ,
                    0,
                    Some(&mut mapped),
                )
                .expect("failed to map staging texture");
            let row_bytes = (desc.Width as usize) * bpp;
            let mut out = vec![0u8; row_bytes * desc.Height as usize];
            let src = mapped.pData.cast::<u8>();
            for row in 0..desc.Height as usize {
                std::ptr::copy_nonoverlapping(
                    src.add(row * mapped.RowPitch as usize),
                    out.as_mut_ptr().add(row * row_bytes),
                    row_bytes,
                );
            }
            backend.device_context.Unmap(&staging, 0);
            (desc.Width, desc.Height, bpp, out)
        }
    }

    fn extract_tile_bytes(
        texture_bytes: &[u8],
        texture_width: u32,
        bpp: usize,
        bounds: Bounds<DevicePixels>,
    ) -> Vec<u8> {
        let stride = (texture_width as usize) * bpp;
        let x0 = (bounds.left().0 as usize) * bpp;
        let row_len = (bounds.size.width.0 as usize) * bpp;
        let y0 = bounds.top().0 as usize;
        let height = bounds.size.height.0 as usize;
        let mut out = Vec::with_capacity(row_len * height);
        for r in 0..height {
            let row_start = (y0 + r) * stride + x0;
            out.extend_from_slice(&texture_bytes[row_start..row_start + row_len]);
        }
        out
    }

    #[test]
    fn coalesced_varying_height_shelf_uploads_match_per_tile_gpu_readback() {
        use gpui::{FontId, GlyphId, Pixels, RenderGlyphParams};

        let coalesced = create_atlas_with_coalescing([HARDWARE_MAX_COALESCED_TILE_BYTES; 3]);
        let reference = create_atlas_with_coalescing([0; 3]);

        // 1. Monochrome varying-height glyphs across multiple shelf height buckets (11..27 px).
        let mut mono_texture_id = None;
        for i in 0..64usize {
            let w = 8 + ((i * 7 + 3) % 15) as i32;
            let h = 11 + ((i * 11 + 5) % 17) as i32;
            let size = Size::new(DevicePixels(w), DevicePixels(h));
            let pattern: Vec<u8> = (0..(w * h) as usize)
                .map(|idx| ((idx.wrapping_mul(37).wrapping_add(i * 13 + 1)) & 0xFF) as u8)
                .collect();
            let key = AtlasKey::Glyph(RenderGlyphParams {
                font_id: FontId(0),
                glyph_id: GlyphId(i as u32 + 1),
                font_size: Pixels::from(14.0),
                subpixel_variant: Point::default(),
                scale_factor: 1.0,
                is_emoji: false,
                subpixel_rendering: false,
                dilation: 0,
            });
            let tile_c = coalesced
                .get_or_insert_with(key.clone(), &mut || {
                    Ok(Some((size, Cow::Borrowed(&pattern))))
                })
                .unwrap()
                .unwrap();
            let tile_r = reference
                .get_or_insert_with(key, &mut || Ok(Some((size, Cow::Borrowed(&pattern)))))
                .unwrap()
                .unwrap();
            assert_eq!(tile_c.bounds, tile_r.bounds);
            mono_texture_id = Some(tile_c.texture_id);
        }

        // 2. Subpixel varying-height glyphs + Polychrome varying-height emoji tiles interleaved.
        let mut subpixel_texture_id = None;
        let mut poly_texture_id = None;
        for i in 0..48usize {
            let sw = 9 + ((i * 5 + 1) % 12) as i32;
            let sh = 12 + ((i * 9 + 2) % 15) as i32;
            let sub_size = Size::new(DevicePixels(sw), DevicePixels(sh));
            let sub_bytes: Vec<u8> = (0..(sw * sh * 4) as usize)
                .map(|idx| ((idx.wrapping_mul(29).wrapping_add(i * 7 + 3)) & 0xFF) as u8)
                .collect();
            let sub_key = AtlasKey::Glyph(RenderGlyphParams {
                font_id: FontId(1),
                glyph_id: GlyphId(i as u32 + 1),
                font_size: Pixels::from(15.0),
                subpixel_variant: Point::default(),
                scale_factor: 1.0,
                is_emoji: false,
                subpixel_rendering: true,
                dilation: 0,
            });
            let sub_c = coalesced
                .get_or_insert_with(sub_key.clone(), &mut || {
                    Ok(Some((sub_size, Cow::Borrowed(&sub_bytes))))
                })
                .unwrap()
                .unwrap();
            let sub_r = reference
                .get_or_insert_with(sub_key, &mut || {
                    Ok(Some((sub_size, Cow::Borrowed(&sub_bytes))))
                })
                .unwrap()
                .unwrap();
            assert_eq!(sub_c.bounds, sub_r.bounds);
            subpixel_texture_id = Some(sub_c.texture_id);

            let pw = 16 + ((i * 7) % 21) as i32;
            let ph = 18 + ((i * 13) % 19) as i32;
            let poly_size = Size::new(DevicePixels(pw), DevicePixels(ph));
            let poly_bytes: Vec<u8> = (0..(pw * ph * 4) as usize)
                .map(|idx| ((idx.wrapping_mul(19).wrapping_add(i * 11 + 5)) & 0xFF) as u8)
                .collect();
            let poly_key = AtlasKey::Glyph(RenderGlyphParams {
                font_id: FontId(2),
                glyph_id: GlyphId(i as u32 + 1),
                font_size: Pixels::from(24.0),
                subpixel_variant: Point::default(),
                scale_factor: 1.0,
                is_emoji: true,
                subpixel_rendering: false,
                dilation: 0,
            });
            let poly_c = coalesced
                .get_or_insert_with(poly_key.clone(), &mut || {
                    Ok(Some((poly_size, Cow::Borrowed(&poly_bytes))))
                })
                .unwrap()
                .unwrap();
            let poly_r = reference
                .get_or_insert_with(poly_key, &mut || {
                    Ok(Some((poly_size, Cow::Borrowed(&poly_bytes))))
                })
                .unwrap()
                .unwrap();
            assert_eq!(poly_c.bounds, poly_r.bounds);
            poly_texture_id = Some(poly_c.texture_id);
        }

        // Read back every GPU texture without calling `before_frame`, verifying that
        // `get_texture_view` flushes all pending strips and matches per-tile uploads bit-for-bit.
        for id in [
            mono_texture_id.unwrap(),
            subpixel_texture_id.unwrap(),
            poly_texture_id.unwrap(),
        ] {
            let (cw, ch, cbpp, c_pixels) = readback_atlas_texture(&coalesced, id);
            let (rw, rh, rbpp, r_pixels) = readback_atlas_texture(&reference, id);
            assert_eq!((cw, ch, cbpp), (rw, rh, rbpp));
            assert_eq!(
                c_pixels, r_pixels,
                "GPU readback mismatch for texture {id:?}"
            );
        }

        let coalesced_calls = coalesced.state.borrow().backend.upload_calls;
        let reference_calls = reference.state.borrow().backend.upload_calls;
        assert_eq!(reference_calls, 64 + 48 + 48);
        assert!(
            coalesced_calls <= 18,
            "expected 160 tiles to coalesce into <= 18 UpdateSubresource calls, got {coalesced_calls}"
        );
    }

    #[test]
    fn mid_shelf_removal_and_gap_uploads_do_not_overwrite_live_neighbors() {
        use gpui::{RenderSvgParams, SharedString};

        for kind in [AtlasTextureKind::Monochrome, AtlasTextureKind::Polychrome] {
            let coalesced = create_atlas_with_coalescing([HARDWARE_MAX_COALESCED_TILE_BYTES; 3]);
            let bpp = match kind {
                AtlasTextureKind::Monochrome => 1,
                AtlasTextureKind::Polychrome | AtlasTextureKind::Subpixel => 4,
            };
            let make_key = |id: usize| match kind {
                AtlasTextureKind::Monochrome => AtlasKey::Svg(RenderSvgParams {
                    path: SharedString::from(format!("gap-svg-{id}")),
                    size: Size::new(DevicePixels(16), DevicePixels(16)),
                }),
                AtlasTextureKind::Polychrome | AtlasTextureKind::Subpixel => make_emoji_key(id),
            };
            let make_bytes = |seed: u8, w: i32, h: i32| -> Vec<u8> {
                (0..(w as usize * h as usize * bpp))
                    .map(|idx| seed.wrapping_add((idx * 17) as u8) | 1)
                    .collect()
            };

            // Pack 5 initial tiles side-by-side on the top shelf: T0, T1, T2, T3, T4.
            let initial_heights = [14, 16, 15, 16, 13];
            let mut initial_tiles = Vec::new();
            let mut initial_patterns = Vec::new();
            for (idx, &h) in initial_heights.iter().enumerate() {
                let size = Size::new(DevicePixels(16), DevicePixels(h));
                let pattern = make_bytes(0x10 + (idx as u8) * 0x20, 16, h);
                let tile = coalesced
                    .get_or_insert_with(make_key(idx), &mut || {
                        Ok(Some((size, Cow::Borrowed(&pattern))))
                    })
                    .unwrap()
                    .unwrap();
                assert_eq!(tile.bounds.top(), DevicePixels(0));
                assert_eq!(tile.bounds.left(), DevicePixels((idx as i32) * 16));
                initial_tiles.push(tile);
                initial_patterns.push(pattern);
            }
            let texture_id = initial_tiles[0].texture_id;
            // Flush initial shelf so T0..T4 live on the GPU texture.
            let _ = readback_atlas_texture(&coalesced, texture_id);

            // Remove T3 (48..64) then T1 (16..32) so etagere's LIFO free list hands out
            // 16..32 first, 48..64 second, and 80..96 third (left-to-right across live T2 and T4).
            coalesced.remove(&make_key(3));
            coalesced.remove(&make_key(1));

            // Insert new tiles R1 (into gap 16..32), R3 (into gap 48..64), and R5 (at 80..96) in one batch.
            // If the coalescer bridged across gaps, R1 + R3 would overwrite surviving live T2 at 32..48!
            let r1_bytes = make_bytes(0xA1, 16, 12);
            let r3_bytes = make_bytes(0xB3, 16, 16);
            let r5_bytes = make_bytes(0xC5, 16, 15);
            let r1 = coalesced
                .get_or_insert_with(make_key(101), &mut || {
                    Ok(Some((
                        Size::new(DevicePixels(16), DevicePixels(12)),
                        Cow::Borrowed(&r1_bytes),
                    )))
                })
                .unwrap()
                .unwrap();
            let r3 = coalesced
                .get_or_insert_with(make_key(103), &mut || {
                    Ok(Some((
                        Size::new(DevicePixels(16), DevicePixels(16)),
                        Cow::Borrowed(&r3_bytes),
                    )))
                })
                .unwrap()
                .unwrap();
            let r5 = coalesced
                .get_or_insert_with(make_key(105), &mut || {
                    Ok(Some((
                        Size::new(DevicePixels(16), DevicePixels(15)),
                        Cow::Borrowed(&r5_bytes),
                    )))
                })
                .unwrap()
                .unwrap();
            assert_eq!(r1.bounds.left(), DevicePixels(16));
            assert_eq!(r3.bounds.left(), DevicePixels(48));
            assert_eq!(r5.bounds.left(), DevicePixels(80));

            let (tex_w, _, tex_bpp, gpu_bytes) = readback_atlas_texture(&coalesced, texture_id);
            for &surviving in &[0usize, 2, 4] {
                assert_eq!(
                    extract_tile_bytes(&gpu_bytes, tex_w, tex_bpp, initial_tiles[surviving].bounds),
                    initial_patterns[surviving],
                    "surviving live neighbor T{surviving} was corrupted for {kind:?}"
                );
            }
            for (tile, expected) in [(&r1, &r1_bytes), (&r3, &r3_bytes), (&r5, &r5_bytes)] {
                assert_eq!(
                    extract_tile_bytes(&gpu_bytes, tex_w, tex_bpp, tile.bounds),
                    *expected,
                    "replacement tile {tile:?} mismatch for {kind:?}"
                );
            }

            // Also verify removing a tile while its strip is still unflushed, then reusing its slot.
            let u1_bytes = make_bytes(0xD1, 16, 16);
            let u2_bytes = make_bytes(0xE2, 16, 16);
            let u3_bytes = make_bytes(0xF3, 16, 16);
            let u1 = coalesced
                .get_or_insert_with(make_key(201), &mut || {
                    Ok(Some((
                        Size::new(DevicePixels(16), DevicePixels(16)),
                        Cow::Borrowed(&u1_bytes),
                    )))
                })
                .unwrap()
                .unwrap();
            let u2 = coalesced
                .get_or_insert_with(make_key(202), &mut || {
                    Ok(Some((
                        Size::new(DevicePixels(16), DevicePixels(16)),
                        Cow::Borrowed(&u2_bytes),
                    )))
                })
                .unwrap()
                .unwrap();
            coalesced.remove(&make_key(201));
            let u3 = coalesced
                .get_or_insert_with(make_key(203), &mut || {
                    Ok(Some((
                        Size::new(DevicePixels(16), DevicePixels(16)),
                        Cow::Borrowed(&u3_bytes),
                    )))
                })
                .unwrap()
                .unwrap();
            assert_eq!(u3.bounds, u1.bounds);
            let (tex_w, _, tex_bpp, gpu_bytes) = readback_atlas_texture(&coalesced, texture_id);
            assert_eq!(
                extract_tile_bytes(&gpu_bytes, tex_w, tex_bpp, u3.bounds),
                u3_bytes
            );
            assert_eq!(
                extract_tile_bytes(&gpu_bytes, tex_w, tex_bpp, u2.bounds),
                u2_bytes
            );
        }
    }

    #[test]
    fn staging_buffer_shrinks_after_64_low_frames_and_preserves_capacity_on_brief_dips() {
        let atlas = create_atlas_with_coalescing([HARDWARE_MAX_COALESCED_TILE_BYTES; 3]);
        assert_eq!(atlas.state.borrow().backend.staging.bytes.capacity(), 0);

        // Spike frame: allocate a tall polychrome emoji shelf and adjacent image strip.
        let spike_size = Size::new(DevicePixels(64), DevicePixels(64));
        let spike_bytes = vec![0xAB; 64 * 64 * 4];
        for id in 0..4 {
            atlas
                .get_or_insert_with(make_emoji_key(id), &mut || {
                    Ok(Some((spike_size, Cow::Borrowed(&spike_bytes))))
                })
                .unwrap();
            atlas
                .get_or_insert_with(make_image_key(id), &mut || {
                    Ok(Some((spike_size, Cow::Borrowed(&spike_bytes))))
                })
                .unwrap();
        }
        assert!(atlas.state.borrow().backend.strip_bytes.capacity() >= IMAGE_ROW_BYTES * 64);
        atlas.before_frame();
        let peak_capacity = atlas.state.borrow().backend.staging.bytes.capacity();
        assert!(
            peak_capacity >= INITIAL_HARDWARE_STAGING_CAPACITY,
            "expected spike capacity >= {INITIAL_HARDWARE_STAGING_CAPACITY}, got {peak_capacity}"
        );

        // Steady-state check: reusing the warm staging buffer makes zero heap reallocations.
        let warm_ptr = atlas.state.borrow().backend.staging.bytes.as_ptr();
        for id in 4..8 {
            atlas
                .get_or_insert_with(make_emoji_key(id), &mut || {
                    Ok(Some((spike_size, Cow::Borrowed(&spike_bytes))))
                })
                .unwrap();
        }
        atlas.before_frame();
        assert_eq!(
            atlas.state.borrow().backend.staging.bytes.capacity(),
            peak_capacity
        );
        assert_eq!(
            atlas.state.borrow().backend.staging.bytes.as_ptr(),
            warm_ptr
        );

        // Brief dip negative control: 63 idle frames (< 64) must preserve capacity.
        for _ in 0..(STAGING_BUFFER_SHRINK_FRAMES - 1) {
            atlas.before_frame();
        }
        assert_eq!(
            atlas.state.borrow().backend.staging.bytes.capacity(),
            peak_capacity
        );

        // A high-usage recovery frame resets the low-usage counter.
        for id in 8..12 {
            atlas
                .get_or_insert_with(make_emoji_key(id), &mut || {
                    Ok(Some((spike_size, Cow::Borrowed(&spike_bytes))))
                })
                .unwrap();
        }
        atlas.before_frame();
        assert_eq!(
            atlas.state.borrow().backend.staging.bytes.capacity(),
            peak_capacity
        );
        assert_eq!(atlas.state.borrow().backend.strip_bytes.capacity(), 0);

        // Another 63 low-usage frames still preserve capacity because the counter was reset.
        let small_svg_size = Size::new(DevicePixels(8), DevicePixels(8));
        for frame in 0..(STAGING_BUFFER_SHRINK_FRAMES - 1) {
            let key = AtlasKey::Svg(gpui::RenderSvgParams {
                path: gpui::SharedString::from(format!("low-svg-{frame}")),
                size: small_svg_size,
            });
            atlas
                .get_or_insert_with(key, &mut || {
                    Ok(Some((small_svg_size, Cow::Borrowed(&[0x55; 64]))))
                })
                .unwrap();
            atlas.before_frame();
        }
        assert_eq!(
            atlas.state.borrow().backend.staging.bytes.capacity(),
            peak_capacity
        );

        // The 64th consecutive low-usage frame shrinks the staging buffer.
        atlas.before_frame();
        let shrunk_capacity = atlas.state.borrow().backend.staging.bytes.capacity();
        assert!(
            shrunk_capacity < peak_capacity / 4,
            "expected capacity to shrink below {}, got {shrunk_capacity}",
            peak_capacity / 4
        );
        assert!(shrunk_capacity >= MIN_STAGING_BUFFER_CAPACITY);
    }

    #[test]
    fn handle_device_lost_discards_pending_strips_and_recovers_cleanly() {
        let atlas = create_atlas_with_coalescing([HARDWARE_MAX_COALESCED_TILE_BYTES; 3]);
        let tile_size = Size::new(DevicePixels(16), DevicePixels(16));
        let first_bytes = vec![0x42; 16 * 16 * 4];
        let old_tile = atlas
            .get_or_insert_with(make_emoji_key(1), &mut || {
                Ok(Some((tile_size, Cow::Borrowed(&first_bytes))))
            })
            .unwrap()
            .unwrap();
        assert!(
            atlas
                .state
                .borrow()
                .backend
                .staging
                .slots
                .iter()
                .any(|slot| slot.active.is_some()),
            "expected pending strip before device loss"
        );

        let mut new_device: Option<ID3D11Device> = None;
        let mut new_context: Option<ID3D11DeviceContext> = None;
        // SAFETY: creating an isolated WARP device for recovery verification.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut new_device),
                None,
                Some(&mut new_context),
            )
        }
        .expect("failed to create replacement WARP device");
        let new_device = new_device.unwrap();
        let new_context = new_context.unwrap();

        atlas.handle_device_lost(&new_device, &new_context);
        atlas.state.borrow_mut().backend.max_coalesced_by_kind =
            [HARDWARE_MAX_COALESCED_TILE_BYTES; 3];

        {
            let state = atlas.state.borrow();
            assert!(
                state
                    .backend
                    .staging
                    .slots
                    .iter()
                    .all(|slot| slot.active.is_none())
            );
            assert_eq!(state.backend.staging.used, 0);
        }
        assert!(atlas.get_texture_view(old_tile.texture_id).is_none());

        let recovered_bytes = vec![0x9E; 16 * 16 * 4];
        let recovered_tile = atlas
            .get_or_insert_with(make_emoji_key(2), &mut || {
                Ok(Some((tile_size, Cow::Borrowed(&recovered_bytes))))
            })
            .unwrap()
            .unwrap();
        let (tex_w, _, tex_bpp, gpu_bytes) =
            readback_atlas_texture(&atlas, recovered_tile.texture_id);
        assert_eq!(
            extract_tile_bytes(&gpu_bytes, tex_w, tex_bpp, recovered_tile.bounds),
            recovered_bytes
        );
    }

    #[test]
    fn pending_strips_flush_before_row_backed_page_growth() {
        let atlas = create_atlas_with_coalescing([HARDWARE_MAX_COALESCED_TILE_BYTES; 3]);
        let small_size = Size::new(DevicePixels(32), DevicePixels(32));
        let mut tiles = Vec::new();
        for id in 0..4usize {
            let pattern: Vec<u8> = (0..(32 * 32 * 4) as usize)
                .map(|idx| ((idx.wrapping_mul(23).wrapping_add(id * 41 + 7)) & 0xFF) as u8)
                .collect();
            let tile = atlas
                .get_or_insert_with(make_emoji_key(id), &mut || {
                    Ok(Some((small_size, Cow::Borrowed(&pattern))))
                })
                .unwrap()
                .unwrap();
            tiles.push((tile, pattern));
        }
        let page_id = tiles[0].0.texture_id;
        assert_eq!(atlas.texture_bytes(page_id), 512 * 128 * 4);
        assert!(
            atlas
                .state
                .borrow()
                .backend
                .staging
                .slots
                .iter()
                .any(|slot| slot.active.is_some_and(|strip| strip.texture_id == page_id)),
            "expected pending strip on short glyph page before growth"
        );

        let tall_size = Size::new(DevicePixels(512), DevicePixels(128));
        let tall_pattern: Vec<u8> = (0..(512 * 128 * 4) as usize)
            .map(|idx| ((idx.wrapping_mul(13).wrapping_add(0x5A)) & 0xFF) as u8)
            .collect();
        let tall_tile = atlas
            .get_or_insert_with(make_emoji_key(100), &mut || {
                Ok(Some((tall_size, Cow::Borrowed(&tall_pattern))))
            })
            .unwrap()
            .unwrap();
        assert_eq!(tall_tile.texture_id, page_id);
        assert_eq!(atlas.texture_bytes(page_id), 512 * 512 * 4);

        let (tex_w, tex_h, tex_bpp, gpu_bytes) = readback_atlas_texture(&atlas, page_id);
        assert_eq!((tex_w, tex_h, tex_bpp), (512, 512, 4));
        for (tile, expected) in &tiles {
            assert_eq!(
                extract_tile_bytes(&gpu_bytes, tex_w, tex_bpp, tile.bounds),
                *expected
            );
        }
        assert_eq!(
            extract_tile_bytes(&gpu_bytes, tex_w, tex_bpp, tall_tile.bounds),
            tall_pattern
        );
    }
}
