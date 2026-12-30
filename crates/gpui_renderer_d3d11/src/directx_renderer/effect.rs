//! Runs [`gpui::BackdropEffect`]s: copies the frame below each effect, then runs its compute and draw steps.

use std::{
    rc::{Rc, Weak},
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gpui::{
    BackdropEffect, Bounds, DamageRegion, EffectBinding, EffectBlend, EffectBuild, EffectContents,
    EffectEntryPoints, EffectFormat, EffectImage, EffectPrograms, EffectShader, EffectSource,
    EffectState, EffectStep, EffectTarget, EffectTexture, EffectTexturePool, MAX_DAMAGE_REGIONS,
    PaintCustom, PlacedEffect, ScaledPixels, Scene, effect_scissor,
};
use gpui_util::{collections::FxHashMap, defer};
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            D3D11_SRV_DIMENSION_BUFFEREX, D3D11_SRV_DIMENSION_TEXTURE2D,
        },
        Direct3D11::*,
        Dxgi::Common::{
            DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_TYPELESS,
            DXGI_SAMPLE_DESC,
        },
    },
    core::Interface as _,
};

use super::effect_shaders::{Bytecode, COMPILER, CONSTANTS_SLOT, Program};
use super::{SharedShaders, create_immutable_constant_buffer, create_linear_clamp_sampler, rect};

/// How many frames a temporary texture or buffer survives without being used.
const IDLE_FRAMES: u64 = 2;
/// How long a window may keep its last frame while shaders are compiled.
const LONGEST_WAIT: Duration = Duration::from_millis(250);
/// The first uniform slot that a shader can't use.
const MAX_UNIFORM_SLOT: u32 = CONSTANTS_SLOT;
const MAX_SAMPLERS: u32 = D3D11_COMMONSHADER_SAMPLER_SLOT_COUNT;
const MAX_UNIFORM_BYTES: usize = 64 << 10;
const MAX_STORAGE_BYTES: usize = 128 << 20;
const MAX_EFFECT_IMAGE_DEPTH: usize = 16;
/// Small dynamic buffers up to this size cache their uploaded bits so repeated steps skip `Map`.
const MAX_CACHED_BUFFER_BYTES: usize = 2048;
/// Caps how many small cached buffers are retained across steps in a frame.
const MAX_CACHED_BUFFERS: usize = 64;
const FRAME_UNIFORM_CHUNK_BYTES: usize = 256;
const FRAME_UNIFORM_CHUNK_WORDS: usize = FRAME_UNIFORM_CHUNK_BYTES / 4;
const FRAME_UNIFORM_CHUNK_CONSTANTS: u32 = 16;
const INITIAL_FRAME_UNIFORM_CHUNKS: usize = 16;
const MAX_FRAME_UNIFORM_CHUNKS: usize = 256;
const MAX_FRAME_UNIFORM_ENTRY_WORDS: usize = 512;
const FRAME_UNIFORM_INDEX_LEN: usize = 512;
const KEPT_POOL_MAX_BYTES: u64 = 16 * 1024 * 1024;
const NO_SHADER_INDEX: u32 = u32::MAX;
const TRACKED_PS_SRVS: usize = 16;
const TRACKED_CS_SRVS: usize = 8;
const SHADER_FAST_CACHE_LEN: usize = 64;
const PREPARED_FALLBACK_BIT: u32 = 1 << 31;

/// Packed `(chunk_offset << 8) | chunk_count` inside [`FrameUniformTable`], or `u32::MAX` for none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UniformRange(u32);

impl UniformRange {
    const NONE: Self = Self(u32::MAX);

    #[inline]
    fn new(chunk_offset: u16, chunk_count: u16) -> Self {
        debug_assert!(usize::from(chunk_offset) < MAX_FRAME_UNIFORM_CHUNKS);
        debug_assert!(chunk_count > 0 && chunk_count <= 255);
        Self((u32::from(chunk_offset) << 8) | u32::from(chunk_count))
    }

    #[inline]
    fn is_some(self) -> bool {
        self.0 != u32::MAX
    }

    #[inline]
    fn first_constant(self) -> u32 {
        (self.0 >> 8) * FRAME_UNIFORM_CHUNK_CONSTANTS
    }

    #[inline]
    fn num_constants(self) -> u32 {
        (self.0 & 0xff) * FRAME_UNIFORM_CHUNK_CONSTANTS
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StageBindings {
    cbv_mask: u16,
    srv_mask: u16,
    sampler_mask: u16,
}

impl StageBindings {
    const ALL: Self = Self {
        cbv_mask: u16::MAX,
        srv_mask: u16::MAX,
        sampler_mask: u16::MAX,
    };

    #[inline]
    fn uses_cbv(self, slot: usize) -> bool {
        slot < 16 && (self.cbv_mask & (1u16 << slot)) != 0
    }

    #[inline]
    fn uses_srv(self, slot: usize) -> bool {
        slot >= 16 || (self.srv_mask & (1u16 << slot)) != 0
    }

    #[inline]
    fn uses_sampler(self, slot: usize) -> bool {
        slot >= 16 || (self.sampler_mask & (1u16 << slot)) != 0
    }
}

#[derive(Clone, Copy)]
struct PreparedEffect {
    step_start: u32,
    step_len: u32,
    has_unprepared_images: bool,
}

impl PreparedEffect {
    const EMPTY: Self = Self {
        step_start: 0,
        step_len: 0,
        has_unprepared_images: true,
    };
}

#[derive(Clone, Copy)]
struct PreparedStep {
    shader_index: u32,
    const_range: UniformRange,
    uniform_start: u32,
    uniform_len_and_flags: u32,
}

impl PreparedStep {
    const SKIPPED: Self = Self {
        shader_index: NO_SHADER_INDEX,
        const_range: UniformRange::NONE,
        uniform_start: 0,
        uniform_len_and_flags: PREPARED_FALLBACK_BIT,
    };

    #[inline]
    fn new(
        shader_index: u32,
        const_range: UniformRange,
        uniform_start: u32,
        uniform_len: u32,
        needs_fallback: bool,
    ) -> Self {
        debug_assert!(uniform_len & PREPARED_FALLBACK_BIT == 0);
        Self {
            shader_index,
            const_range,
            uniform_start,
            uniform_len_and_flags: uniform_len
                | if needs_fallback {
                    PREPARED_FALLBACK_BIT
                } else {
                    0
                },
        }
    }

    #[inline]
    fn uniform_len(self) -> usize {
        (self.uniform_len_and_flags & !PREPARED_FALLBACK_BIT) as usize
    }

    #[inline]
    fn needs_fallback(self) -> bool {
        (self.uniform_len_and_flags & PREPARED_FALLBACK_BIT) != 0
    }
}

#[derive(Clone, Copy)]
struct ShaderCacheSlot {
    source: usize,
    entry_a_ptr: usize,
    entry_b_ptr: usize,
    entry_a_len: usize,
    entry_b_len: usize,
    shader_index: u32,
}

impl ShaderCacheSlot {
    const EMPTY: Self = Self {
        source: 0,
        entry_a_ptr: 0,
        entry_b_ptr: 0,
        entry_a_len: 0,
        entry_b_len: 0,
        shader_index: NO_SHADER_INDEX,
    };
}

#[inline]
fn shader_fast_key(
    source: &EffectSource,
    entry_points: EffectEntryPoints,
) -> (usize, usize, usize, usize, usize, usize) {
    let source_key = source.key();
    let (entry_a_ptr, entry_b_ptr, entry_a_len, entry_b_len) = match entry_points {
        EffectEntryPoints::Draw { vertex, fragment } => (
            vertex.as_ptr() as usize,
            fragment.as_ptr() as usize,
            vertex.len(),
            fragment.len(),
        ),
        EffectEntryPoints::Compute(entry) => (entry.as_ptr() as usize, 0, entry.len(), 0),
    };
    let slot = ((source_key ^ entry_a_ptr.rotate_left(17) ^ entry_b_ptr.rotate_left(31)) >> 3)
        & (SHADER_FAST_CACHE_LEN - 1);
    (
        source_key,
        entry_a_ptr,
        entry_b_ptr,
        entry_a_len,
        entry_b_len,
        slot,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ViewportAfterEffects {
    Unchanged,
    FrameDefault,
    NeedsRestore,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct EffectDirtyState {
    pub(super) draw_ran: bool,
    pub(super) viewport: ViewportAfterEffects,
    pub(super) scissor_changed: bool,
    pub(super) vs_cbv0_dirty: bool,
    pub(super) vs_cbv1_dirty: bool,
    pub(super) ps_cbv0_dirty: bool,
    pub(super) path_srvs_dirty: bool,
}

#[derive(Clone, Copy)]
pub(super) struct GpuContext<'a> {
    pub(super) device: &'a ID3D11Device,
    pub(super) context: &'a ID3D11DeviceContext,
    pub(super) context1: Option<&'a ID3D11DeviceContext1>,
}

struct DrawTarget<'a> {
    view: &'a Option<ID3D11RenderTargetView>,
    target_res_ptr: usize,
    is_frame_target: bool,
    size: [u32; 2],
    scissors: &'a [DamageRegion],
}

/// GPU objects for backdrop effects, reused across frames.
pub(super) struct Effects {
    /// Whether the device can run compute shaders that write textures.
    supported: bool,
    warned_unsupported: bool,
    /// Whether to wait for shaders. A window draws without them until they are compiled.
    pub(super) waits_for_shaders: bool,
    /// The last effects couldn't be drawn, so the app is told to do without.
    refused: bool,
    /// Since when the window keeps its last frame, because the next one would lack a part of a group.
    waits_since: Option<Instant>,
    /// Exists while effects of the last frame that had any lack shaders, and is set once those are compiled.
    ready: Option<Arc<AtomicBool>>,
    /// Whether a shader that the current frame needs can't run, other than a generated one.
    has_broken_shader: bool,
    /// The last frame lacks effects whose shaders weren't ready.
    incomplete: bool,
    on_ready: Option<Arc<dyn Fn() + Send + Sync>>,
    reported: Vec<String>,
    shaders: Arc<SharedShaders>,
    local_shaders: FxHashMap<Program, Option<u32>>,
    shader_fast_cache: [ShaderCacheSlot; SHADER_FAST_CACHE_LEN],
    shader_table: Vec<Option<Shaders>>,
    free_shader_slots: Vec<u32>,
    local_generated: EffectPrograms,
    shared_sampler: Option<ID3D11SamplerState>,
    fixed: Option<FixedState>,
    snapshot: Option<Rc<Texture>>,
    #[cfg(test)]
    pub(super) dispatches: usize,
    #[cfg(test)]
    pub(super) buffer_maps: usize,
    #[cfg(test)]
    pub(super) vs_srv_unbinds: usize,
    pub(super) pool: EffectTexturePool<EffectTexture, Rc<Texture>>,
    images: FxHashMap<*const EffectImage, CachedImage>,
    kept_pool: Vec<PooledKeptTexture>,
    kept_pool_bytes: u64,
    frame_uniforms: FrameUniformTable,
    prepared_effects: Vec<PreparedEffect>,
    prepared_steps: Vec<PreparedStep>,
    prepared_uniforms: Vec<UniformRange>,
    run_texture_scratch: Vec<Vec<Rc<Texture>>>,
    buffers: Vec<PooledBuffer>,
    in_use_buffers: Vec<usize>,
    wanted: Vec<Wanted>,
}

struct PooledKeptTexture {
    description: EffectTexture,
    texture: Rc<Texture>,
    last_frame: u64,
}

/// What a step runs.
type Wanted = (EffectSource, EffectEntryPoints);

#[derive(Default)]
struct EffectScan {
    has_generated: bool,
    uses_kept: bool,
    reads_frame: bool,
    has_unprepared_images: bool,
}

struct StepScan<'a> {
    textures: &'a [EffectTexture],
    steps: &'a [EffectStep],
    image: Option<EffectTexture>,
    depth: usize,
}

struct StepPrep<'a> {
    table: Option<&'a mut FrameUniformTable>,
    record: Option<(&'a mut Vec<PreparedStep>, &'a mut Vec<UniformRange>)>,
    skip_before: usize,
}

fn pack_step_const(
    step: &EffectStep,
    uses_const_slot: bool,
    table: Option<&mut FrameUniformTable>,
) -> (UniformRange, bool) {
    if !uses_const_slot {
        return (UniformRange::NONE, false);
    }
    let values = match step {
        EffectStep::Compute {
            workgroups: [x, y], ..
        } => [*x, *y, 1, 0],
        EffectStep::Draw { vertices, .. } => {
            if vertices.start == 0 {
                return (UniformRange::NONE, false);
            }
            [vertices.start, 0, 0, 0]
        }
        EffectStep::Program {
            vertices,
            instances,
            ..
        } => {
            if vertices.start == 0 && instances.start == 0 {
                return (UniformRange::NONE, false);
            }
            [vertices.start, instances.start, 0, 0]
        }
    };
    match table.and_then(|table| table.pack(&values.map(f32::from_bits))) {
        Some(range) => (range, false),
        None => (UniformRange::NONE, true),
    }
}

#[derive(Clone, Copy)]
enum ResolvedUniforms<'a> {
    Prepared(&'a [UniformRange]),
    Fallback {
        inline: &'a [ResolvedBinding; 16],
        overflow: Option<&'a [(usize, ResolvedBinding)]>,
    },
}

struct ComputeStepState<'a> {
    step: &'a EffectStep,
    sources: &'a Sources<'a>,
    shader_index: usize,
    workgroups: [u32; 2],
    const_binding: ResolvedBinding,
    uniforms: ResolvedUniforms<'a>,
}

struct DrawStepState<'a> {
    step: &'a EffectStep,
    sources: &'a Sources<'a>,
    shader_index: usize,
    const_binding: ResolvedBinding,
    is_zero_constants: bool,
    uniforms: ResolvedUniforms<'a>,
    target: DrawTarget<'a>,
}

#[derive(Clone)]
enum Shaders {
    Draw(
        ID3D11VertexShader,
        ID3D11PixelShader,
        StageBindings,
        StageBindings,
    ),
    Compute(ID3D11ComputeShader, StageBindings),
}

/// The shaders of effects that one device created, or `None` for those that it can't.
#[derive(Default)]
pub(super) struct EffectShaders {
    programs: FxHashMap<Program, Option<Shaders>>,
    /// The generated shaders in `programs`.
    generated: EffectPrograms,
}

/// State objects that are the same for every effect.
struct FixedState {
    sampler: Option<ID3D11SamplerState>,
    replace: ID3D11BlendState,
    source_over: ID3D11BlendState,
    zero_constants: Option<ID3D11Buffer>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetBinding {
    Unknown,
    Unbound,
    View(usize),
}

/// Deduplicates pipeline state across consecutive steps and effects across a frame.
pub(super) struct EffectPassState {
    topology_set: bool,
    depth_disabled: bool,
    draw_ran: bool,
    dirty_vs_cbv0: bool,
    dirty_vs_cbv1: bool,
    dirty_ps_cbv0: bool,
    dirty_path_srvs: bool,
    blend: Option<EffectBlend>,
    viewport: Option<[u32; 2]>,
    scissor: Option<DamageRegion>,
    target: TargetBinding,
    target_res_ptr: usize,
    vs_ptr: usize,
    ps_ptr: usize,
    cs_ptr: usize,
    vs_zero_constants_bound: bool,
    ps_samplers_mask: u16,
    cs_samplers_mask: u16,
    vs_cbv_slots: [u32; CONSTANTS_SLOT as usize + 1],
    ps_cbv_slots: [u32; CONSTANTS_SLOT as usize],
    cs_cbv_slots: [u32; CONSTANTS_SLOT as usize + 1],
    ps_srv_ptrs: [usize; TRACKED_PS_SRVS],
    ps_srv_res_ptrs: [usize; TRACKED_PS_SRVS],
    cs_srv_ptrs: [usize; TRACKED_CS_SRVS],
    cs_srv_res_ptrs: [usize; TRACKED_CS_SRVS],
    cs_uav_res_ptr: usize,
    cs_uav_view_ptr: usize,
    max_vs_srv: usize,
    max_ps_srv: usize,
    max_cs_srv: usize,
    snapshot_valid: Option<DamageRegion>,
}

impl EffectPassState {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self {
            topology_set: false,
            ps_samplers_mask: 0,
            ..Self::with_frame_defaults()
        }
    }

    /// Starts with the triangle-strip topology and linear-clamp PS sampler slot 0 already bound
    /// by `bind_frame`.
    pub(super) fn with_frame_defaults() -> Self {
        Self {
            topology_set: true,
            depth_disabled: false,
            draw_ran: false,
            dirty_vs_cbv0: false,
            dirty_vs_cbv1: false,
            dirty_ps_cbv0: false,
            dirty_path_srvs: false,
            blend: None,
            viewport: None,
            scissor: None,
            target: TargetBinding::Unknown,
            target_res_ptr: 0,
            vs_ptr: 0,
            ps_ptr: 0,
            cs_ptr: 0,
            vs_zero_constants_bound: false,
            ps_samplers_mask: 1,
            cs_samplers_mask: 0,
            vs_cbv_slots: [u32::MAX; CONSTANTS_SLOT as usize + 1],
            ps_cbv_slots: [u32::MAX; CONSTANTS_SLOT as usize],
            cs_cbv_slots: [u32::MAX; CONSTANTS_SLOT as usize + 1],
            ps_srv_ptrs: [0; TRACKED_PS_SRVS],
            ps_srv_res_ptrs: [0; TRACKED_PS_SRVS],
            cs_srv_ptrs: [0; TRACKED_CS_SRVS],
            cs_srv_res_ptrs: [0; TRACKED_CS_SRVS],
            cs_uav_res_ptr: 0,
            cs_uav_view_ptr: 0,
            max_vs_srv: 0,
            max_ps_srv: 0,
            max_cs_srv: 0,
            snapshot_valid: None,
        }
    }

    fn clear_ps_srv_cache(&mut self) {
        self.ps_srv_ptrs = [0; TRACKED_PS_SRVS];
        self.ps_srv_res_ptrs = [0; TRACKED_PS_SRVS];
    }

    fn clear_cs_srv_cache(&mut self) {
        self.cs_srv_ptrs = [0; TRACKED_CS_SRVS];
        self.cs_srv_res_ptrs = [0; TRACKED_CS_SRVS];
    }

    fn record_cs_srv(&mut self, slot: usize, view_ptr: usize, res_ptr: usize) {
        if slot < TRACKED_CS_SRVS {
            let overlaps_uav = res_ptr != 0 && self.cs_uav_res_ptr == res_ptr;
            // D3D11 forces a CS SRV slot to NULL when it overlaps a currently bound UAV, so keep
            // the cached view invalidated while retaining the resource pointer for hazard unbinds.
            self.cs_srv_ptrs[slot] = if overlaps_uav { 0 } else { view_ptr };
            self.cs_srv_res_ptrs[slot] = res_ptr;
        }
        self.max_cs_srv = self.max_cs_srv.max(slot + 1);
    }

    fn record_ps_srv(&mut self, slot: usize, view_ptr: usize, res_ptr: usize) {
        if slot < TRACKED_PS_SRVS {
            let overlaps_rtv = res_ptr != 0 && self.target_res_ptr == res_ptr;
            self.ps_srv_ptrs[slot] = if overlaps_rtv { 0 } else { view_ptr };
            self.ps_srv_res_ptrs[slot] = res_ptr;
        }
        self.max_ps_srv = self.max_ps_srv.max(slot + 1);
        if slot >= 2 {
            self.dirty_path_srvs = true;
        }
    }

    fn record_vs_srv(&mut self, slot: usize) {
        self.max_vs_srv = self.max_vs_srv.max(slot + 1);
        if slot >= 2 {
            self.dirty_path_srvs = true;
        }
    }

    fn unbind_cs_uav(&mut self, context: &ID3D11DeviceContext) {
        if self.cs_uav_res_ptr != 0 {
            // SAFETY: the immediate context is live and slot 0 accepts a null UAV.
            unsafe {
                context.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            }
            self.cs_uav_res_ptr = 0;
            self.cs_uav_view_ptr = 0;
        }
    }

    fn unbind_cs_srv_for_resource(&mut self, context: &ID3D11DeviceContext, res_ptr: usize) {
        if self.max_cs_srv == 0 || res_ptr == 0 {
            return;
        }
        let tracked = self.max_cs_srv.min(TRACKED_CS_SRVS);
        let mut first = usize::MAX;
        let mut last = 0usize;
        for slot in 0..tracked {
            if self.cs_srv_res_ptrs[slot] == res_ptr {
                first = first.min(slot);
                last = slot;
            }
        }
        if first != usize::MAX {
            const UNBOUND: [Option<ID3D11ShaderResourceView>; TRACKED_CS_SRVS] =
                [const { None }; TRACKED_CS_SRVS];
            let count = last - first + 1;
            // SAFETY: `context` is live and `first..=last` lies within D3D11 SRV slots.
            unsafe {
                context.CSSetShaderResources(first as u32, Some(&UNBOUND[..count]));
            }
            for slot in first..=last {
                self.cs_srv_ptrs[slot] = 0;
                self.cs_srv_res_ptrs[slot] = 0;
            }
            while self.max_cs_srv > 0
                && self.max_cs_srv <= TRACKED_CS_SRVS
                && self.cs_srv_ptrs[self.max_cs_srv - 1] == 0
                && self.cs_srv_res_ptrs[self.max_cs_srv - 1] == 0
            {
                self.max_cs_srv -= 1;
            }
        }
        if self.max_cs_srv > TRACKED_CS_SRVS {
            let overflow = self.max_cs_srv - TRACKED_CS_SRVS;
            // SAFETY: `context` is live and slot ranges are within D3D11 limits.
            unsafe {
                unbind_shader_resources_from(TRACKED_CS_SRVS, overflow, |slot, unbound| {
                    context.CSSetShaderResources(slot, Some(unbound));
                });
            }
            self.max_cs_srv = tracked;
            while self.max_cs_srv > 0
                && self.cs_srv_ptrs[self.max_cs_srv - 1] == 0
                && self.cs_srv_res_ptrs[self.max_cs_srv - 1] == 0
            {
                self.max_cs_srv -= 1;
            }
        }
    }

    fn unbind_compute_resources(&mut self, context: &ID3D11DeviceContext) {
        self.unbind_cs_uav(context);
        if self.max_cs_srv > 0 {
            // SAFETY: the immediate context is live and slot ranges are within D3D11 limits.
            unsafe {
                unbind_shader_resources(self.max_cs_srv, |slot, unbound| {
                    context.CSSetShaderResources(slot, Some(unbound));
                });
            }
            self.max_cs_srv = 0;
            self.clear_cs_srv_cache();
        }
    }

    fn unbind_vs_srvs(&mut self, context: &ID3D11DeviceContext) -> bool {
        if self.max_vs_srv == 0 {
            return false;
        }
        if self.max_vs_srv > 2 {
            self.dirty_path_srvs = true;
        }
        // SAFETY: the immediate context is live and slot ranges are within D3D11 limits.
        unsafe {
            unbind_shader_resources(self.max_vs_srv, |slot, unbound| {
                context.VSSetShaderResources(slot, Some(unbound));
            });
        }
        self.max_vs_srv = 0;
        true
    }

    fn unbind_ps_srv_for_resource(&mut self, context: &ID3D11DeviceContext, res_ptr: usize) {
        if self.max_ps_srv == 0 || res_ptr == 0 {
            return;
        }
        let tracked = self.max_ps_srv.min(TRACKED_PS_SRVS);
        let mut first = usize::MAX;
        let mut last = 0usize;
        for slot in 0..tracked {
            if self.ps_srv_res_ptrs[slot] == res_ptr {
                first = first.min(slot);
                last = slot;
            }
        }
        if first != usize::MAX {
            const UNBOUND: [Option<ID3D11ShaderResourceView>; TRACKED_PS_SRVS] =
                [const { None }; TRACKED_PS_SRVS];
            let count = last - first + 1;
            // SAFETY: `context` is live and `first..=last` lies within D3D11 SRV slots.
            unsafe {
                context.PSSetShaderResources(first as u32, Some(&UNBOUND[..count]));
            }
            for slot in first..=last {
                self.ps_srv_ptrs[slot] = 0;
                self.ps_srv_res_ptrs[slot] = 0;
            }
            while self.max_ps_srv > 0
                && self.max_ps_srv <= TRACKED_PS_SRVS
                && self.ps_srv_ptrs[self.max_ps_srv - 1] == 0
                && self.ps_srv_res_ptrs[self.max_ps_srv - 1] == 0
            {
                self.max_ps_srv -= 1;
            }
        }
        if self.max_ps_srv > TRACKED_PS_SRVS {
            let overflow = self.max_ps_srv - TRACKED_PS_SRVS;
            // SAFETY: `context` is live and slot ranges are within D3D11 limits.
            unsafe {
                unbind_shader_resources_from(TRACKED_PS_SRVS, overflow, |slot, unbound| {
                    context.PSSetShaderResources(slot, Some(unbound));
                });
            }
            self.max_ps_srv = tracked;
            while self.max_ps_srv > 0
                && self.ps_srv_ptrs[self.max_ps_srv - 1] == 0
                && self.ps_srv_res_ptrs[self.max_ps_srv - 1] == 0
            {
                self.max_ps_srv -= 1;
            }
        }
    }

    fn unbind_draw_srvs(&mut self, context: &ID3D11DeviceContext) -> bool {
        let unbound_vs = self.unbind_vs_srvs(context);
        if self.max_ps_srv > 0 {
            if self.max_ps_srv > 2 {
                self.dirty_path_srvs = true;
            }
            // SAFETY: the immediate context is live and slot ranges are within D3D11 limits.
            unsafe {
                unbind_shader_resources(self.max_ps_srv, |slot, unbound| {
                    context.PSSetShaderResources(slot, Some(unbound));
                });
            }
            self.max_ps_srv = 0;
            self.clear_ps_srv_cache();
        }
        unbound_vs
    }
}

/// Flushes contiguous dirty SRVs with zero COM clones for single-slot updates and a stack-backed
/// batch for 2..=16 consecutive slots.
struct SrvBatch<'a> {
    start: usize,
    len: usize,
    views: [Option<&'a Option<ID3D11ShaderResourceView>>; TRACKED_PS_SRVS],
}

impl<'a> SrvBatch<'a> {
    fn new() -> Self {
        Self {
            start: 0,
            len: 0,
            views: [None; TRACKED_PS_SRVS],
        }
    }

    fn push(
        &mut self,
        slot: usize,
        view: &'a Option<ID3D11ShaderResourceView>,
        flush: &mut impl FnMut(u32, &[Option<ID3D11ShaderResourceView>]),
    ) {
        if self.len > 0 && (slot != self.start + self.len || self.len == TRACKED_PS_SRVS) {
            self.flush(flush);
        }
        if self.len == 0 {
            self.start = slot;
        }
        self.views[self.len] = Some(view);
        self.len += 1;
    }

    fn flush(&mut self, flush: &mut impl FnMut(u32, &[Option<ID3D11ShaderResourceView>])) {
        if self.len == 0 {
            return;
        }
        if self.len == 1 {
            if let Some(view) = self.views[0] {
                flush(self.start as u32, slice::from_ref(view));
            }
        } else {
            let mut cloned: [Option<ID3D11ShaderResourceView>; TRACKED_PS_SRVS] =
                [const { None }; TRACKED_PS_SRVS];
            for (dst, src) in cloned[..self.len].iter_mut().zip(&self.views[..self.len]) {
                if let Some(view) = src {
                    *dst = (*view).clone();
                }
            }
            flush(self.start as u32, &cloned[..self.len]);
        }
        self.len = 0;
    }
}

#[derive(Clone, Copy)]
enum ResolvedBinding {
    None,
    Table(UniformRange),
    Fallback(usize),
}

fn hash_f32_slice(values: &[f32]) -> u64 {
    let mut key = gpui::PrimitiveKey::new(values.len() as u64);
    let mut chunks = values.chunks_exact(4);
    for chunk in &mut chunks {
        key = key.floats([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    let remainder = chunks.remainder();
    if !remainder.is_empty() {
        let mut tail = [0u32; 4];
        for (slot, value) in tail.iter_mut().zip(remainder) {
            *slot = value.to_bits();
        }
        key = key.fields(tail);
    }
    key.finish()
}

fn entry_matches_values(words: &[u32], chunk_offset: u16, word_len: u16, values: &[f32]) -> bool {
    if usize::from(word_len) != values.len() {
        return false;
    }
    let start = usize::from(chunk_offset) * FRAME_UNIFORM_CHUNK_WORDS;
    words[start..start + values.len()]
        .iter()
        .zip(values)
        .all(|(&word, value)| word == value.to_bits())
}

#[derive(Clone, Copy)]
struct UniformIndexEntry {
    hash: u64,
    generation: u32,
    entry_index: u16,
}

impl UniformIndexEntry {
    const EMPTY: Self = Self {
        hash: 0,
        generation: 0,
        entry_index: u16::MAX,
    };
}

#[derive(Default)]
struct FrameUniformTable {
    buffer: Option<ID3D11Buffer>,
    capacity_chunks: usize,
    uploaded: Vec<u32>,
    staging: Vec<u32>,
    index: Vec<UniformIndexEntry>,
    generation: u32,
    /// `(chunk_offset, word_len, probe_slot)` for each unique uniform packed in the current frame.
    entries: Vec<(u16, u16, u16)>,
    active: bool,
    last_frame: u64,
}

impl FrameUniformTable {
    fn begin_pack(&mut self) {
        self.staging.clear();
        self.entries.clear();
        if self.index.is_empty() {
            self.index
                .resize(FRAME_UNIFORM_INDEX_LEN, UniformIndexEntry::EMPTY);
            self.generation = 1;
        } else {
            self.generation = self.generation.wrapping_add(1);
            if self.generation == 0 {
                self.index.fill(UniformIndexEntry::EMPTY);
                self.generation = 1;
            }
        }
        self.active = false;
    }

    fn checkpoint(&self) -> (usize, usize) {
        (self.staging.len(), self.entries.len())
    }

    fn rollback(&mut self, (staging_len, entries_len): (usize, usize)) {
        if self.entries.len() > entries_len {
            // Entries in `entries_len..` are strictly the newest tail inserted since `checkpoint`,
            // so clearing their probe slots restores the exact open-addressing layout at `checkpoint`.
            for (_, _, probe_slot) in self.entries.drain(entries_len..) {
                self.index[usize::from(probe_slot)].generation = 0;
            }
        }
        self.staging.truncate(staging_len);
    }

    fn pack(&mut self, values: &[f32]) -> Option<UniformRange> {
        if values.len() > MAX_FRAME_UNIFORM_ENTRY_WORDS {
            return None;
        }
        let chunk_count = values.len().max(1).div_ceil(FRAME_UNIFORM_CHUNK_WORDS);
        let hash = hash_f32_slice(values);
        let mask = FRAME_UNIFORM_INDEX_LEN - 1;
        let generation = self.generation;
        let mut probe = (hash as usize) & mask;
        loop {
            let entry = self.index[probe];
            if entry.generation != generation {
                let chunk_offset = self.staging.len() / FRAME_UNIFORM_CHUNK_WORDS;
                if self.entries.len() >= MAX_FRAME_UNIFORM_CHUNKS
                    || chunk_offset + chunk_count > MAX_FRAME_UNIFORM_CHUNKS
                {
                    return None;
                }
                let entry_index = self.entries.len() as u16;
                self.entries
                    .push((chunk_offset as u16, values.len() as u16, probe as u16));
                let start = self.staging.len();
                let end = start + chunk_count * FRAME_UNIFORM_CHUNK_WORDS;
                self.staging.reserve(end - start);
                self.staging.extend(values.iter().map(|v| v.to_bits()));
                self.staging.resize(end, 0);
                self.index[probe] = UniformIndexEntry {
                    hash,
                    generation,
                    entry_index,
                };
                return Some(UniformRange::new(chunk_offset as u16, chunk_count as u16));
            }
            if entry.hash == hash {
                let (chunk_offset, word_len, _) = self.entries[usize::from(entry.entry_index)];
                if entry_matches_values(&self.staging, chunk_offset, word_len, values) {
                    return Some(UniformRange::new(chunk_offset, chunk_count as u16));
                }
            }
            probe = (probe + 1) & mask;
        }
    }

    fn upload(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        frame: u64,
    ) -> Result<bool> {
        let used_chunks = self.staging.len() / FRAME_UNIFORM_CHUNK_WORDS;
        if used_chunks == 0 {
            self.active = false;
            return Ok(false);
        }
        self.last_frame = frame;
        let needed = used_chunks
            .next_power_of_two()
            .clamp(INITIAL_FRAME_UNIFORM_CHUNKS, MAX_FRAME_UNIFORM_CHUNKS);
        let mut reallocated = false;
        if self.buffer.is_none() || self.capacity_chunks < needed {
            let byte_width = (needed * FRAME_UNIFORM_CHUNK_BYTES) as u32;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: byte_width,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut buffer = None;
            // SAFETY: `desc` and `buffer` live through the call.
            unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }
                .context("creating frame effect uniform table")?;
            self.buffer = buffer;
            self.capacity_chunks = needed;
            reallocated = true;
        }
        if !reallocated && self.staging == self.uploaded {
            self.active = true;
            return Ok(false);
        }
        let buffer = self
            .buffer
            .as_ref()
            .context("frame effect uniform table buffer missing")?;
        self.uploaded.clear();
        let mut dest = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `buffer` is a live dynamic constant buffer on `context`.
        unsafe {
            context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
        }
        let _unmap = defer(|| {
            // SAFETY: `Map` succeeded above and `buffer` stays alive while `_unmap` is live.
            unsafe { context.Unmap(buffer, 0) };
        });
        anyhow::ensure!(
            !dest.pData.is_null(),
            "dynamic effect uniform table map returned null data pointer"
        );
        // SAFETY: `dest.pData` has capacity `capacity_chunks * 256 >= self.staging.len() * 4`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.staging.as_ptr().cast::<u8>(),
                dest.pData.cast::<u8>(),
                self.staging.len() * 4,
            );
        }
        drop(_unmap);
        std::mem::swap(&mut self.uploaded, &mut self.staging);
        self.active = true;
        Ok(true)
    }

    fn slot_for(&self, values: &[f32]) -> Option<UniformRange> {
        if !self.active || values.len() > MAX_FRAME_UNIFORM_ENTRY_WORDS {
            return None;
        }
        let chunk_count = values.len().max(1).div_ceil(FRAME_UNIFORM_CHUNK_WORDS);
        let hash = hash_f32_slice(values);
        let mask = FRAME_UNIFORM_INDEX_LEN - 1;
        let generation = self.generation;
        let mut probe = (hash as usize) & mask;
        loop {
            let entry = self.index[probe];
            if entry.generation != generation {
                return None;
            }
            if entry.hash == hash {
                let (chunk_offset, word_len, _) = self.entries[usize::from(entry.entry_index)];
                if entry_matches_values(&self.uploaded, chunk_offset, word_len, values) {
                    return Some(UniformRange::new(chunk_offset, chunk_count as u16));
                }
            }
            probe = (probe + 1) & mask;
        }
    }

    fn release(&mut self) -> bool {
        let had = self.buffer.is_some()
            || self.uploaded.capacity() > 0
            || self.staging.capacity() > 0
            || self.index.capacity() > 0;
        self.buffer = None;
        self.capacity_chunks = 0;
        self.uploaded = Vec::new();
        self.staging = Vec::new();
        self.index = Vec::new();
        self.generation = 0;
        self.entries = Vec::new();
        self.active = false;
        self.last_frame = 0;
        had
    }

    fn is_allocated(&self) -> bool {
        self.buffer.is_some()
    }
}

/// A texture and a view of it for everything that its format allows.
pub(super) struct Texture {
    texture: ID3D11Texture2D,
    description: EffectTexture,
    whole: Option<ID3D11ShaderResourceView>,
    mips: Vec<MipViews>,
}

struct MipViews {
    source: Option<ID3D11ShaderResourceView>,
    storage: Option<ID3D11UnorderedAccessView>,
    target: Option<ID3D11RenderTargetView>,
}

struct CachedImage {
    owner: Weak<EffectImage>,
    description: EffectTexture,
    is_kept: bool,
    texture: Rc<Texture>,
}

/// A buffer that gets new contents when its uploaded values change.
struct PooledBuffer {
    kind: BufferKind,
    bytes: usize,
    buffer: Option<ID3D11Buffer>,
    view: Option<ID3D11ShaderResourceView>,
    in_use: bool,
    used_this_frame: bool,
    last_frame: u64,
    cached_hash: u64,
    cached_values: Vec<u32>,
}

impl PooledBuffer {
    fn matches(&self, hash: u64, values: &[f32]) -> bool {
        self.cached_hash == hash
            && self.cached_values.len() == values.len()
            && self
                .cached_values
                .iter()
                .zip(values)
                .all(|(&cached, value)| cached == value.to_bits())
    }

    fn remember(&mut self, hash: u64, values: &[f32], cacheable: bool) {
        self.cached_values.clear();
        if cacheable {
            self.cached_hash = hash;
            self.cached_values
                .extend(values.iter().map(|value| value.to_bits()));
        } else {
            self.cached_hash = 0;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BufferKind {
    Uniform,
    Storage,
}

/// The frame that effects read and draw to.
pub(super) struct Frame<'a> {
    pub(super) texture: &'a ID3D11Texture2D,
    pub(super) view: &'a Option<ID3D11RenderTargetView>,
    /// Whether the window shows the last frame until this one is presented.
    pub(super) shows_last: bool,
    pub(super) size: [u32; 2],
    /// The parts of the frame to redraw, which don't overlap.
    pub(super) regions: &'a [DamageRegion],
}

/// What a step's bindings can refer to.
struct Sources<'a> {
    textures: &'a [Rc<Texture>],
    snapshot: Option<&'a Rc<Texture>>,
    /// The image that the steps belong to.
    image: Option<&'a Rc<Texture>>,
}

fn drawn_area(placed: &PlacedEffect, [width, height]: [u32; 2]) -> Option<DamageRegion> {
    effect_scissor(placed.effect.bounds, Some(&placed.clip), width, height).map(DamageRegion::from)
}

impl Effects {
    pub(super) fn new(
        device: &ID3D11Device,
        shaders: Arc<SharedShaders>,
        shared_sampler: Option<ID3D11SamplerState>,
        waits_for_shaders: bool,
    ) -> Self {
        Self {
            // SAFETY: the device is a live COM object.
            supported: unsafe { device.GetFeatureLevel() }.0 >= D3D_FEATURE_LEVEL_11_0.0,
            warned_unsupported: false,
            waits_for_shaders,
            refused: false,
            waits_since: None,
            ready: None,
            has_broken_shader: false,
            incomplete: false,
            on_ready: None,
            reported: Vec::new(),
            shaders,
            local_shaders: FxHashMap::default(),
            shader_fast_cache: [ShaderCacheSlot::EMPTY; SHADER_FAST_CACHE_LEN],
            shader_table: Vec::new(),
            free_shader_slots: Vec::new(),
            local_generated: EffectPrograms::default(),
            shared_sampler,
            fixed: None,
            snapshot: None,
            #[cfg(test)]
            dispatches: 0,
            #[cfg(test)]
            buffer_maps: 0,
            #[cfg(test)]
            vs_srv_unbinds: 0,
            pool: EffectTexturePool::default(),
            images: FxHashMap::default(),
            kept_pool: Vec::new(),
            kept_pool_bytes: 0,
            frame_uniforms: FrameUniformTable::default(),
            prepared_effects: Vec::new(),
            prepared_steps: Vec::new(),
            prepared_uniforms: Vec::new(),
            run_texture_scratch: Vec::new(),
            buffers: Vec::new(),
            in_use_buffers: Vec::new(),
            wanted: Vec::new(),
        }
    }

    /// Lets go of everything that belongs to the device.
    pub(super) fn release(&mut self) {
        self.shaders = Arc::default();
        self.local_shaders.clear();
        self.local_shaders.shrink_to_fit();
        self.shader_fast_cache.fill(ShaderCacheSlot::EMPTY);
        self.shader_table.clear();
        self.shader_table.shrink_to_fit();
        self.free_shader_slots = Vec::new();
        self.local_generated = EffectPrograms::default();
        self.shared_sampler = None;
        self.fixed = None;
        self.release_transient();
    }

    /// Releases transient frame/effect GPU resources (snapshot, pooled textures, cached images,
    /// and dynamic uniform/storage buffers) while preserving compiled shaders and fixed states.
    pub(super) fn release_transient(&mut self) {
        self.release_programs();
        self.snapshot = None;
        self.pool.clear();
        self.images.clear();
        self.images.shrink_to_fit();
        self.kept_pool.clear();
        self.kept_pool.shrink_to_fit();
        self.kept_pool_bytes = 0;
        self.frame_uniforms.release();
        self.prepared_effects = Vec::new();
        self.prepared_steps = Vec::new();
        self.prepared_uniforms = Vec::new();
        self.run_texture_scratch = Vec::new();
        self.buffers.clear();
        self.buffers.shrink_to_fit();
        self.in_use_buffers.clear();
        self.in_use_buffers.shrink_to_fit();
        self.wanted.clear();
        self.wanted.shrink_to_fit();
    }

    /// Releases transient GPU resources held between frames while keeping live effect images and
    /// compiled shaders cached.
    pub(super) fn release_idle(&mut self) -> bool {
        self.release_programs();
        let mut released = self.snapshot.take().is_some();
        if !self.pool.is_empty() {
            self.pool.clear();
            released = true;
        }
        if self.frame_uniforms.release() {
            released = true;
        }
        self.prepared_effects = Vec::new();
        self.prepared_steps = Vec::new();
        self.prepared_uniforms = Vec::new();
        self.run_texture_scratch = Vec::new();
        if !self.buffers.is_empty() || self.buffers.capacity() > 0 {
            self.buffers.clear();
            self.buffers.shrink_to_fit();
            released = true;
        }
        self.in_use_buffers.clear();
        self.in_use_buffers.shrink_to_fit();
        self.wanted.clear();
        self.wanted.shrink_to_fit();
        let before_images = self.images.len();
        self.images
            .retain(|_, image| image.owner.strong_count() > 0);
        if self.images.len() < before_images {
            released = true;
        }
        if self.images.is_empty() && self.images.capacity() > 0 {
            self.images.shrink_to_fit();
        }
        if !self.kept_pool.is_empty() || self.kept_pool.capacity() > 0 {
            self.kept_pool.clear();
            self.kept_pool.shrink_to_fit();
            self.kept_pool_bytes = 0;
            released = true;
        }
        released
    }

    #[cfg(test)]
    pub(super) fn has_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    #[cfg(test)]
    pub(super) fn cached_image_count(&self) -> usize {
        self.images.len()
    }

    #[cfg(test)]
    pub(super) fn buffer_count(&self) -> usize {
        self.buffers.len() + usize::from(self.frame_uniforms.is_allocated())
    }

    /// Starts over on a new device. Compiled shaders are kept, so nothing has to wait for them again.
    pub(super) fn recreate(
        &mut self,
        device: &ID3D11Device,
        shaders: Arc<SharedShaders>,
        shared_sampler: Option<ID3D11SamplerState>,
    ) {
        let bytes_limit = self.pool.bytes_limit;
        *self = Self {
            on_ready: self.on_ready.take(),
            ..Self::new(device, shaders, shared_sampler, self.waits_for_shaders)
        };
        self.pool.bytes_limit = bytes_limit;
    }

    pub(super) fn on_ready(&mut self, callback: Arc<dyn Fn() + Send + Sync>) {
        self.on_ready = Some(callback);
    }

    /// Whether effects are drawn. While shaders are compiled that a frame can't do without, and if they can't be
    /// compiled, the app is told that they aren't, so that it draws something else.
    pub(super) fn supported(&self) -> bool {
        self.supported
            && (!self.refused
                || self
                    .ready
                    .as_ref()
                    .is_some_and(|ready| ready.load(Ordering::Acquire)))
    }

    /// Whether the last effects couldn't be drawn, so that the app has to do without.
    pub(super) fn refused(&self) -> bool {
        self.refused
    }

    /// Has a shader compiled that a later frame will need.
    pub(super) fn prepare_shader(&self, shader: &EffectShader, entry_points: EffectEntryPoints) {
        if self.supported {
            let source = EffectSource::Shader(*shader);
            COMPILER.prepare(Program::new(&source, entry_points), &source);
        }
    }

    /// Whether everything that `effect` runs is compiled, and how to wait for what isn't.
    pub(super) fn state(&self, effect: &BackdropEffect) -> (EffectState, Option<EffectBuild>) {
        if !self.supported {
            return (EffectState::unsupported(), None);
        }
        let failed = |error: String| (EffectState::Failed(error.into()), None);
        let mut wanted = Vec::with_capacity(effect.steps.len());
        let mut scan = EffectScan::default();
        if let Err(error) = self.scan_and_collect_wanted(
            &effect.textures,
            &effect.steps,
            None,
            0,
            &mut wanted,
            &mut scan,
        ) {
            return failed(format!("{error:#}"));
        }
        let (state, build) = COMPILER.build(&wanted);
        if state == EffectState::Ready {
            let shaders = self.shaders.effects();
            for (source, entry_points) in &wanted {
                let program = Program::new(source, *entry_points);
                if matches!(shaders.programs.get(&program), Some(None)) {
                    return failed(cant_run(source, *entry_points));
                }
            }
        }
        (state, build)
    }

    /// Whether the last frame lacks effects that can be drawn soon.
    pub(super) fn incomplete(&self) -> bool {
        self.incomplete
    }

    /// How many effects ran so far.
    #[cfg(test)]
    pub(super) fn runs(&self) -> u64 {
        self.pool.run()
    }

    fn report(&mut self, message: String) {
        if !self.reported.contains(&message) {
            log::error!("skipping a backdrop effect: {message}");
            self.reported.truncate(63);
            self.reported.push(message);
        }
    }

    /// Prepares the effects of `scene` that are in `region` and returns which of its customs to run. Returns whether
    /// the scene must not be shown. If it is [`Self::refused`], the app was told that effects work and has to draw
    /// another one without them. Otherwise it should draw this one again, as a part of a group will be ready soon.
    pub(super) fn begin_frame(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        cbuffer_offsetting: bool,
        scene: &Scene,
        frame: &Frame<'_>,
        runs: &mut Vec<bool>,
    ) -> Result<bool> {
        runs.clear();
        self.prepared_effects.clear();
        self.prepared_steps.clear();
        self.prepared_uniforms.clear();
        self.release_programs();
        let has_effects = scene.customs.iter().any(|custom| custom.effect().is_some());
        if !has_effects && self.pool.frame() == 0 {
            return Ok(false);
        }
        self.release_unused(has_effects);
        self.incomplete = false;
        let waits_since = self.waits_since.take();
        if !has_effects {
            return Ok(false);
        }
        if !self.supported {
            if !std::mem::replace(&mut self.warned_unsupported, true) {
                log::warn!(
                    "the GPU has no compute shaders that write textures, so backdrop effects are not drawn"
                );
            }
            return Ok(false);
        }

        let was_supported = self.supported();
        self.has_broken_shader = false;
        let (mut visible, mut drawable, mut reads_frame) = (false, false, false);
        let mut lacks_part_of_group = false;
        // An app knows from `state` whether a generated shader can be drawn. Only the other effects decide whether it
        // has to do without effects.
        let (mut decides, mut lacks_shaders) = (false, false);
        runs.reserve(scene.customs.len());
        let mut table = std::mem::take(&mut self.frame_uniforms);
        let mut prepared_effects = std::mem::take(&mut self.prepared_effects);
        let mut prepared_steps = std::mem::take(&mut self.prepared_steps);
        let mut prepared_uniforms = std::mem::take(&mut self.prepared_uniforms);
        prepared_effects.reserve(scene.customs.len());
        if cbuffer_offsetting {
            table.begin_pack();
        } else {
            table.active = false;
        }
        let mut wanted = std::mem::take(&mut self.wanted);
        for custom in &scene.customs {
            let Some(placed) = custom.effect() else {
                runs.push(false);
                prepared_effects.push(PreparedEffect::EMPTY);
                continue;
            };
            let Some(drawn) = drawn_area(placed, frame.size) else {
                runs.push(false);
                prepared_effects.push(PreparedEffect::EMPTY);
                continue;
            };
            visible = true;
            let effect = &placed.effect;
            let runs_if_ready = frame
                .regions
                .iter()
                .any(|region| !drawn.intersect(*region).is_empty());
            let skip_before = if runs_if_ready && !effect.textures.is_empty() {
                self.pool.filtered_first(placed).unwrap_or(0)
            } else {
                0
            };
            wanted.clear();
            let mut scan = EffectScan::default();
            let step_start = prepared_steps.len();
            let uniform_start = prepared_uniforms.len();
            let table_checkpoint = table.checkpoint();
            let mut prep = runs_if_ready.then(|| StepPrep {
                table: cbuffer_offsetting.then_some(&mut table),
                record: Some((&mut prepared_steps, &mut prepared_uniforms)),
                skip_before,
            });
            let checked = self.scan_and_prepare_steps(
                StepScan {
                    textures: &effect.textures,
                    steps: &effect.steps,
                    image: None,
                    depth: 0,
                },
                &mut wanted,
                &mut scan,
                prep.as_mut(),
            );
            let is_fixed = !scan.has_generated;
            decides |= is_fixed;
            let (ready, already_prepared) = match checked {
                Ok(true) => (true, true),
                Ok(false) => {
                    prepared_steps.truncate(step_start);
                    prepared_uniforms.truncate(uniform_start);
                    table.rollback(table_checkpoint);
                    match self.prepare(device, &wanted) {
                        Ok(ready) => (ready, false),
                        Err(error) => {
                            self.report(format!("{error:#}"));
                            runs.push(false);
                            prepared_effects.push(PreparedEffect::EMPTY);
                            continue;
                        }
                    }
                }
                Err(error) => {
                    prepared_steps.truncate(step_start);
                    prepared_uniforms.truncate(uniform_start);
                    table.rollback(table_checkpoint);
                    self.report(format!("{error:#}"));
                    runs.push(false);
                    prepared_effects.push(PreparedEffect::EMPTY);
                    continue;
                }
            };
            drawable |= ready && is_fixed;
            lacks_shaders |= !ready && is_fixed;
            self.incomplete |= !ready;
            // A kept image joins the effects around a group. A frame with only some of them shows a hole, or the
            // group without its mask or opacity.
            lacks_part_of_group |= !ready && scan.uses_kept;
            let runs_now = ready && runs_if_ready;
            reads_frame |= runs_now && scan.reads_frame;
            runs.push(runs_now);
            if runs_now {
                if !already_prepared {
                    self.prepare_effect_steps(
                        &effect.steps,
                        0,
                        skip_before,
                        cbuffer_offsetting.then_some(&mut table),
                        Some((&mut prepared_steps, &mut prepared_uniforms)),
                    );
                }
                prepared_effects.push(PreparedEffect {
                    step_start: step_start as u32,
                    step_len: (prepared_steps.len() - step_start) as u32,
                    has_unprepared_images: scan.has_unprepared_images,
                });
            } else {
                prepared_steps.truncate(step_start);
                prepared_uniforms.truncate(uniform_start);
                table.rollback(table_checkpoint);
                prepared_effects.push(PreparedEffect::EMPTY);
            }
        }
        wanted.clear();
        self.wanted = wanted;

        if !visible {
            self.frame_uniforms = table;
            self.prepared_effects = prepared_effects;
            self.prepared_steps = prepared_steps;
            self.prepared_uniforms = prepared_uniforms;
            return Ok(false);
        }
        if !self.incomplete {
            if decides {
                self.ready = None;
            }
        } else if self
            .ready
            .as_ref()
            .is_none_or(|ready| ready.load(Ordering::Acquire))
        {
            let ready = Arc::new(AtomicBool::new(false));
            self.ready = Some(ready.clone());
            let on_ready = self.on_ready.clone();
            COMPILER.when_ready(Box::new(move || {
                ready.store(true, Ordering::Release);
                if let Some(on_ready) = on_ready {
                    on_ready();
                }
            }));
        }
        // Doing without effects for a moment is more visible than a frame that stays, if effects are on the screen.
        let waits = lacks_part_of_group && drawable && frame.shows_last && {
            let since = waits_since.unwrap_or_else(Instant::now);
            self.waits_since = Some(since);
            since.elapsed() < LONGEST_WAIT
        };
        if decides {
            self.refused = !waits
                && (lacks_part_of_group || !drawable && (lacks_shaders || self.has_broken_shader));
        }
        let holds_frame =
            waits || decides && self.refused && was_supported && !self.waits_for_shaders;
        let upload_result = if !holds_frame {
            self.ensure_fixed(device)?;
            if cbuffer_offsetting {
                table.upload(device, context, self.pool.frame())
            } else {
                table.active = false;
                Ok(false)
            }
        } else {
            table.active = false;
            Ok(false)
        };
        self.frame_uniforms = table;
        self.prepared_effects = prepared_effects;
        self.prepared_steps = prepared_steps;
        self.prepared_uniforms = prepared_uniforms;
        if upload_result? {
            #[cfg(test)]
            {
                self.buffer_maps += 1;
            }
        }
        if reads_frame {
            self.ensure_snapshot(device, frame.size)?;
        } else if !scene
            .customs
            .iter()
            .filter_map(PaintCustom::effect)
            .any(|placed| placed.effect.steps.iter().any(EffectStep::reads_frame))
        {
            self.snapshot = None;
        }
        Ok(holds_frame)
    }

    fn lookup_cached_shader_index(
        &mut self,
        source: &EffectSource,
        entry_points: EffectEntryPoints,
    ) -> Option<u32> {
        let (source_key, entry_a_ptr, entry_b_ptr, entry_a_len, entry_b_len, slot) =
            shader_fast_key(source, entry_points);
        let cached = self.shader_fast_cache[slot];
        if cached.shader_index != NO_SHADER_INDEX
            && cached.source == source_key
            && cached.entry_a_ptr == entry_a_ptr
            && cached.entry_b_ptr == entry_b_ptr
            && cached.entry_a_len == entry_a_len
            && cached.entry_b_len == entry_b_len
        {
            return Some(cached.shader_index);
        }
        let program = Program::new(source, entry_points);
        let idx = (*self.local_shaders.get(&program)?)?;
        self.shader_fast_cache[slot] = ShaderCacheSlot {
            source: source_key,
            entry_a_ptr,
            entry_b_ptr,
            entry_a_len,
            entry_b_len,
            shader_index: idx,
        };
        Some(idx)
    }

    fn step_stage_masks(&self, shader_index: u32) -> (bool, u16, u16) {
        let shader = (shader_index != NO_SHADER_INDEX)
            .then(|| self.shader_table.get(shader_index as usize)?.as_ref())
            .flatten();
        match shader {
            Some(Shaders::Draw(_, _, vs, ps)) => (
                vs.uses_cbv(CONSTANTS_SLOT as usize),
                vs.cbv_mask | ps.cbv_mask,
                vs.srv_mask | ps.srv_mask,
            ),
            Some(Shaders::Compute(_, cs)) => (
                cs.uses_cbv(CONSTANTS_SLOT as usize),
                cs.cbv_mask,
                cs.srv_mask,
            ),
            None => (true, u16::MAX, u16::MAX),
        }
    }

    fn prepare_effect_steps(
        &mut self,
        steps: &[EffectStep],
        depth: usize,
        skip_before: usize,
        mut table: Option<&mut FrameUniformTable>,
        mut record: Option<(&mut Vec<PreparedStep>, &mut Vec<UniformRange>)>,
    ) {
        if depth > MAX_EFFECT_IMAGE_DEPTH {
            return;
        }
        for (step_index, step) in steps.iter().enumerate() {
            if depth == 0 && step_index < skip_before {
                if let Some((steps_out, _)) = &mut record {
                    steps_out.push(PreparedStep::SKIPPED);
                }
                continue;
            }
            let (source, entry_points) = step.shader();
            let shader_index = self
                .lookup_cached_shader_index(&source, entry_points)
                .unwrap_or(NO_SHADER_INDEX);
            let (uses_const_slot, cbv_mask, srv_mask) = self.step_stage_masks(shader_index);
            let (const_range, mut needs_fallback) =
                pack_step_const(step, uses_const_slot, table.as_deref_mut());
            let uniform_start = record.as_ref().map_or(0, |(_, uniforms)| uniforms.len());
            for (slot, binding) in step.bindings().iter().enumerate() {
                match binding {
                    EffectBinding::Uniform(values) => {
                        let used = slot < 16 && (cbv_mask & (1u16 << slot)) != 0;
                        let range = if used {
                            match table.as_deref_mut().and_then(|t| t.pack(values)) {
                                Some(range) => range,
                                None => {
                                    needs_fallback = true;
                                    UniformRange::NONE
                                }
                            }
                        } else {
                            UniformRange::NONE
                        };
                        if let Some((_, uniforms)) = &mut record {
                            uniforms.push(range);
                        }
                    }
                    EffectBinding::Storage(_) => {
                        if slot >= 16 || (srv_mask & (1u16 << slot)) != 0 {
                            needs_fallback = true;
                        }
                    }
                    EffectBinding::Image(image) => {
                        if !self.images.contains_key(&Rc::as_ptr(image))
                            && let EffectContents::Steps { steps, .. } = &image.contents
                        {
                            self.prepare_effect_steps(
                                steps,
                                depth + 1,
                                0,
                                table.as_deref_mut(),
                                None,
                            );
                        }
                    }
                    _ => {}
                }
            }
            if let Some((steps_out, uniforms)) = &mut record {
                let uniform_len = (uniforms.len() - uniform_start) as u32;
                steps_out.push(PreparedStep::new(
                    shader_index,
                    const_range,
                    uniform_start as u32,
                    uniform_len,
                    needs_fallback || shader_index == NO_SHADER_INDEX,
                ));
            }
        }
    }

    fn scan_and_prepare_steps(
        &mut self,
        ctx: StepScan<'_>,
        wanted: &mut Vec<Wanted>,
        scan: &mut EffectScan,
        mut prep: Option<&mut StepPrep<'_>>,
    ) -> Result<bool> {
        anyhow::ensure!(
            ctx.depth <= MAX_EFFECT_IMAGE_DEPTH,
            "nested effect images exceed maximum depth of {MAX_EFFECT_IMAGE_DEPTH}"
        );
        for texture in ctx.textures {
            texture.validate(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)?;
        }
        let mut all_cached = true;
        for (step_index, step) in ctx.steps.iter().enumerate() {
            check_step(step, ctx.textures, ctx.image)?;
            if ctx.depth == 0 && step.reads_frame() {
                scan.reads_frame = true;
            }
            let (source, entry_points) = step.shader();
            if matches!(source, EffectSource::Program(_)) {
                scan.has_generated = true;
            }
            let shader_index = match self.lookup_cached_shader_index(&source, entry_points) {
                Some(idx) => idx,
                None => {
                    all_cached = false;
                    wanted.push((source, entry_points));
                    NO_SHADER_INDEX
                }
            };
            let skip_pack = ctx.depth == 0
                && prep
                    .as_ref()
                    .is_some_and(|prep| step_index < prep.skip_before);
            let do_pack = all_cached && prep.is_some() && !skip_pack;
            if all_cached
                && skip_pack
                && let Some(prep) = prep.as_deref_mut()
                && let Some((steps_out, _)) = &mut prep.record
            {
                steps_out.push(PreparedStep::SKIPPED);
            }
            let (uses_const_slot, cbv_mask, srv_mask) = if do_pack {
                self.step_stage_masks(shader_index)
            } else {
                (false, 0, 0)
            };
            let (const_range, mut needs_fallback) = if do_pack {
                pack_step_const(
                    step,
                    uses_const_slot,
                    prep.as_deref_mut().and_then(|p| p.table.as_deref_mut()),
                )
            } else {
                (UniformRange::NONE, false)
            };
            let uniform_start = if do_pack {
                prep.as_ref()
                    .and_then(|p| p.record.as_ref())
                    .map_or(0, |(_, uniforms)| uniforms.len())
            } else {
                0
            };
            for (slot, binding) in step.bindings().iter().enumerate() {
                match binding {
                    EffectBinding::Uniform(values) if do_pack => {
                        let used = slot < 16 && (cbv_mask & (1u16 << slot)) != 0;
                        let range = if used {
                            match prep
                                .as_deref_mut()
                                .and_then(|p| p.table.as_deref_mut())
                                .and_then(|t| t.pack(values))
                            {
                                Some(range) => range,
                                None => {
                                    needs_fallback = true;
                                    UniformRange::NONE
                                }
                            }
                        } else {
                            UniformRange::NONE
                        };
                        if let Some(prep) = prep.as_deref_mut()
                            && let Some((_, uniforms)) = &mut prep.record
                        {
                            uniforms.push(range);
                        }
                    }
                    EffectBinding::Storage(_) if do_pack => {
                        if slot >= 16 || (srv_mask & (1u16 << slot)) != 0 {
                            needs_fallback = true;
                        }
                    }
                    EffectBinding::Image(image) => {
                        if ctx.depth == 0 && matches!(image.contents, EffectContents::Kept) {
                            scan.uses_kept = true;
                        }
                        if self.images.contains_key(&Rc::as_ptr(image)) {
                            continue;
                        }
                        scan.has_unprepared_images = true;
                        image
                            .texture
                            .validate(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)?;
                        if let EffectContents::Steps { textures, steps } = &image.contents {
                            anyhow::ensure!(
                                steps.iter().all(|step| !step.reads_frame()
                                    && !matches!(
                                        step.target(),
                                        EffectTarget::Frame | EffectTarget::Kept
                                    )),
                                "an effect image can't use the frame"
                            );
                            let mut nested_prep = if do_pack {
                                prep.as_deref_mut().map(|p| StepPrep {
                                    table: p.table.as_deref_mut(),
                                    record: None,
                                    skip_before: 0,
                                })
                            } else {
                                None
                            };
                            all_cached &= self.scan_and_prepare_steps(
                                StepScan {
                                    textures,
                                    steps,
                                    image: Some(image.texture),
                                    depth: ctx.depth + 1,
                                },
                                wanted,
                                scan,
                                nested_prep.as_mut(),
                            )?;
                        }
                    }
                    _ => {}
                }
            }
            if do_pack
                && let Some(prep) = prep.as_deref_mut()
                && let Some((steps_out, uniforms)) = &mut prep.record
            {
                let uniform_len = (uniforms.len() - uniform_start) as u32;
                steps_out.push(PreparedStep::new(
                    shader_index,
                    const_range,
                    uniform_start as u32,
                    uniform_len,
                    needs_fallback,
                ));
            }
        }
        Ok(all_cached)
    }

    fn insert_local_shader(&mut self, program: Program, shaders: Option<Shaders>) -> Option<u32> {
        let slot = shaders.map(|shaders| {
            if let Some(idx) = self.free_shader_slots.pop() {
                self.shader_table[idx as usize] = Some(shaders);
                return idx;
            }
            let idx = self.shader_table.len() as u32;
            self.shader_table.push(Some(shaders));
            idx
        });
        self.local_shaders.insert(program, slot);
        slot
    }

    /// Forgets the generated shaders that are gone.
    fn release_programs(&mut self) {
        COMPILER.release_programs();
        if !self.shaders.has_generated_shaders.load(Ordering::Acquire) {
            return;
        }
        let shader_table = &mut self.shader_table;
        let free_shader_slots = &mut self.free_shader_slots;
        let local_shaders = &mut self.local_shaders;
        let mut released_any = false;
        self.local_generated.release(|source| {
            local_shaders.retain(|program, idx| {
                if program.source == source {
                    released_any = true;
                    if let Some(idx) = *idx {
                        shader_table[idx as usize] = None;
                        free_shader_slots.push(idx);
                    }
                    false
                } else {
                    true
                }
            });
        });
        if released_any {
            self.shader_fast_cache.fill(ShaderCacheSlot::EMPTY);
        }
        if local_shaders.is_empty() {
            shader_table.clear();
            free_shader_slots.clear();
        }
        let EffectShaders {
            programs,
            generated,
        } = &mut *self.shaders.effects();
        generated.release(|source| {
            programs.retain(|program, _| program.source != source);
        });
    }

    fn release_unused(&mut self, has_effects: bool) {
        self.pool.begin_frame(IDLE_FRAMES);
        let frame = self.pool.frame();
        if self.frame_uniforms.is_allocated()
            && self.frame_uniforms.last_frame + IDLE_FRAMES < frame
        {
            self.frame_uniforms.release();
        }
        self.buffers
            .retain(|pooled| pooled.last_frame + IDLE_FRAMES >= frame);
        for pooled in &mut self.buffers {
            pooled.in_use = false;
            pooled.used_this_frame = false;
        }
        self.in_use_buffers.clear();
        let kept_pool = &mut self.kept_pool;
        let kept_pool_bytes = &mut self.kept_pool_bytes;
        self.images.retain(|_, image| {
            if image.owner.strong_count() > 0 {
                return true;
            }
            if image.is_kept
                && matches!(
                    image.description.format,
                    EffectFormat::Rgba8Unorm | EffectFormat::Rgba16Float
                )
                && Rc::strong_count(&image.texture) == 1
            {
                let bytes = image.description.byte_size();
                if *kept_pool_bytes + bytes <= KEPT_POOL_MAX_BYTES {
                    *kept_pool_bytes += bytes;
                    kept_pool.push(PooledKeptTexture {
                        description: image.description,
                        texture: image.texture.clone(),
                        last_frame: frame,
                    });
                }
            }
            false
        });
        kept_pool.retain(|entry| {
            let keep = has_effects && entry.last_frame + IDLE_FRAMES >= frame;
            if !keep {
                *kept_pool_bytes = kept_pool_bytes.saturating_sub(entry.description.byte_size());
            }
            keep
        });
        if !has_effects {
            self.snapshot = None;
            self.pool.trim_unprotected();
        }
    }

    /// Creates the shaders in `wanted`. Returns false while some are being compiled.
    fn prepare(&mut self, device: &ID3D11Device, wanted: &[Wanted]) -> Result<bool> {
        let mut ready = true;
        for (source, entry_points) in wanted {
            ready &= self.shader_ready(device, source, *entry_points)?;
        }
        Ok(ready)
    }

    /// Checks whether a step's shaders are compiled and cached in this window's local map without
    /// locking the shared device shader table on the fast path.
    fn shader_ready(
        &mut self,
        device: &ID3D11Device,
        source: &EffectSource,
        entry_points: EffectEntryPoints,
    ) -> Result<bool> {
        let program = Program::new(source, entry_points);
        let is_fixed = matches!(source, EffectSource::Shader(_));
        if let Some(known) = self.local_shaders.get(&program) {
            return match known {
                Some(_) => Ok(true),
                None => {
                    self.has_broken_shader |= is_fixed;
                    anyhow::bail!(cant_run(source, entry_points))
                }
            };
        }
        self.ensure_shader(device, source, entry_points)
    }

    /// Checks `steps` and verifies whether all referenced shaders are already ready in
    /// `self.local_shaders`, populating `wanted` only for uncached shaders.
    fn scan_and_collect_wanted(
        &self,
        textures: &[EffectTexture],
        steps: &[EffectStep],
        image: Option<EffectTexture>,
        depth: usize,
        wanted: &mut Vec<Wanted>,
        scan: &mut EffectScan,
    ) -> Result<bool> {
        anyhow::ensure!(
            depth <= MAX_EFFECT_IMAGE_DEPTH,
            "nested effect images exceed maximum depth of {MAX_EFFECT_IMAGE_DEPTH}"
        );
        for texture in textures {
            texture.validate(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)?;
        }
        let mut all_cached = true;
        for step in steps {
            check_step(step, textures, image)?;
            if depth == 0 && step.reads_frame() {
                scan.reads_frame = true;
            }
            let (source, entry_points) = step.shader();
            if matches!(source, EffectSource::Program(_)) {
                scan.has_generated = true;
            }
            let program = Program::new(&source, entry_points);
            if !matches!(self.local_shaders.get(&program), Some(Some(_))) {
                all_cached = false;
                wanted.push((source, entry_points));
            }
            for binding in step.bindings() {
                let EffectBinding::Image(image) = binding else {
                    continue;
                };
                if depth == 0 && matches!(image.contents, EffectContents::Kept) {
                    scan.uses_kept = true;
                }
                if self.images.contains_key(&Rc::as_ptr(image)) {
                    continue;
                }
                scan.has_unprepared_images = true;
                image
                    .texture
                    .validate(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)?;
                if let EffectContents::Steps { textures, steps } = &image.contents {
                    anyhow::ensure!(
                        steps.iter().all(|step| !step.reads_frame()
                            && !matches!(step.target(), EffectTarget::Frame | EffectTarget::Kept)),
                        "an effect image can't use the frame"
                    );
                    all_cached &= self.scan_and_collect_wanted(
                        textures,
                        steps,
                        Some(image.texture),
                        depth + 1,
                        wanted,
                        scan,
                    )?;
                }
            }
        }
        Ok(all_cached)
    }

    /// Ensures the shaders of a step are cached in `self.local_shaders`, returning `false` while
    /// they are still being compiled.
    fn ensure_shader(
        &mut self,
        device: &ID3D11Device,
        source: &EffectSource,
        entry_points: EffectEntryPoints,
    ) -> Result<bool> {
        let program = Program::new(source, entry_points);
        let is_fixed = matches!(source, EffectSource::Shader(_));
        if let Some(shaders) = self.local_shaders.get(&program) {
            return match shaders {
                Some(_) => Ok(true),
                None => {
                    self.has_broken_shader |= is_fixed;
                    anyhow::bail!(cant_run(source, entry_points))
                }
            };
        }
        if matches!(source, EffectSource::Program(_)) {
            self.local_generated.watch(source);
            self.shaders
                .has_generated_shaders
                .store(true, Ordering::Release);
        }
        let known = self.shaders.effects().programs.get(&program).cloned();
        if let Some(shaders) = known {
            let is_ok = shaders.is_some();
            self.insert_local_shader(program, shaders);
            if is_ok {
                return Ok(true);
            }
            self.has_broken_shader |= is_fixed;
            anyhow::bail!(cant_run(source, entry_points))
        }
        let compiled = if self.waits_for_shaders {
            COMPILER.wait(program, source)
        } else {
            match COMPILER.get(program, source) {
                Some(compiled) => compiled,
                None => return Ok(false),
            }
        };
        let created = match compiled.as_ref() {
            Ok(bytecode) => create_shaders(device, bytecode)
                .with_context(|| format!("{}: {entry_points:?}", source.label())),
            Err(error) => Err(anyhow::anyhow!("{error}")),
        };
        let mut shared = self.shaders.effects();
        if matches!(source, EffectSource::Program(_)) {
            shared.generated.watch(source);
        }
        let cached = created.as_ref().ok().cloned();
        shared.programs.insert(program, cached.clone());
        drop(shared);
        self.insert_local_shader(program, cached);
        match created {
            Ok(_) => Ok(true),
            Err(error) => {
                self.has_broken_shader |= is_fixed;
                // The effect fails with a shorter message from now on.
                self.reported.push(cant_run(source, entry_points));
                Err(error)
            }
        }
    }

    fn ensure_fixed(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.fixed.is_none() {
            self.fixed = Some(FixedState::new(device, self.shared_sampler.clone())?);
        }
        Ok(())
    }

    fn ensure_snapshot(&mut self, device: &ID3D11Device, size: [u32; 2]) -> Result<()> {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.description.size == size)
        {
            return Ok(());
        }
        self.snapshot = None;
        let description = EffectTexture {
            size,
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        };
        let format = super::RENDER_TARGET_FORMAT;
        let usage = D3D11_BIND_SHADER_RESOURCE;
        self.snapshot = Some(Rc::new(Texture::new(
            device,
            description,
            format,
            usage,
            None,
        )?));
        Ok(())
    }

    /// Runs an effect that [`Self::begin_frame`] accepted, and logs why if it can't.
    ///
    /// Leaves its own state bound to `context` inside `pass`. Call [`Self::pause_pass`] before
    /// returning control to the main scene pipelines.
    pub(super) fn run(
        &mut self,
        gpu: GpuContext<'_>,
        frame: &Frame<'_>,
        placed: &PlacedEffect,
        custom_index: Option<usize>,
        pass: &mut EffectPassState,
    ) {
        self.pool.begin_run();
        if let Err(error) = self.run_steps(gpu, frame, placed, custom_index, pass) {
            self.report(format!("{error:#}"));
        }
        if self.pool.end_run() {
            let frame_rtv_ptr = frame.view.as_ref().map_or(0, |view| view.as_raw() as usize);
            if pass.target != TargetBinding::View(frame_rtv_ptr) {
                pass.target = TargetBinding::Unknown;
                pass.target_res_ptr = 0;
            }
            let unbound_vs = pass.unbind_draw_srvs(gpu.context);
            #[cfg(test)]
            if unbound_vs {
                self.vs_srv_unbinds += 1;
            }
            #[cfg(not(test))]
            let _ = unbound_vs;
            pass.unbind_compute_resources(gpu.context);
        }
    }

    fn prepared_step(
        &self,
        custom_index: Option<usize>,
        step_index: usize,
    ) -> Option<PreparedStep> {
        let prepared = self.prepared_effects.get(custom_index?)?;
        if step_index >= prepared.step_len as usize {
            return None;
        }
        self.prepared_steps
            .get(prepared.step_start as usize + step_index)
            .copied()
    }

    #[inline]
    fn can_use_prepared(
        &self,
        gpu: GpuContext<'_>,
        prepared: Option<PreparedStep>,
    ) -> Option<PreparedStep> {
        let ps = prepared?;
        (ps.shader_index != NO_SHADER_INDEX
            && !ps.needs_fallback()
            && gpu.context1.is_some()
            && self.frame_uniforms.active
            && self.fixed.is_some())
        .then_some(ps)
    }

    fn take_texture_scratch(&mut self) -> Vec<Rc<Texture>> {
        self.run_texture_scratch.pop().unwrap_or_default()
    }

    fn return_texture_scratch(&mut self, mut buf: Vec<Rc<Texture>>) {
        buf.clear();
        if self.run_texture_scratch.len() < 4 {
            self.run_texture_scratch.push(buf);
        }
    }

    /// Unbinds effect SRVs/UAVs before handing control back to the main scene pipelines, preserving
    /// effect pipeline state that main scene batches never touch (compute state, VS `CONSTANTS_SLOT`,
    /// higher CBV/sampler slots, and primitive topology).
    pub(super) fn pause_pass(
        &mut self,
        context: &ID3D11DeviceContext,
        pass: &mut EffectPassState,
        frame_size: [u32; 2],
        frame_bounds: DamageRegion,
    ) -> EffectDirtyState {
        let path_srvs_dirty = pass.dirty_path_srvs || pass.max_vs_srv > 2 || pass.max_ps_srv > 2;
        let unbound_vs = pass.unbind_draw_srvs(context);
        #[cfg(test)]
        if unbound_vs {
            self.vs_srv_unbinds += 1;
        }
        #[cfg(not(test))]
        let _ = unbound_vs;
        pass.unbind_compute_resources(context);

        let viewport = match pass.viewport {
            None => ViewportAfterEffects::Unchanged,
            Some(size) if size == frame_size => ViewportAfterEffects::FrameDefault,
            Some(_) => ViewportAfterEffects::NeedsRestore,
        };
        let dirty = EffectDirtyState {
            draw_ran: pass.draw_ran,
            viewport,
            scissor_changed: pass.scissor.is_some_and(|scissor| scissor != frame_bounds),
            vs_cbv0_dirty: pass.dirty_vs_cbv0,
            vs_cbv1_dirty: pass.dirty_vs_cbv1,
            ps_cbv0_dirty: pass.dirty_ps_cbv0,
            path_srvs_dirty,
        };

        pass.target = TargetBinding::Unknown;
        pass.target_res_ptr = 0;
        pass.depth_disabled = false;
        pass.draw_ran = false;
        pass.blend = None;
        pass.viewport = None;
        pass.scissor = None;
        pass.vs_ptr = 0;
        pass.ps_ptr = 0;
        pass.vs_cbv_slots[0] = u32::MAX;
        pass.vs_cbv_slots[1] = u32::MAX;
        pass.ps_cbv_slots[0] = u32::MAX;
        pass.dirty_vs_cbv0 = false;
        pass.dirty_vs_cbv1 = false;
        pass.dirty_ps_cbv0 = false;
        pass.dirty_path_srvs = false;
        pass.snapshot_valid = None;
        dirty
    }

    fn run_steps(
        &mut self,
        gpu: GpuContext<'_>,
        frame: &Frame<'_>,
        placed: &PlacedEffect,
        custom_index: Option<usize>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        let effect = &placed.effect;
        let check_images = custom_index
            .and_then(|idx| self.prepared_effects.get(idx))
            .is_none_or(|prepared| prepared.has_unprepared_images);
        if check_images {
            for step in &effect.steps {
                for binding in step.bindings() {
                    if let EffectBinding::Image(image) = binding
                        && !self.images.contains_key(&Rc::as_ptr(image))
                    {
                        self.prepare_image_with_depth(gpu, image, 0, pass)?;
                    }
                }
            }
        }
        let frame_rtv_ptr = frame.view.as_ref().map_or(0, |view| view.as_raw() as usize);
        let (mut textures_buf, first) = if effect.textures.is_empty() {
            (None, 0)
        } else {
            let mut textures = self.take_texture_scratch();
            let first = match self.pool.filtered_into(placed, &mut textures) {
                Some(first) => first,
                None => {
                    if let Err(error) = self.allocate_into(
                        gpu,
                        &effect.textures,
                        &effect.steps,
                        &mut textures,
                        pass,
                        frame_rtv_ptr,
                    ) {
                        self.return_texture_scratch(textures);
                        return Err(error);
                    }
                    0
                }
            };
            (Some(textures), first)
        };
        let steps = &effect.steps[first..];
        let all_prepared = steps.iter().enumerate().all(|(offset, _)| {
            self.can_use_prepared(gpu, self.prepared_step(custom_index, first + offset))
                .is_some()
        });
        let result = if all_prepared {
            let textures_slice = textures_buf.as_deref().unwrap_or(&[]);
            let sources = Sources {
                textures: textures_slice,
                snapshot: self.snapshot.as_ref(),
                image: None,
            };
            let mut dispatches = 0usize;
            let mut unbound_vs_count = 0usize;
            let mut stale = Some(effect.bounds);
            let run_res = (|| -> Result<()> {
                for (step_offset, step) in steps.iter().enumerate() {
                    let step_index = first + step_offset;
                    if step.reads_frame()
                        && let Some(area) = stale.take()
                    {
                        let snapshot = sources.snapshot.context("the frame isn't available")?;
                        copy_area_cached(gpu.context, frame, &snapshot.texture, area, pass);
                    }
                    let ps = self
                        .prepared_step(custom_index, step_index)
                        .context("prepared step missing")?;
                    match step {
                        EffectStep::Compute { .. } => {
                            let unbound_vs =
                                self.compute_prepared(gpu, step, &sources, ps, pass)?;
                            if unbound_vs {
                                unbound_vs_count += 1;
                            }
                            dispatches += 1;
                        }
                        EffectStep::Draw {
                            target: EffectTarget::Frame,
                            area,
                            ..
                        }
                        | EffectStep::Program {
                            target: EffectTarget::Frame,
                            area,
                            ..
                        } => {
                            let area = area.context("a draw to the frame needs an area")?;
                            let [width, height] = frame.size;
                            let scissors = effect_scissor(area, Some(&placed.clip), width, height)
                                .map(|drawn| parts(frame.regions, drawn.into()))
                                .unwrap_or_default();
                            if !scissors.is_empty() {
                                self.draw_prepared(
                                    gpu,
                                    step,
                                    &sources,
                                    ps,
                                    DrawTarget {
                                        view: frame.view,
                                        target_res_ptr: 0,
                                        is_frame_target: true,
                                        size: frame.size,
                                        scissors: scissors.as_slice(),
                                    },
                                    pass,
                                )?;
                                invalidate_snapshot_for_scissors(pass, scissors.as_slice());
                                stale = Some(stale.map_or(area, |stale| stale.union(&area)));
                            }
                        }
                        EffectStep::Draw { .. } | EffectStep::Program { .. } => {
                            self.draw_offscreen_prepared(gpu, step, &sources, ps, pass)?;
                        }
                    }
                }
                Ok(())
            })();
            #[cfg(test)]
            {
                self.dispatches += dispatches;
                self.vs_srv_unbinds += unbound_vs_count;
            }
            #[cfg(not(test))]
            let _ = (dispatches, unbound_vs_count);
            run_res
        } else {
            let reads_frame = steps.iter().any(EffectStep::reads_frame);
            let snapshot = reads_frame.then(|| self.snapshot.clone()).flatten();
            let textures_slice = textures_buf.as_deref().unwrap_or(&[]);
            let sources = Sources {
                textures: textures_slice,
                snapshot: snapshot.as_ref(),
                image: None,
            };
            // The part of the frame that changed since it was last copied to the snapshot.
            let mut stale = Some(effect.bounds);
            (|| -> Result<()> {
                for (step_offset, step) in steps.iter().enumerate() {
                    let step_index = first + step_offset;
                    if step.reads_frame()
                        && let Some(area) = stale.take()
                    {
                        let snapshot = snapshot.as_ref().context("the frame isn't available")?;
                        copy_area_cached(gpu.context, frame, &snapshot.texture, area, pass);
                    }
                    let prepared = self.prepared_step(custom_index, step_index);
                    match step {
                        EffectStep::Compute { .. } => {
                            self.compute(gpu, step, &sources, prepared, pass)?;
                        }
                        EffectStep::Draw {
                            target: EffectTarget::Frame,
                            area,
                            ..
                        }
                        | EffectStep::Program {
                            target: EffectTarget::Frame,
                            area,
                            ..
                        } => {
                            let area = area.context("a draw to the frame needs an area")?;
                            let [width, height] = frame.size;
                            let scissors = effect_scissor(area, Some(&placed.clip), width, height)
                                .map(|drawn| parts(frame.regions, drawn.into()))
                                .unwrap_or_default();
                            if !scissors.is_empty() {
                                self.draw(
                                    gpu,
                                    step,
                                    &sources,
                                    prepared,
                                    DrawTarget {
                                        view: frame.view,
                                        target_res_ptr: 0,
                                        is_frame_target: true,
                                        size: frame.size,
                                        scissors: scissors.as_slice(),
                                    },
                                    pass,
                                )?;
                                invalidate_snapshot_for_scissors(pass, scissors.as_slice());
                                stale = Some(stale.map_or(area, |stale| stale.union(&area)));
                            }
                        }
                        EffectStep::Draw { .. } | EffectStep::Program { .. } => {
                            self.draw_offscreen(gpu, step, &sources, prepared, pass)?;
                        }
                    }
                }
                Ok(())
            })()
        };
        if let Some(textures) = textures_buf.take() {
            if result.is_ok() {
                self.pool.save_filter(placed, &textures, Rc::ptr_eq);
            }
            self.return_texture_scratch(textures);
        }
        result
    }

    fn allocate_into(
        &mut self,
        gpu: GpuContext<'_>,
        descriptions: &[EffectTexture],
        steps: &[EffectStep],
        out: &mut Vec<Rc<Texture>>,
        pass: &mut EffectPassState,
        frame_rtv_ptr: usize,
    ) -> Result<()> {
        let mut evicted = false;
        let create = |description| Texture::for_effect(gpu.device, description).map(Rc::new);
        let result =
            self.pool
                .allocate_slots_into(descriptions, steps, out, || evicted = true, create);
        if evicted {
            if pass.target != TargetBinding::View(frame_rtv_ptr) {
                pass.target = TargetBinding::Unknown;
                pass.target_res_ptr = 0;
            }
            let unbound_vs = pass.unbind_draw_srvs(gpu.context);
            #[cfg(test)]
            if unbound_vs {
                self.vs_srv_unbinds += 1;
            }
            #[cfg(not(test))]
            let _ = unbound_vs;
            pass.unbind_compute_resources(gpu.context);
        }
        result
    }

    fn prepare_image_with_depth(
        &mut self,
        gpu: GpuContext<'_>,
        image: &Rc<EffectImage>,
        depth: usize,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        anyhow::ensure!(
            depth <= MAX_EFFECT_IMAGE_DEPTH,
            "nested effect images exceed maximum depth of {MAX_EFFECT_IMAGE_DEPTH}"
        );
        let key = Rc::as_ptr(image);
        if self.images.contains_key(&key) {
            return Ok(());
        }
        let description = image.texture;
        let texture = match &image.contents {
            EffectContents::Pixels(pixels) => {
                let [width, height] = description.size;
                let bytes_per_row = width
                    .checked_mul(description.format.bytes_per_texel())
                    .context("effect image row size overflows u32")?;
                let expected_bytes = (bytes_per_row as usize)
                    .checked_mul(height as usize)
                    .context("effect image buffer size overflows usize")?;
                anyhow::ensure!(
                    pixels.len() == expected_bytes,
                    "an effect image has {} bytes, but its size is {width}x{height}",
                    pixels.len()
                );
                Rc::new(Texture::new(
                    gpu.device,
                    EffectTexture {
                        mip_levels: 1,
                        ..description
                    },
                    texture_format(description.format),
                    D3D11_BIND_SHADER_RESOURCE,
                    Some((pixels, bytes_per_row)),
                )?)
            }
            EffectContents::Kept => {
                let texture = if let Some(index) = self
                    .kept_pool
                    .iter()
                    .position(|entry| entry.description == description)
                {
                    let entry = self.kept_pool.swap_remove(index);
                    self.kept_pool_bytes = self
                        .kept_pool_bytes
                        .saturating_sub(entry.description.byte_size());
                    entry.texture
                } else {
                    Rc::new(Texture::for_effect(gpu.device, description)?)
                };
                if let Some(target) = &texture.mip(0)?.target {
                    // SAFETY: the view belongs to this device.
                    unsafe { gpu.context.ClearRenderTargetView(target, &[0.0; 4]) };
                }
                texture
            }
            EffectContents::Steps { textures, steps } => {
                for binding in steps.iter().flat_map(EffectStep::bindings) {
                    if let EffectBinding::Image(image) = binding
                        && !self.images.contains_key(&Rc::as_ptr(image))
                    {
                        self.prepare_image_with_depth(gpu, image, depth + 1, pass)?;
                    }
                }
                let texture = Rc::new(Texture::for_effect(gpu.device, description)?);
                let scope = self.pool.push_scope();
                let mut scratch = self.take_texture_scratch();
                let result = self
                    .allocate_into(gpu, textures, steps, &mut scratch, pass, 0)
                    .and_then(|()| {
                        let sources = Sources {
                            textures: &scratch,
                            snapshot: None,
                            image: Some(&texture),
                        };
                        for step in steps {
                            match step {
                                EffectStep::Compute { .. } => {
                                    self.compute(gpu, step, &sources, None, pass)?;
                                }
                                EffectStep::Draw { .. } | EffectStep::Program { .. } => {
                                    self.draw_offscreen(gpu, step, &sources, None, pass)?;
                                }
                            }
                        }
                        Ok(())
                    });
                self.return_texture_scratch(scratch);
                self.pool.pop_scope(scope);
                result?;
                texture
            }
        };
        let is_kept = matches!(image.contents, EffectContents::Kept);
        self.images.insert(
            key,
            CachedImage {
                owner: Rc::downgrade(image),
                description,
                is_kept,
                texture,
            },
        );
        Ok(())
    }

    fn compute(
        &mut self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        prepared: Option<PreparedStep>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        let result = self.compute_inner(gpu, step, sources, prepared, pass);
        self.return_buffers();
        result
    }

    fn compute_prepared(
        &self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        ps: PreparedStep,
        pass: &mut EffectPassState,
    ) -> Result<bool> {
        let EffectStep::Compute { workgroups, .. } = *step else {
            anyhow::bail!("not a compute step");
        };
        let ranges = &self.prepared_uniforms
            [ps.uniform_start as usize..ps.uniform_start as usize + ps.uniform_len()];
        let const_binding = if ps.const_range.is_some() {
            ResolvedBinding::Table(ps.const_range)
        } else {
            ResolvedBinding::None
        };
        self.compute_with_resolved(
            gpu,
            ComputeStepState {
                step,
                sources,
                shader_index: ps.shader_index as usize,
                workgroups,
                const_binding,
                uniforms: ResolvedUniforms::Prepared(ranges),
            },
            pass,
        )
    }

    fn resolve_shader_index(
        &mut self,
        device: &ID3D11Device,
        step: &EffectStep,
        prepared: Option<PreparedStep>,
    ) -> Result<usize> {
        if let Some(ps) = prepared
            && ps.shader_index != NO_SHADER_INDEX
        {
            return Ok(ps.shader_index as usize);
        }
        let (source, entry_points) = step.shader();
        if let Some(idx) = self.lookup_cached_shader_index(&source, entry_points) {
            return Ok(idx as usize);
        }
        let program = Program::new(&source, entry_points);
        if !self.local_shaders.contains_key(&program)
            && !self.ensure_shader(device, &source, entry_points)?
        {
            anyhow::bail!("the shader isn't ready");
        }
        self.local_shaders
            .get(&program)
            .and_then(|idx| *idx)
            .map(|idx| idx as usize)
            .context("the shader isn't ready")
    }

    fn compute_inner(
        &mut self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        prepared: Option<PreparedStep>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        if let Some(ps) = self.can_use_prepared(gpu, prepared) {
            let unbound_vs = self.compute_prepared(gpu, step, sources, ps, pass)?;
            #[cfg(test)]
            {
                if unbound_vs {
                    self.vs_srv_unbinds += 1;
                }
                self.dispatches += 1;
            }
            #[cfg(not(test))]
            let _ = unbound_vs;
            return Ok(());
        }
        let EffectStep::Compute {
            workgroups: [x, y], ..
        } = *step
        else {
            anyhow::bail!("not a compute step");
        };
        let shader_index = self.resolve_shader_index(gpu.device, step, prepared)?;
        let cs_bindings = match self.shader_table.get(shader_index).and_then(Option::as_ref) {
            Some(Shaders::Compute(_, bindings)) => *bindings,
            _ => anyhow::bail!("the shader isn't ready"),
        };
        self.ensure_fixed(gpu.device)?;

        let use_prepared = gpu.context1.is_some() && self.frame_uniforms.active;
        let uses_const_slot = cs_bindings.uses_cbv(CONSTANTS_SLOT as usize);
        let const_values = [x, y, 1, 0].map(f32::from_bits);
        let const_binding = if !uses_const_slot {
            ResolvedBinding::None
        } else if let Some(table_range) = if use_prepared {
            match prepared {
                Some(ps) => ps.const_range.is_some().then_some(ps.const_range),
                None => self.frame_uniforms.slot_for(&const_values),
            }
        } else {
            None
        } {
            ResolvedBinding::Table(table_range)
        } else {
            ResolvedBinding::Fallback(self.buffer_index(
                gpu.device,
                gpu.context,
                BufferKind::Uniform,
                16,
                &const_values,
            )?)
        };
        let mut resolved_slots = [ResolvedBinding::None; 16];
        let mut overflow_resolved: Option<Vec<(usize, ResolvedBinding)>> = None;
        let mut uniform_idx = 0usize;
        for (slot, binding) in step.resources().iter().enumerate() {
            let resolved = match binding {
                EffectBinding::Uniform(values) => {
                    let current_uniform_idx = uniform_idx;
                    uniform_idx += 1;
                    if !cs_bindings.uses_cbv(slot) {
                        ResolvedBinding::None
                    } else {
                        let table_range = if use_prepared {
                            match prepared {
                                Some(ps) if current_uniform_idx < ps.uniform_len() => {
                                    let r = self.prepared_uniforms
                                        [ps.uniform_start as usize + current_uniform_idx];
                                    r.is_some().then_some(r)
                                }
                                _ => self.frame_uniforms.slot_for(values),
                            }
                        } else {
                            None
                        };
                        if let Some(table_range) = table_range {
                            ResolvedBinding::Table(table_range)
                        } else {
                            let bytes = size_of_val(&**values).max(1).next_multiple_of(16);
                            ResolvedBinding::Fallback(self.buffer_index(
                                gpu.device,
                                gpu.context,
                                BufferKind::Uniform,
                                bytes,
                                values,
                            )?)
                        }
                    }
                }
                EffectBinding::Storage(values) => {
                    if !cs_bindings.uses_srv(slot) {
                        ResolvedBinding::None
                    } else {
                        let bytes = size_of_val(&**values).max(4);
                        ResolvedBinding::Fallback(self.buffer_index(
                            gpu.device,
                            gpu.context,
                            BufferKind::Storage,
                            bytes,
                            values,
                        )?)
                    }
                }
                _ => ResolvedBinding::None,
            };
            if !matches!(resolved, ResolvedBinding::None) {
                if slot < resolved_slots.len() {
                    resolved_slots[slot] = resolved;
                } else {
                    overflow_resolved
                        .get_or_insert_with(Vec::new)
                        .push((slot, resolved));
                }
            }
        }
        let unbound_vs = self.compute_with_resolved(
            gpu,
            ComputeStepState {
                step,
                sources,
                shader_index,
                workgroups: [x, y],
                const_binding,
                uniforms: ResolvedUniforms::Fallback {
                    inline: &resolved_slots,
                    overflow: overflow_resolved.as_deref(),
                },
            },
            pass,
        )?;
        #[cfg(test)]
        {
            if unbound_vs {
                self.vs_srv_unbinds += 1;
            }
            self.dispatches += 1;
        }
        #[cfg(not(test))]
        let _ = unbound_vs;
        Ok(())
    }

    fn compute_with_resolved(
        &self,
        gpu: GpuContext<'_>,
        state: ComputeStepState<'_>,
        pass: &mut EffectPassState,
    ) -> Result<bool> {
        let ComputeStepState {
            step,
            sources,
            shader_index,
            workgroups: [x, y],
            const_binding,
            uniforms,
        } = state;
        let Some(Shaders::Compute(shader, cs_bindings)) =
            self.shader_table.get(shader_index).and_then(Option::as_ref)
        else {
            anyhow::bail!("the shader isn't ready");
        };
        let cs_bindings = *cs_bindings;
        let context = gpu.context;
        let context1 = gpu.context1;
        let fixed = self.fixed.as_ref().context("effect fixed state missing")?;

        let target_uav = if step
            .resources()
            .iter()
            .any(|binding| matches!(binding, EffectBinding::Target))
        {
            let (texture, mip) = match step.target() {
                EffectTarget::Texture { index, mip } => (
                    sources
                        .textures
                        .get(index)
                        .context("no such effect texture")?,
                    mip,
                ),
                EffectTarget::Image => (sources.image.context("no image to write")?, 0),
                EffectTarget::Frame | EffectTarget::Kept => {
                    anyhow::bail!("only a compute step's target is a storage texture")
                }
            };
            let mip_views = texture.mip(mip)?;
            anyhow::ensure!(
                mip_views.storage.is_some(),
                "a step can't write this format"
            );
            Some((texture.texture.as_raw() as usize, &mip_views.storage))
        } else {
            None
        };

        let mut unbound_vs = false;
        // SAFETY: everything belongs to this device, and the slices outlive the calls. Conflicting
        // RTVs and SRVs for the target UAV are unbound before attaching the UAV, and the new UAV is
        // bound before CS SRVs so any prior UAV is released before being read.
        unsafe {
            if pass.target != TargetBinding::Unbound {
                context.OMSetRenderTargets(None, None);
                pass.target = TargetBinding::Unbound;
                pass.target_res_ptr = 0;
            }
            if let Some((uav_res_ptr, uav_view)) = target_uav {
                pass.unbind_ps_srv_for_resource(context, uav_res_ptr);
                pass.unbind_cs_srv_for_resource(context, uav_res_ptr);
                unbound_vs = pass.unbind_vs_srvs(context);
                let uav_view_ptr = uav_view.as_ref().map_or(0, |v| v.as_raw() as usize);
                if pass.cs_uav_view_ptr != uav_view_ptr || uav_view_ptr == 0 {
                    context.CSSetUnorderedAccessViews(0, 1, Some(uav_view), None);
                    pass.cs_uav_res_ptr = uav_res_ptr;
                    pass.cs_uav_view_ptr = uav_view_ptr;
                }
            } else {
                pass.unbind_cs_uav(context);
            }
            let cs_ptr = shader.as_raw() as usize;
            if pass.cs_ptr != cs_ptr {
                context.CSSetShader(shader, None);
                pass.cs_ptr = cs_ptr;
            }
            match const_binding {
                ResolvedBinding::Table(table_range) => {
                    if let Some(context1) = context1
                        && pass.cs_cbv_slots[CONSTANTS_SLOT as usize] != table_range.0
                    {
                        let first = table_range.first_constant();
                        let num = table_range.num_constants();
                        context1.CSSetConstantBuffers1(
                            CONSTANTS_SLOT,
                            1,
                            Some(&self.frame_uniforms.buffer),
                            Some(&first),
                            Some(&num),
                        );
                        pass.cs_cbv_slots[CONSTANTS_SLOT as usize] = table_range.0;
                    }
                }
                ResolvedBinding::Fallback(idx) => {
                    context.CSSetConstantBuffers(
                        CONSTANTS_SLOT,
                        Some(slice::from_ref(&self.buffers[idx].buffer)),
                    );
                    pass.cs_cbv_slots[CONSTANTS_SLOT as usize] = u32::MAX;
                }
                ResolvedBinding::None => {}
            }
            let mut cs_srv_batch = SrvBatch::new();
            let mut flush_cs_srv = |slot: u32, views: &[Option<ID3D11ShaderResourceView>]| {
                context.CSSetShaderResources(slot, Some(views));
            };
            let mut uniform_idx = 0usize;
            for (slot, binding) in step.resources().iter().enumerate() {
                let slot_u32 = slot as u32;
                match binding {
                    EffectBinding::Frame | EffectBinding::FramePixel => {
                        if cs_bindings.uses_srv(slot) {
                            let snapshot = sources.snapshot.context("the frame isn't available")?;
                            let view = &snapshot.whole;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_CS_SRVS || pass.cs_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                cs_srv_batch.push(slot, view, &mut flush_cs_srv);
                                pass.record_cs_srv(slot, ptr, snapshot.texture.as_raw() as usize);
                            }
                        }
                    }
                    EffectBinding::Texture(index) => {
                        if cs_bindings.uses_srv(slot) {
                            let texture = sources
                                .textures
                                .get(*index)
                                .context("no such effect texture")?;
                            let view = &texture.whole;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_CS_SRVS || pass.cs_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                cs_srv_batch.push(slot, view, &mut flush_cs_srv);
                                pass.record_cs_srv(slot, ptr, texture.texture.as_raw() as usize);
                            }
                        }
                    }
                    EffectBinding::TextureMip(index, mip) => {
                        if cs_bindings.uses_srv(slot) {
                            let texture = sources
                                .textures
                                .get(*index)
                                .context("no such effect texture")?;
                            let view = &texture.mip(*mip)?.source;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_CS_SRVS || pass.cs_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                cs_srv_batch.push(slot, view, &mut flush_cs_srv);
                                pass.record_cs_srv(slot, ptr, texture.texture.as_raw() as usize);
                            }
                        }
                    }
                    EffectBinding::Image(image) => {
                        if cs_bindings.uses_srv(slot) {
                            let image = self
                                .images
                                .get(&Rc::as_ptr(image))
                                .context("effect image wasn't prepared")?;
                            let view = &image.texture.whole;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_CS_SRVS || pass.cs_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                cs_srv_batch.push(slot, view, &mut flush_cs_srv);
                                pass.record_cs_srv(
                                    slot,
                                    ptr,
                                    image.texture.texture.as_raw() as usize,
                                );
                            }
                        }
                    }
                    EffectBinding::Target => {}
                    EffectBinding::LinearSampler => {
                        if cs_bindings.uses_sampler(slot) {
                            let bit = 1u16.checked_shl(slot_u32).unwrap_or(0);
                            if bit == 0 || pass.cs_samplers_mask & bit == 0 {
                                context
                                    .CSSetSamplers(slot_u32, Some(slice::from_ref(&fixed.sampler)));
                                pass.cs_samplers_mask |= bit;
                            }
                        }
                    }
                    EffectBinding::Uniform(_) => {
                        let resolved = resolve_uniform_slot(uniforms, slot, uniform_idx);
                        uniform_idx += 1;
                        match resolved {
                            ResolvedBinding::Table(table_range) => {
                                if let Some(context1) = context1 {
                                    let bound = pass.cs_cbv_slots.get_mut(slot);
                                    if bound.as_deref() != Some(&table_range.0) {
                                        let first = table_range.first_constant();
                                        let num = table_range.num_constants();
                                        context1.CSSetConstantBuffers1(
                                            slot_u32,
                                            1,
                                            Some(&self.frame_uniforms.buffer),
                                            Some(&first),
                                            Some(&num),
                                        );
                                        if let Some(bound) = bound {
                                            *bound = table_range.0;
                                        }
                                    }
                                }
                            }
                            ResolvedBinding::Fallback(idx) => {
                                context.CSSetConstantBuffers(
                                    slot_u32,
                                    Some(slice::from_ref(&self.buffers[idx].buffer)),
                                );
                                if let Some(bound) = pass.cs_cbv_slots.get_mut(slot) {
                                    *bound = u32::MAX;
                                }
                            }
                            ResolvedBinding::None => {}
                        }
                    }
                    EffectBinding::Storage(_) => {
                        if let ResolvedBinding::Fallback(idx) = resolve_storage_slot(uniforms, slot)
                        {
                            let view = &self.buffers[idx].view;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_CS_SRVS || pass.cs_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                cs_srv_batch.push(slot, view, &mut flush_cs_srv);
                                pass.record_cs_srv(slot, ptr, 0);
                            }
                        }
                    }
                }
            }
            cs_srv_batch.flush(&mut flush_cs_srv);
            context.Dispatch(x, y, 1);
        }
        Ok(unbound_vs)
    }

    fn draw_offscreen_prepared(
        &self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        ps: PreparedStep,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        let (EffectStep::Draw { target, area, .. } | EffectStep::Program { target, area, .. }) =
            step
        else {
            anyhow::bail!("not a draw");
        };
        let (texture, mip): (&Texture, u32) = match *target {
            EffectTarget::Kept => {
                let image = step.kept_image().context("no kept image to draw to")?;
                let image = self.images.get(&Rc::as_ptr(image));
                (&image.context("no kept image to draw to")?.texture, 0)
            }
            EffectTarget::Texture { index, mip } => {
                let texture = sources.textures.get(index);
                (texture.context("no such effect texture")?, mip)
            }
            EffectTarget::Image => (sources.image.context("no image to draw to")?, 0),
            EffectTarget::Frame => anyhow::bail!("not an offscreen draw"),
        };
        let size = texture.description.size.map(|side| (side >> mip).max(1));
        let view = &texture.mip(mip)?.target;
        let whole = match area {
            Some(area) => effect_scissor(*area, None, size[0], size[1]),
            None => {
                let view = view.as_ref().context("can't draw to this format")?;
                // SAFETY: the view belongs to this device.
                unsafe { gpu.context.ClearRenderTargetView(view, &[0.0; 4]) };
                Some([0, 0, size[0], size[1]])
            }
        };
        match whole {
            Some(scissor) => self.draw_prepared(
                gpu,
                step,
                sources,
                ps,
                DrawTarget {
                    view,
                    target_res_ptr: texture.texture.as_raw() as usize,
                    is_frame_target: false,
                    size,
                    scissors: &[scissor.into()],
                },
                pass,
            ),
            None => Ok(()),
        }
    }

    fn draw_offscreen(
        &mut self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        prepared: Option<PreparedStep>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        if let Some(ps) = self.can_use_prepared(gpu, prepared) {
            return self.draw_offscreen_prepared(gpu, step, sources, ps, pass);
        }
        let (EffectStep::Draw { target, area, .. } | EffectStep::Program { target, area, .. }) =
            step
        else {
            anyhow::bail!("not a draw");
        };
        let (texture, mip) = match *target {
            EffectTarget::Kept => {
                let image = step.kept_image().context("no kept image to draw to")?;
                let image = self.images.get(&Rc::as_ptr(image));
                (
                    image.context("no kept image to draw to")?.texture.clone(),
                    0,
                )
            }
            EffectTarget::Texture { index, mip } => {
                let texture = sources.textures.get(index);
                (texture.context("no such effect texture")?.clone(), mip)
            }
            EffectTarget::Image => (sources.image.context("no image to draw to")?.clone(), 0),
            EffectTarget::Frame => anyhow::bail!("not an offscreen draw"),
        };
        let size = texture.description.size.map(|side| (side >> mip).max(1));
        let view = &texture.mip(mip)?.target;
        let whole = match area {
            Some(area) => effect_scissor(*area, None, size[0], size[1]),
            None => {
                let view = view.as_ref().context("can't draw to this format")?;
                // SAFETY: the view belongs to this device.
                unsafe { gpu.context.ClearRenderTargetView(view, &[0.0; 4]) };
                Some([0, 0, size[0], size[1]])
            }
        };
        match whole {
            Some(scissor) => self.draw(
                gpu,
                step,
                sources,
                prepared,
                DrawTarget {
                    view,
                    target_res_ptr: texture.texture.as_raw() as usize,
                    is_frame_target: false,
                    size,
                    scissors: &[scissor.into()],
                },
                pass,
            ),
            None => Ok(()),
        }
    }

    fn draw(
        &mut self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        prepared: Option<PreparedStep>,
        target: DrawTarget<'_>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        let result = self.draw_inner(gpu, step, sources, prepared, target, pass);
        self.return_buffers();
        result
    }

    fn draw_prepared(
        &self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        ps: PreparedStep,
        target: DrawTarget<'_>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        let is_zero_constants = match step {
            EffectStep::Draw { vertices, .. } => vertices.start == 0,
            EffectStep::Program {
                vertices,
                instances,
                ..
            } => vertices.start == 0 && instances.start == 0,
            EffectStep::Compute { .. } => anyhow::bail!("not a draw"),
        };
        let ranges = &self.prepared_uniforms
            [ps.uniform_start as usize..ps.uniform_start as usize + ps.uniform_len()];
        let const_binding = if ps.const_range.is_some() {
            ResolvedBinding::Table(ps.const_range)
        } else {
            ResolvedBinding::None
        };
        self.draw_with_resolved(
            gpu,
            DrawStepState {
                step,
                sources,
                shader_index: ps.shader_index as usize,
                const_binding,
                is_zero_constants,
                uniforms: ResolvedUniforms::Prepared(ranges),
                target,
            },
            pass,
        )
    }

    fn draw_inner(
        &mut self,
        gpu: GpuContext<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        prepared: Option<PreparedStep>,
        draw_target: DrawTarget<'_>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        if let Some(ps) = self.can_use_prepared(gpu, prepared) {
            return self.draw_prepared(gpu, step, sources, ps, draw_target, pass);
        }
        let (vertices, instances) = match step {
            EffectStep::Draw { vertices, .. } => (vertices, 0..1),
            EffectStep::Program {
                vertices,
                instances,
                ..
            } => (vertices, instances.clone()),
            EffectStep::Compute { .. } => anyhow::bail!("not a draw"),
        };
        let shader_index = self.resolve_shader_index(gpu.device, step, prepared)?;
        let (vs_bindings, ps_bindings) =
            match self.shader_table.get(shader_index).and_then(Option::as_ref) {
                Some(Shaders::Draw(_, _, vs, ps)) => (*vs, *ps),
                _ => anyhow::bail!("the shader isn't ready"),
            };
        self.ensure_fixed(gpu.device)?;

        let use_prepared = gpu.context1.is_some() && self.frame_uniforms.active;
        let uses_const_slot = vs_bindings.uses_cbv(CONSTANTS_SLOT as usize);
        let is_zero_constants = vertices.start == 0 && instances.start == 0;
        let const_values = [vertices.start, instances.start, 0, 0].map(f32::from_bits);
        let const_binding = if !uses_const_slot || is_zero_constants {
            ResolvedBinding::None
        } else if let Some(table_range) = if use_prepared {
            match prepared {
                Some(ps) => ps.const_range.is_some().then_some(ps.const_range),
                None => self.frame_uniforms.slot_for(&const_values),
            }
        } else {
            None
        } {
            ResolvedBinding::Table(table_range)
        } else {
            ResolvedBinding::Fallback(self.buffer_index(
                gpu.device,
                gpu.context,
                BufferKind::Uniform,
                16,
                &const_values,
            )?)
        };
        let mut resolved_slots = [ResolvedBinding::None; 16];
        let mut overflow_resolved: Option<Vec<(usize, ResolvedBinding)>> = None;
        let mut uniform_idx = 0usize;
        for (slot, binding) in step.resources().iter().enumerate() {
            let resolved = match binding {
                EffectBinding::Uniform(values) => {
                    let current_uniform_idx = uniform_idx;
                    uniform_idx += 1;
                    if !vs_bindings.uses_cbv(slot) && !ps_bindings.uses_cbv(slot) {
                        ResolvedBinding::None
                    } else {
                        let table_range = if use_prepared {
                            match prepared {
                                Some(ps) if current_uniform_idx < ps.uniform_len() => {
                                    let r = self.prepared_uniforms
                                        [ps.uniform_start as usize + current_uniform_idx];
                                    r.is_some().then_some(r)
                                }
                                _ => self.frame_uniforms.slot_for(values),
                            }
                        } else {
                            None
                        };
                        if let Some(table_range) = table_range {
                            ResolvedBinding::Table(table_range)
                        } else {
                            let bytes = size_of_val(&**values).max(1).next_multiple_of(16);
                            ResolvedBinding::Fallback(self.buffer_index(
                                gpu.device,
                                gpu.context,
                                BufferKind::Uniform,
                                bytes,
                                values,
                            )?)
                        }
                    }
                }
                EffectBinding::Storage(values) => {
                    if !vs_bindings.uses_srv(slot) && !ps_bindings.uses_srv(slot) {
                        ResolvedBinding::None
                    } else {
                        let bytes = size_of_val(&**values).max(4);
                        ResolvedBinding::Fallback(self.buffer_index(
                            gpu.device,
                            gpu.context,
                            BufferKind::Storage,
                            bytes,
                            values,
                        )?)
                    }
                }
                _ => ResolvedBinding::None,
            };
            if !matches!(resolved, ResolvedBinding::None) {
                if slot < resolved_slots.len() {
                    resolved_slots[slot] = resolved;
                } else {
                    overflow_resolved
                        .get_or_insert_with(Vec::new)
                        .push((slot, resolved));
                }
            }
        }
        self.draw_with_resolved(
            gpu,
            DrawStepState {
                step,
                sources,
                shader_index,
                const_binding,
                is_zero_constants,
                uniforms: ResolvedUniforms::Fallback {
                    inline: &resolved_slots,
                    overflow: overflow_resolved.as_deref(),
                },
                target: draw_target,
            },
            pass,
        )
    }

    fn draw_with_resolved(
        &self,
        gpu: GpuContext<'_>,
        state: DrawStepState<'_>,
        pass: &mut EffectPassState,
    ) -> Result<()> {
        let DrawStepState {
            step,
            sources,
            shader_index,
            const_binding,
            is_zero_constants,
            uniforms,
            target:
                DrawTarget {
                    view: target,
                    target_res_ptr,
                    is_frame_target,
                    size: [width, height],
                    scissors,
                },
        } = state;
        let (blend, vertices, instances) = match step {
            EffectStep::Draw {
                blend, vertices, ..
            } => (*blend, vertices, 0..1),
            EffectStep::Program {
                blend,
                vertices,
                instances,
                ..
            } => (*blend, vertices, instances.clone()),
            EffectStep::Compute { .. } => anyhow::bail!("not a draw"),
        };
        let vertex_count = u32::try_from(vertices.len()).context("too many vertices in effect")?;
        vertices
            .start
            .checked_add(vertex_count)
            .context("effect vertex range overflows u32")?;
        anyhow::ensure!(target.is_some(), "can't draw to this format");
        let Some(Shaders::Draw(vertex, fragment, vs_bindings, ps_bindings)) =
            self.shader_table.get(shader_index).and_then(Option::as_ref)
        else {
            anyhow::bail!("the shader isn't ready");
        };
        let (vs_bindings, ps_bindings) = (*vs_bindings, *ps_bindings);
        let context = gpu.context;
        let context1 = gpu.context1;
        let fixed = self.fixed.as_ref().context("effect fixed state missing")?;
        let blend_state = match blend {
            EffectBlend::Replace => &fixed.replace,
            EffectBlend::SourceOver => &fixed.source_over,
        };
        let target_ptr = target.as_ref().map_or(0, |view| view.as_raw() as usize);
        pass.unbind_cs_uav(context);
        if pass.target != TargetBinding::View(target_ptr) && !is_frame_target {
            pass.unbind_ps_srv_for_resource(context, target_res_ptr);
            pass.unbind_cs_srv_for_resource(context, target_res_ptr);
        }

        // SAFETY: everything belongs to this device, and the slices outlive the calls.
        unsafe {
            if pass.target != TargetBinding::View(target_ptr) {
                // Without a depth buffer the depth test passes everywhere.
                context.OMSetRenderTargets(Some(slice::from_ref(target)), None);
                pass.target = TargetBinding::View(target_ptr);
                pass.target_res_ptr = if is_frame_target { 0 } else { target_res_ptr };
            }
            if !pass.depth_disabled {
                context.OMSetDepthStencilState(None, 0);
                pass.depth_disabled = true;
            }
            if !pass.topology_set {
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                pass.topology_set = true;
            }
            pass.draw_ran = true;
            if pass.blend != Some(blend) {
                context.OMSetBlendState(blend_state, None, u32::MAX);
                pass.blend = Some(blend);
            }
            if pass.viewport != Some([width, height]) {
                let viewport = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                context.RSSetViewports(Some(&[viewport]));
                pass.viewport = Some([width, height]);
            }
            let vs_ptr = vertex.as_raw() as usize;
            if pass.vs_ptr != vs_ptr {
                context.VSSetShader(vertex, None);
                pass.vs_ptr = vs_ptr;
            }
            let ps_ptr = fragment.as_raw() as usize;
            if pass.ps_ptr != ps_ptr {
                context.PSSetShader(fragment, None);
                pass.ps_ptr = ps_ptr;
            }
            if vs_bindings.uses_cbv(CONSTANTS_SLOT as usize) {
                if is_zero_constants {
                    if !pass.vs_zero_constants_bound {
                        context.VSSetConstantBuffers(
                            CONSTANTS_SLOT,
                            Some(slice::from_ref(&fixed.zero_constants)),
                        );
                        pass.vs_zero_constants_bound = true;
                        pass.vs_cbv_slots[CONSTANTS_SLOT as usize] = u32::MAX;
                    }
                } else {
                    match const_binding {
                        ResolvedBinding::Table(table_range) => {
                            if let Some(context1) = context1
                                && (pass.vs_zero_constants_bound
                                    || pass.vs_cbv_slots[CONSTANTS_SLOT as usize] != table_range.0)
                            {
                                let first = table_range.first_constant();
                                let num = table_range.num_constants();
                                context1.VSSetConstantBuffers1(
                                    CONSTANTS_SLOT,
                                    1,
                                    Some(&self.frame_uniforms.buffer),
                                    Some(&first),
                                    Some(&num),
                                );
                                pass.vs_zero_constants_bound = false;
                                pass.vs_cbv_slots[CONSTANTS_SLOT as usize] = table_range.0;
                            }
                        }
                        ResolvedBinding::Fallback(idx) => {
                            context.VSSetConstantBuffers(
                                CONSTANTS_SLOT,
                                Some(slice::from_ref(&self.buffers[idx].buffer)),
                            );
                            pass.vs_zero_constants_bound = false;
                            pass.vs_cbv_slots[CONSTANTS_SLOT as usize] = u32::MAX;
                        }
                        ResolvedBinding::None => {}
                    }
                }
            }
            let mut ps_srv_batch = SrvBatch::new();
            let mut flush_ps_srv = |slot: u32, views: &[Option<ID3D11ShaderResourceView>]| {
                context.PSSetShaderResources(slot, Some(views));
            };
            let mut uniform_idx = 0usize;
            for (slot, binding) in step.resources().iter().enumerate() {
                let slot_u32 = slot as u32;
                match binding {
                    EffectBinding::Frame | EffectBinding::FramePixel => {
                        if ps_bindings.uses_srv(slot) {
                            let snapshot = sources.snapshot.context("the frame isn't available")?;
                            let view = &snapshot.whole;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_PS_SRVS || pass.ps_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                ps_srv_batch.push(slot, view, &mut flush_ps_srv);
                                pass.record_ps_srv(slot, ptr, snapshot.texture.as_raw() as usize);
                            }
                        }
                    }
                    EffectBinding::Texture(index) => {
                        if ps_bindings.uses_srv(slot) {
                            let texture = sources
                                .textures
                                .get(*index)
                                .context("no such effect texture")?;
                            let view = &texture.whole;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_PS_SRVS || pass.ps_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                ps_srv_batch.push(slot, view, &mut flush_ps_srv);
                                pass.record_ps_srv(slot, ptr, texture.texture.as_raw() as usize);
                            }
                        }
                    }
                    EffectBinding::TextureMip(index, mip) => {
                        if ps_bindings.uses_srv(slot) {
                            let texture = sources
                                .textures
                                .get(*index)
                                .context("no such effect texture")?;
                            let view = &texture.mip(*mip)?.source;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_PS_SRVS || pass.ps_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                ps_srv_batch.push(slot, view, &mut flush_ps_srv);
                                pass.record_ps_srv(slot, ptr, texture.texture.as_raw() as usize);
                            }
                        }
                    }
                    EffectBinding::Image(image) => {
                        if ps_bindings.uses_srv(slot) {
                            let image = self
                                .images
                                .get(&Rc::as_ptr(image))
                                .context("effect image wasn't prepared")?;
                            let view = &image.texture.whole;
                            let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                            if slot >= TRACKED_PS_SRVS || pass.ps_srv_ptrs[slot] != ptr || ptr == 0
                            {
                                ps_srv_batch.push(slot, view, &mut flush_ps_srv);
                                pass.record_ps_srv(
                                    slot,
                                    ptr,
                                    image.texture.texture.as_raw() as usize,
                                );
                            }
                        }
                    }
                    EffectBinding::LinearSampler => {
                        if ps_bindings.uses_sampler(slot) {
                            let bit = 1u16.checked_shl(slot_u32).unwrap_or(0);
                            if bit == 0 || pass.ps_samplers_mask & bit == 0 {
                                context
                                    .PSSetSamplers(slot_u32, Some(slice::from_ref(&fixed.sampler)));
                                pass.ps_samplers_mask |= bit;
                            }
                        }
                    }
                    EffectBinding::Uniform(_) => {
                        let resolved = resolve_uniform_slot(uniforms, slot, uniform_idx);
                        uniform_idx += 1;
                        match resolved {
                            ResolvedBinding::Table(table_range) => {
                                if let Some(context1) = context1 {
                                    let first = table_range.first_constant();
                                    let num = table_range.num_constants();
                                    if vs_bindings.uses_cbv(slot) {
                                        let bound = pass.vs_cbv_slots.get_mut(slot);
                                        if bound.as_deref() != Some(&table_range.0) {
                                            context1.VSSetConstantBuffers1(
                                                slot_u32,
                                                1,
                                                Some(&self.frame_uniforms.buffer),
                                                Some(&first),
                                                Some(&num),
                                            );
                                            if let Some(bound) = bound {
                                                *bound = table_range.0;
                                            }
                                            if slot == 0 {
                                                pass.dirty_vs_cbv0 = true;
                                            } else if slot == 1 {
                                                pass.dirty_vs_cbv1 = true;
                                            }
                                        }
                                    }
                                    if ps_bindings.uses_cbv(slot) {
                                        let bound = pass.ps_cbv_slots.get_mut(slot);
                                        if bound.as_deref() != Some(&table_range.0) {
                                            context1.PSSetConstantBuffers1(
                                                slot_u32,
                                                1,
                                                Some(&self.frame_uniforms.buffer),
                                                Some(&first),
                                                Some(&num),
                                            );
                                            if let Some(bound) = bound {
                                                *bound = table_range.0;
                                            }
                                            if slot == 0 {
                                                pass.dirty_ps_cbv0 = true;
                                            }
                                        }
                                    }
                                }
                            }
                            ResolvedBinding::Fallback(idx) => {
                                let buffer = Some(slice::from_ref(&self.buffers[idx].buffer));
                                if vs_bindings.uses_cbv(slot) {
                                    context.VSSetConstantBuffers(slot_u32, buffer);
                                    if let Some(bound) = pass.vs_cbv_slots.get_mut(slot) {
                                        *bound = u32::MAX;
                                    }
                                    if slot == 0 {
                                        pass.dirty_vs_cbv0 = true;
                                    } else if slot == 1 {
                                        pass.dirty_vs_cbv1 = true;
                                    }
                                }
                                if ps_bindings.uses_cbv(slot) {
                                    context.PSSetConstantBuffers(slot_u32, buffer);
                                    if let Some(bound) = pass.ps_cbv_slots.get_mut(slot) {
                                        *bound = u32::MAX;
                                    }
                                    if slot == 0 {
                                        pass.dirty_ps_cbv0 = true;
                                    }
                                }
                            }
                            ResolvedBinding::None => {}
                        }
                    }
                    EffectBinding::Storage(_) => {
                        if let ResolvedBinding::Fallback(idx) = resolve_storage_slot(uniforms, slot)
                        {
                            let view = &self.buffers[idx].view;
                            if vs_bindings.uses_srv(slot) {
                                context.VSSetShaderResources(slot_u32, Some(slice::from_ref(view)));
                                pass.record_vs_srv(slot);
                            }
                            if ps_bindings.uses_srv(slot) {
                                let ptr = view.as_ref().map_or(0, |v| v.as_raw() as usize);
                                if slot >= TRACKED_PS_SRVS
                                    || pass.ps_srv_ptrs[slot] != ptr
                                    || ptr == 0
                                {
                                    ps_srv_batch.push(slot, view, &mut flush_ps_srv);
                                    pass.record_ps_srv(slot, ptr, 0);
                                }
                            }
                        }
                    }
                    EffectBinding::Target => {}
                }
            }
            ps_srv_batch.flush(&mut flush_ps_srv);
            for scissor in scissors {
                if pass.scissor != Some(*scissor) {
                    context.RSSetScissorRects(Some(&[rect(*scissor)]));
                    pass.scissor = Some(*scissor);
                }
                context.DrawInstanced(
                    vertex_count,
                    instances.len() as u32,
                    vertices.start,
                    instances.start,
                );
            }
        }
        Ok(())
    }

    /// Returns the index into `self.buffers` of a buffer of `bytes` that starts with `values`.
    /// Small repeated buffers reuse their already-uploaded GPU contents without remapping;
    /// otherwise a pooled buffer is rewritten via `D3D11_MAP_WRITE_DISCARD` so earlier steps keep
    /// their data.
    fn buffer_index(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        kind: BufferKind,
        bytes: usize,
        values: &[f32],
    ) -> Result<usize> {
        let frame = self.pool.frame();
        let cacheable = bytes <= MAX_CACHED_BUFFER_BYTES;
        let hash = if cacheable { hash_f32_slice(values) } else { 0 };
        if cacheable
            && let Some(hit) = self.buffers.iter().position(|pooled| {
                pooled.kind == kind && pooled.bytes == bytes && pooled.matches(hash, values)
            })
        {
            let pooled = &mut self.buffers[hit];
            if !pooled.in_use {
                pooled.in_use = true;
                self.in_use_buffers.push(hit);
            }
            pooled.used_this_frame = true;
            pooled.last_frame = frame;
            return Ok(hit);
        }

        let reuse = self
            .buffers
            .iter()
            .position(|pooled| {
                !pooled.in_use
                    && !pooled.used_this_frame
                    && pooled.kind == kind
                    && pooled.bytes == bytes
            })
            .or_else(|| {
                (!cacheable || self.buffers.len() >= MAX_CACHED_BUFFERS).then(|| {
                    self.buffers.iter().position(|pooled| {
                        !pooled.in_use && pooled.kind == kind && pooled.bytes == bytes
                    })
                })?
            });
        let index = match reuse {
            Some(index) => index,
            None => {
                self.buffers.push(PooledBuffer::new(device, kind, bytes)?);
                self.buffers.len() - 1
            }
        };
        let buffer = self.buffers[index]
            .buffer
            .as_ref()
            .context("effect buffer missing")?;
        if let Err(error) = update_padded_f32_buffer(context, buffer, bytes, values) {
            self.return_buffers();
            self.buffers.swap_remove(index);
            return Err(error);
        }
        let pooled = &mut self.buffers[index];
        pooled.in_use = true;
        pooled.used_this_frame = true;
        pooled.last_frame = frame;
        pooled.remember(hash, values, cacheable);
        self.in_use_buffers.push(index);
        #[cfg(test)]
        {
            self.buffer_maps += 1;
        }
        Ok(index)
    }

    fn return_buffers(&mut self) {
        for index in self.in_use_buffers.drain(..) {
            if let Some(pooled) = self.buffers.get_mut(index) {
                pooled.in_use = false;
            }
        }
    }
}

impl PooledBuffer {
    fn new(device: &ID3D11Device, kind: BufferKind, bytes: usize) -> Result<Self> {
        let is_storage = kind == BufferKind::Storage;
        let description = D3D11_BUFFER_DESC {
            ByteWidth: bytes as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: if is_storage {
                D3D11_BIND_SHADER_RESOURCE.0 as u32
            } else {
                D3D11_BIND_CONSTANT_BUFFER.0 as u32
            },
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: if is_storage {
                D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32
            } else {
                0
            },
            StructureByteStride: 0,
        };
        let mut buffer = None;
        // SAFETY: the description and the output slot outlive the call.
        unsafe { device.CreateBuffer(&description, None, Some(&mut buffer)) }
            .context("creating an effect buffer")?;
        let buffer = buffer.context("creating an effect buffer")?;
        let mut view = None;
        if is_storage {
            let description = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_SRV_DIMENSION_BUFFEREX,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    BufferEx: D3D11_BUFFEREX_SRV {
                        FirstElement: 0,
                        NumElements: (bytes / 4) as u32,
                        Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                    },
                },
            };
            // SAFETY: the view covers exactly the buffer, and the output slot outlives the call.
            unsafe {
                device.CreateShaderResourceView(&buffer, Some(&description), Some(&mut view))
            }
            .context("creating a view of an effect buffer")?;
        }
        Ok(Self {
            kind,
            bytes,
            buffer: Some(buffer),
            view,
            in_use: false,
            used_this_frame: false,
            last_frame: 0,
            cached_hash: 0,
            cached_values: Vec::new(),
        })
    }
}

impl Texture {
    fn for_effect(device: &ID3D11Device, description: EffectTexture) -> Result<Self> {
        let format = texture_format(description.format);
        let usage = texture_usage(description.format);
        Self::new(device, description, format, usage, None)
    }

    /// Creates a texture, filled with rows of a length in bytes if there are `pixels`.
    fn new(
        device: &ID3D11Device,
        description: EffectTexture,
        format: DXGI_FORMAT,
        usage: D3D11_BIND_FLAG,
        pixels: Option<(&[u8], u32)>,
    ) -> Result<Self> {
        let [width, height] = description.size;
        let pixels = pixels.map(|(pixels, bytes_per_row)| D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: bytes_per_row,
            SysMemSlicePitch: 0,
        });
        let texture_description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: description.mip_levels,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: usage.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let pixels = pixels.as_ref().map(std::ptr::from_ref);
        let mut texture = None;
        // SAFETY: the caller checked that the pixels fill the only mip level, and everything outlives the call.
        unsafe { device.CreateTexture2D(&texture_description, pixels, Some(&mut texture)) }
            .with_context(|| format!("creating an effect texture of {width}x{height}"))?;
        let texture = texture.context("creating an effect texture")?;
        let source = |first_mip, mip_levels| -> Result<Option<ID3D11ShaderResourceView>> {
            let description = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: first_mip,
                        MipLevels: mip_levels,
                    },
                },
            };
            let mut view = None;
            // SAFETY: the texture has these mip levels, and the output slot outlives the call.
            unsafe {
                device.CreateShaderResourceView(&texture, Some(&description), Some(&mut view))
            }
            .context("creating a view of an effect texture")?;
            Ok(view)
        };
        let whole = source(0, description.mip_levels)?;
        let mips = (0..description.mip_levels)
            .map(|mip| {
                let mut views = MipViews {
                    source: match description.mip_levels {
                        1 => whole.clone(),
                        _ => source(mip, 1)?,
                    },
                    storage: None,
                    target: None,
                };
                if usage.contains(D3D11_BIND_UNORDERED_ACCESS) {
                    let description = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_UAV { MipSlice: mip },
                        },
                    };
                    let (view, description) =
                        (Some(&raw mut views.storage), Some(&raw const description));
                    // SAFETY: as for the views above.
                    unsafe { device.CreateUnorderedAccessView(&texture, description, view) }
                        .context("creating a storage view of an effect texture")?;
                }
                if usage.contains(D3D11_BIND_RENDER_TARGET) {
                    let description = D3D11_RENDER_TARGET_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_RTV { MipSlice: mip },
                        },
                    };
                    let (view, description) =
                        (Some(&raw mut views.target), Some(&raw const description));
                    // SAFETY: as for the views above.
                    unsafe { device.CreateRenderTargetView(&texture, description, view) }
                        .context("creating a target view of an effect texture")?;
                }
                Ok(views)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            texture,
            description,
            whole,
            mips,
        })
    }

    fn mip(&self, mip: u32) -> Result<&MipViews> {
        self.mips.get(mip as usize).context("no such mip level")
    }
}

impl FixedState {
    fn new(device: &ID3D11Device, shared_sampler: Option<ID3D11SamplerState>) -> Result<Self> {
        let sampler = match shared_sampler {
            Some(sampler) => Some(sampler),
            None => create_linear_clamp_sampler(device)?,
        };
        let blend_state = |source_over: bool| -> Result<ID3D11BlendState> {
            let (enable, below) = match source_over {
                true => (true, D3D11_BLEND_INV_SRC_ALPHA),
                false => (false, D3D11_BLEND_ZERO),
            };
            let mut description = D3D11_BLEND_DESC::default();
            description.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: enable.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: below,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: below,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut state = None;
            // SAFETY: as for the sampler.
            unsafe { device.CreateBlendState(&description, Some(&mut state)) }
                .context("creating an effect blend state")?;
            state.context("creating an effect blend state")
        };
        Ok(Self {
            sampler,
            replace: blend_state(false)?,
            source_over: blend_state(true)?,
            zero_constants: create_immutable_constant_buffer(device, &[0u32; 4])?,
        })
    }
}

fn update_padded_f32_buffer(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    bytes: usize,
    values: &[f32],
) -> Result<()> {
    let src_bytes = size_of_val(values);
    anyhow::ensure!(
        src_bytes <= bytes,
        "effect buffer upload ({src_bytes} bytes) exceeds buffer size ({bytes} bytes)"
    );
    let mut dest = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: `buffer` is a live dynamic buffer on `device_context`.
    unsafe {
        device_context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
    }
    let _unmap = defer(|| {
        // SAFETY: `Map` succeeded above and `buffer` stays alive while `_unmap` is live.
        unsafe { device_context.Unmap(buffer, 0) };
    });
    anyhow::ensure!(
        !dest.pData.is_null(),
        "dynamic effect buffer map returned null data pointer"
    );
    // SAFETY: `dest.pData` is non-null and mapped for write with capacity `>= bytes >= src_bytes`.
    unsafe {
        let dst = dest.pData.cast::<u8>();
        if src_bytes > 0 {
            std::ptr::copy_nonoverlapping(values.as_ptr().cast::<u8>(), dst, src_bytes);
        }
        if bytes > src_bytes {
            std::ptr::write_bytes(dst.add(src_bytes), 0, bytes - src_bytes);
        }
    }
    Ok(())
}

fn unbind_shader_resources(
    count: usize,
    set: impl FnMut(u32, &[Option<ID3D11ShaderResourceView>]),
) {
    unbind_shader_resources_from(0, count, set);
}

fn unbind_shader_resources_from(
    start: usize,
    count: usize,
    mut set: impl FnMut(u32, &[Option<ID3D11ShaderResourceView>]),
) {
    const UNBOUND: [Option<ID3D11ShaderResourceView>; 16] = [const { None }; 16];
    let mut offset = 0usize;
    while offset < count {
        let chunk = (count - offset).min(UNBOUND.len());
        set((start + offset) as u32, &UNBOUND[..chunk]);
        offset += chunk;
    }
}

/// Parses the DXBC `RDEF` chunk to discover which CBV, SRV, and sampler slots a compiled shader
/// actually reads. Falls back to [`StageBindings::ALL`] on any unexpected layout.
fn parse_dxbc_bindings(bytes: &[u8]) -> StageBindings {
    let read_u32 = |buf: &[u8], off: usize| -> Option<u32> {
        let slice = buf.get(off..off + 4)?;
        Some(u32::from_le_bytes(slice.try_into().ok()?))
    };
    if bytes.len() < 32 || &bytes[0..4] != b"DXBC" {
        return StageBindings::ALL;
    }
    let Some(chunk_count) = read_u32(bytes, 28) else {
        return StageBindings::ALL;
    };
    let chunk_count = chunk_count as usize;
    if bytes.len() < 32usize.saturating_add(chunk_count.saturating_mul(4)) {
        return StageBindings::ALL;
    }
    for idx in 0..chunk_count {
        let Some(offset) = read_u32(bytes, 32 + idx * 4).map(|v| v as usize) else {
            return StageBindings::ALL;
        };
        let Some(fourcc) = bytes.get(offset..offset + 4) else {
            return StageBindings::ALL;
        };
        let Some(chunk_size) = read_u32(bytes, offset + 4).map(|v| v as usize) else {
            return StageBindings::ALL;
        };
        if fourcc != b"RDEF" {
            continue;
        }
        let Some(data) = bytes.get(offset + 8..offset + 8 + chunk_size) else {
            return StageBindings::ALL;
        };
        let (Some(res_count), Some(res_offset)) = (
            read_u32(data, 8).map(|v| v as usize),
            read_u32(data, 12).map(|v| v as usize),
        ) else {
            return StageBindings::ALL;
        };
        let Some(&minor) = data.get(16) else {
            return StageBindings::ALL;
        };
        let Some(&major) = data.get(17) else {
            return StageBindings::ALL;
        };
        let entry_size = if major > 5 || (major == 5 && minor >= 1) {
            40usize
        } else {
            32usize
        };
        let Some(end) = res_count
            .checked_mul(entry_size)
            .and_then(|len| res_offset.checked_add(len))
        else {
            return StageBindings::ALL;
        };
        if end > data.len() {
            return StageBindings::ALL;
        }
        let mut bindings = StageBindings {
            cbv_mask: 0,
            srv_mask: 0,
            sampler_mask: 0,
        };
        for i in 0..res_count {
            let entry = &data[res_offset + i * entry_size..];
            let (Some(input_type), Some(bind_point), Some(bind_count)) =
                (read_u32(entry, 4), read_u32(entry, 20), read_u32(entry, 24))
            else {
                return StageBindings::ALL;
            };
            let count = bind_count.max(1);
            let Some(last) = bind_point.checked_add(count) else {
                return StageBindings::ALL;
            };
            for slot in bind_point..last {
                match input_type {
                    0 => {
                        if slot >= 16 {
                            return StageBindings::ALL;
                        }
                        bindings.cbv_mask |= 1u16 << slot;
                    }
                    1 | 2 | 5 | 7 => {
                        if slot < 16 {
                            bindings.srv_mask |= 1u16 << slot;
                        }
                    }
                    3 => {
                        if slot >= 16 {
                            return StageBindings::ALL;
                        }
                        bindings.sampler_mask |= 1u16 << slot;
                    }
                    4 | 6 | 8..=11 => {}
                    _ => return StageBindings::ALL,
                }
            }
        }
        return bindings;
    }
    StageBindings::ALL
}

/// Says why a shader is skipped that was compiled, or that failed before.
fn cant_run(source: &EffectSource, entry_points: EffectEntryPoints) -> String {
    format!("{}: {entry_points:?} can't run", source.label())
}

fn create_shaders(device: &ID3D11Device, bytecode: &Bytecode) -> Result<Shaders> {
    match bytecode.as_slice() {
        [vertex, fragment] => Ok(Shaders::Draw(
            super::create_vertex_shader(device, vertex)?,
            super::create_fragment_shader(device, fragment)?,
            parse_dxbc_bindings(vertex),
            parse_dxbc_bindings(fragment),
        )),
        [compute] => {
            let mut shader = None;
            // SAFETY: the bytecode and the output slot outlive the call.
            unsafe { device.CreateComputeShader(compute, None, Some(&mut shader)) }?;
            Ok(Shaders::Compute(
                shader.context("creating a compute shader")?,
                parse_dxbc_bindings(compute),
            ))
        }
        _ => anyhow::bail!("unexpected bytecode"),
    }
}

/// Finds what is wrong with a step before anything is drawn.
fn check_step(
    step: &EffectStep,
    textures: &[EffectTexture],
    image: Option<EffectTexture>,
) -> Result<()> {
    let level = |index: usize, mip: u32| {
        let texture = textures.get(index).context("no such effect texture")?;
        anyhow::ensure!(mip < texture.mip_levels, "no such mip level");
        anyhow::Ok(texture.format)
    };
    anyhow::ensure!(
        step.resources().len() <= D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT as usize,
        "an effect step binds more resources than Direct3D 11 supports"
    );
    let mut target_bindings = 0usize;
    for (slot, binding) in step.resources().iter().enumerate() {
        let slot = slot as u32;
        match binding {
            EffectBinding::Texture(index) => _ = level(*index, 0)?,
            EffectBinding::TextureMip(index, mip) => _ = level(*index, *mip)?,
            EffectBinding::LinearSampler => {
                anyhow::ensure!(slot < MAX_SAMPLERS, "a sampler can't be bound at {slot}");
            }
            EffectBinding::Uniform(values) => {
                anyhow::ensure!(
                    slot < MAX_UNIFORM_SLOT,
                    "an effect uniform can't be bound at {slot}"
                );
                anyhow::ensure!(
                    size_of_val(&**values) <= MAX_UNIFORM_BYTES,
                    "an effect uniform is too large"
                );
            }
            EffectBinding::Storage(values) => anyhow::ensure!(
                size_of_val(&**values) <= MAX_STORAGE_BYTES,
                "an effect storage buffer is too large"
            ),
            EffectBinding::Target => {
                anyhow::ensure!(
                    matches!(step, EffectStep::Compute { .. }),
                    "only a compute step's target is a storage texture"
                );
                target_bindings += 1;
                anyhow::ensure!(
                    target_bindings <= 1,
                    "a compute step can only bind one target texture"
                );
            }
            EffectBinding::Frame | EffectBinding::FramePixel | EffectBinding::Image(_) => {}
        }
    }
    let format = match step.target() {
        EffectTarget::Frame => None,
        EffectTarget::Texture { index, mip } => Some(level(index, mip)?),
        EffectTarget::Image => {
            let image = image.context("no image to write")?;
            anyhow::ensure!(
                image.mip_levels == 1,
                "steps can only write an effect image with one mip level"
            );
            Some(image.format)
        }
        EffectTarget::Kept => {
            let image = step.kept_image();
            let image = image.context("a kept draw's last binding is a kept image")?;
            anyhow::ensure!(
                image.texture.mip_levels == 1,
                "a kept image has one mip level"
            );
            Some(image.texture.format)
        }
    };
    let usage = match step {
        EffectStep::Compute { workgroups, .. } => {
            anyhow::ensure!(
                !matches!(step.target(), EffectTarget::Frame | EffectTarget::Kept),
                "a compute step can't write the frame or keep an image"
            );
            anyhow::ensure!(
                workgroups
                    .iter()
                    .all(|count| *count <= D3D11_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION),
                "an effect has too many workgroups"
            );
            D3D11_BIND_UNORDERED_ACCESS
        }
        EffectStep::Draw { area, vertices, .. } => {
            anyhow::ensure!(
                area.is_some() || format.is_some(),
                "a draw to the frame needs an area"
            );
            let vertex_count =
                u32::try_from(vertices.len()).context("too many vertices in effect")?;
            vertices
                .start
                .checked_add(vertex_count)
                .context("effect vertex range overflows u32")?;
            D3D11_BIND_RENDER_TARGET
        }
        EffectStep::Program { area, .. } => {
            anyhow::ensure!(
                area.is_some() || format.is_some(),
                "a draw to the frame needs an area"
            );
            D3D11_BIND_RENDER_TARGET
        }
    };
    if let Some(format) = format {
        anyhow::ensure!(
            texture_usage(format).contains(usage),
            "this step can't write a {format:?} effect texture"
        );
    }
    Ok(())
}

/// Stack-backed damage parts for the common case (`<= MAX_DAMAGE_REGIONS`), falling back to heap
/// storage only if more regions are supplied.
enum DamageParts {
    Inline {
        rects: [DamageRegion; MAX_DAMAGE_REGIONS],
        len: usize,
    },
    Overflow(Vec<DamageRegion>),
}

impl Default for DamageParts {
    fn default() -> Self {
        Self::Inline {
            rects: [DamageRegion {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }; MAX_DAMAGE_REGIONS],
            len: 0,
        }
    }
}

impl DamageParts {
    fn push(&mut self, region: DamageRegion) {
        match self {
            Self::Inline { rects, len } if *len < MAX_DAMAGE_REGIONS => {
                rects[*len] = region;
                *len += 1;
            }
            Self::Inline { rects, len } => {
                let mut overflow = Vec::with_capacity(*len + 1);
                overflow.extend_from_slice(&rects[..*len]);
                overflow.push(region);
                *self = Self::Overflow(overflow);
            }
            Self::Overflow(overflow) => overflow.push(region),
        }
    }

    fn as_slice(&self) -> &[DamageRegion] {
        match self {
            Self::Inline { rects, len } => &rects[..*len],
            Self::Overflow(overflow) => overflow.as_slice(),
        }
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

/// The parts of `regions` inside `area`.
fn parts(regions: &[DamageRegion], area: DamageRegion) -> DamageParts {
    let mut result = DamageParts::default();
    for region in regions {
        let part = region.intersect(area);
        if !part.is_empty() {
            result.push(part);
        }
    }
    result
}

#[inline]
fn resolve_uniform_slot(
    uniforms: ResolvedUniforms<'_>,
    slot: usize,
    uniform_idx: usize,
) -> ResolvedBinding {
    match uniforms {
        ResolvedUniforms::Prepared(ranges) => ranges
            .get(uniform_idx)
            .copied()
            .filter(|range| range.is_some())
            .map_or(ResolvedBinding::None, ResolvedBinding::Table),
        ResolvedUniforms::Fallback { inline, overflow } => {
            if slot < inline.len() {
                inline[slot]
            } else {
                overflow
                    .and_then(|list| list.iter().find(|&&(s, _)| s == slot).map(|&(_, r)| r))
                    .unwrap_or(ResolvedBinding::None)
            }
        }
    }
}

#[inline]
fn resolve_storage_slot(uniforms: ResolvedUniforms<'_>, slot: usize) -> ResolvedBinding {
    match uniforms {
        ResolvedUniforms::Prepared(_) => ResolvedBinding::None,
        ResolvedUniforms::Fallback { inline, overflow } => {
            if slot < inline.len() {
                inline[slot]
            } else {
                overflow
                    .and_then(|list| list.iter().find(|&&(s, _)| s == slot).map(|&(_, r)| r))
                    .unwrap_or(ResolvedBinding::None)
            }
        }
    }
}

#[inline]
fn region_contains(outer: DamageRegion, inner: DamageRegion) -> bool {
    outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

#[inline]
fn invalidate_snapshot_for_scissors(pass: &mut EffectPassState, scissors: &[DamageRegion]) {
    if let Some(valid) = pass.snapshot_valid
        && scissors
            .iter()
            .any(|scissor| !valid.intersect(*scissor).is_empty())
    {
        pass.snapshot_valid = None;
    }
}

/// Copies what is redrawn of `area`, skipping the copy if `pass.snapshot_valid` already covers it.
fn copy_area_cached(
    context: &ID3D11DeviceContext,
    frame: &Frame<'_>,
    snapshot: &ID3D11Texture2D,
    area: Bounds<ScaledPixels>,
    pass: &mut EffectPassState,
) {
    let [width, height] = frame.size;
    let Some(area) = effect_scissor(area, None, width, height) else {
        return;
    };
    let needed = DamageRegion::from(area);
    if pass
        .snapshot_valid
        .is_some_and(|valid| region_contains(valid, needed))
    {
        return;
    }
    for &part in parts(frame.regions, needed).as_slice() {
        let [left, top, right, bottom] =
            [part.left, part.top, part.right, part.bottom].map(|edge| edge as u32);
        let source = D3D11_BOX {
            left,
            top,
            front: 0,
            right,
            bottom,
            back: 1,
        };
        // SAFETY: the area lies within both textures, which have the same size and format.
        unsafe {
            context.CopySubresourceRegion(
                snapshot,
                0,
                left,
                top,
                0,
                frame.texture,
                0,
                Some(&source),
            );
        }
    }
    pass.snapshot_valid = Some(needed);
}

fn texture_usage(format: EffectFormat) -> D3D11_BIND_FLAG {
    match format {
        EffectFormat::Rgba8Unorm | EffectFormat::Rgba16Float => {
            D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS | D3D11_BIND_RENDER_TARGET
        }
        EffectFormat::R32Float => D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS,
        EffectFormat::R8Unorm => D3D11_BIND_SHADER_RESOURCE,
    }
}

fn texture_format(format: EffectFormat) -> DXGI_FORMAT {
    match format {
        EffectFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
        EffectFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
        EffectFormat::R32Float => DXGI_FORMAT_R32_FLOAT,
        EffectFormat::R8Unorm => DXGI_FORMAT_R8_UNORM,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directx_devices::{DirectXDevices, minimized_window_tests::TestWindow};
    use crate::directx_renderer::{D3D11Renderer, tests::test_renderer};
    use gpui::{
        BgraImage, Damage, DevicePixels, WindowBackgroundAppearance, point, size, test_effects,
    };

    const SIZE: [u32; 2] = [64, 64];
    const CLEAR: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const RED: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const CYAN: [u8; 4] = [255, 255, 0, 255];
    const MAGENTA: [u8; 4] = [255, 0, 255, 255];

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    fn fill(scene: &mut Scene, bounds: Bounds<ScaledPixels>, color: gpui::Hsla) {
        scene.insert_primitive(gpui::Quad {
            bounds,
            content_mask: gpui::ContentMask { bounds },
            background: color.into(),
            ..Default::default()
        });
    }

    fn paint(scene: &mut Scene, effect: BackdropEffect, clip_width: f32) {
        let clip = gpui::ContentMask {
            bounds: bounds(0., 0., clip_width, 64.),
        };
        scene.insert_primitive(PaintCustom::backdrop_effect(Rc::new(effect), clip));
    }

    /// `effects` over a red frame.
    fn scene(effects: impl IntoIterator<Item = BackdropEffect>) -> Scene {
        let mut scene = Scene::default();
        fill(&mut scene, bounds(0., 0., 64., 64.), gpui::red());
        for effect in effects {
            paint(&mut scene, effect, 64.);
        }
        scene.finish();
        scene
    }

    /// Red below an effect with a clip, opaque green above it.
    fn order_scene() -> Scene {
        let mut scene = Scene::default();
        fill(&mut scene, bounds(0., 0., 64., 64.), gpui::red());
        paint(
            &mut scene,
            test_effects::inversion([8., 8., 48., 48.], SIZE),
            48.,
        );
        fill(
            &mut scene,
            bounds(24., 24., 16., 16.),
            gpui::rgb(0x00ff00).into(),
        );
        scene.finish();
        scene
    }

    fn render(renderer: &mut D3D11Renderer, scene: &Scene) -> Result<BgraImage> {
        renderer.render(scene, CLEAR)?;
        renderer.read_render_target(WindowBackgroundAppearance::Opaque)
    }

    fn pixel(image: &BgraImage, x: usize, y: usize) -> [u8; 4] {
        image.pixels()[y * 64 + x]
    }

    /// The same effect with shaders that nothing has compiled yet, which `change` may change.
    fn with_new_shaders(
        mut effect: BackdropEffect,
        change: impl Fn(&str) -> String,
    ) -> BackdropEffect {
        for step in &mut effect.steps {
            if let EffectStep::Compute { shader, .. } | EffectStep::Draw { shader, .. } = step {
                shader.source = Box::leak(change(shader.source).into());
            }
        }
        effect
    }

    /// Fills `area` with what `source` has at the same place, using `fragment`.
    fn draw_step(
        fragment: &str,
        [x, y, width, height]: [f32; 4],
        source: EffectBinding,
        target: EffectTarget,
    ) -> EffectStep {
        EffectStep::Draw {
            shader: EffectShader {
                label: "test_draw_step",
                source: Box::leak(
                    format!(
                        "@group(0) @binding(0) var source: texture_2d<f32>;
                        @group(0) @binding(1) var linear: sampler;
                        @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {{
                            return vec4f(f32(i & 1u) * 4. - 1., f32(i >> 1u) * 4. - 1., 0., 1.);
                        }}
                        @fragment fn fragment(@builtin(position) at: vec4f) -> @location(0) vec4f {{
                            {fragment}
                        }}"
                    )
                    .into(),
                ),
                half_source: None,
            },
            vertex: "vertex",
            fragment: "fragment",
            bindings: vec![source, EffectBinding::LinearSampler],
            target,
            blend: EffectBlend::Replace,
            vertices: 0..3,
            area: Some(bounds(x, y, width, height)),
        }
    }

    #[test]
    fn unchanged_backdrops_skip_filter_dispatches() -> Result<()> {
        let mut partial = test_renderer(64, 64)?;
        let mut full = test_renderer(64, 64)?;
        for (scene, count) in test_effects::filtered_panels() {
            let before = partial.effects.dispatches;
            partial.render_changes(&scene, CLEAR, 1)?;
            let got = partial.read_render_target(WindowBackgroundAppearance::Opaque)?;
            assert!(got == render(&mut full, &scene)?);
            assert_eq!(partial.effects.dispatches - before, count);
        }
        Ok(())
    }

    #[test]
    fn effects_keep_the_drawing_order_and_their_clip() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let image = render(&mut renderer, &order_scene())?;
        assert_eq!(renderer.effects.runs(), 1);
        assert_eq!(pixel(&image, 2, 2), RED);
        assert_eq!(pixel(&image, 12, 12), CYAN);
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert_eq!(pixel(&image, 47, 12), CYAN);
        assert_eq!(pixel(&image, 48, 12), RED);
        assert!(renderer.supports_backdrop_effects());
        Ok(())
    }

    #[test]
    fn what_follows_an_effect_is_drawn_as_without_it() -> Result<()> {
        let paint_above = |scene: &mut Scene| {
            for x in [4., 36.] {
                let bounds = bounds(x, 4., 20., 20.);
                scene.insert_primitive(gpui::Quad {
                    bounds,
                    content_mask: gpui::ContentMask { bounds },
                    background: gpui::blue().into(),
                    corner_radii: gpui::Corners::all(ScaledPixels(6.)),
                    ..Default::default()
                });
                let mut builder = gpui::PathBuilder::fill();
                builder.move_to(point(gpui::px(x), gpui::px(36.)));
                builder.line_to(point(gpui::px(x + 20.), gpui::px(36.)));
                builder.line_to(point(gpui::px(x + 10.), gpui::px(60.)));
                builder.close();
                let mask = gpui::ContentMask {
                    bounds: Bounds {
                        origin: point(gpui::px(0.), gpui::px(0.)),
                        size: size(gpui::px(64.), gpui::px(64.)),
                    },
                };
                if let Ok(path) = builder.build() {
                    scene.insert_primitive(gpui::PaintedPath::new(
                        path,
                        1.0,
                        mask,
                        gpui::green().into(),
                    ));
                }
            }
            scene.finish();
        };
        let mut with_effect = Scene::default();
        fill(&mut with_effect, bounds(0., 0., 64., 64.), gpui::red());
        for area in [[0., 0., 64., 64.], [0., 0., 32., 64.]] {
            paint(&mut with_effect, test_effects::inversion(area, SIZE), 64.);
        }
        paint_above(&mut with_effect);
        let mut without = Scene::default();
        fill(&mut without, bounds(0., 0., 32., 64.), gpui::red());
        fill(
            &mut without,
            bounds(32., 0., 32., 64.),
            gpui::rgb(0x00ffff).into(),
        );
        paint_above(&mut without);

        let mut renderer = test_renderer(64, 64)?;
        let expected = render(&mut renderer, &without)?;
        assert!(render(&mut renderer, &with_effect)? == expected);
        assert_eq!(renderer.effects.runs(), 2);
        assert!(render(&mut renderer, &without)? == expected);
        Ok(())
    }

    #[test]
    fn effect_bindings_follow_steps_and_frames() -> Result<()> {
        let draw = |target, area, red, values: Vec<f32>| EffectStep::Draw {
            shader: EffectShader {
                label: "effect_bindings",
                half_source: None,
                source: "
                    @group(0) @binding(0) var<uniform> p: vec4f;
                    @group(0) @binding(1) var<storage, read> s: array<f32, 2>;
                    @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                        let n = i - 2u;
                        return vec4f(f32(n & 1u) * 4. - 1., f32(n >> 1u) * 4. - 1., 0., 1.);
                    }
                    @fragment fn fragment() -> @location(0) vec4f {
                        return vec4f(p.x, s[1], p.z, 1.);
                    }
                ",
            },
            vertex: "vertex",
            fragment: "fragment",
            bindings: vec![
                EffectBinding::Uniform(Rc::from([red])),
                EffectBinding::Storage(values.into()),
            ],
            target,
            blend: EffectBlend::Replace,
            vertices: 2..5,
            area,
        };
        let band = |x| Some(bounds(x, 0., 16., 64.));
        let frame = EffectTarget::Frame;
        let mut renderer = test_renderer(64, 64)?;
        for red in [1., 0., 1.] {
            let effect = BackdropEffect {
                bounds: bounds(0., 0., 64., 64.),
                textures: Vec::new(),
                steps: vec![
                    draw(frame, band(0.), red, vec![0., 1. - red]),
                    draw(frame, band(16.), 0., vec![0., 1.]),
                    draw(frame, band(32.), 1., vec![1., 0., 1.]),
                    // Reading past the end gives zero.
                    draw(frame, band(48.), 0., vec![]),
                ],
            };
            let image = render(&mut renderer, &scene([effect]))?;
            assert_eq!(pixel(&image, 8, 32), if red == 1. { RED } else { GREEN });
            assert_eq!(pixel(&image, 24, 32), GREEN);
            assert_eq!(pixel(&image, 40, 32), RED);
            assert_eq!(pixel(&image, 56, 32), BLACK);
        }
        Ok(())
    }

    #[test]
    fn compute_steps_and_images_draw() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let scene = scene([
            test_effects::channel_rotation([0., 0., 32., 64.], SIZE),
            test_effects::image_over(test_effects::green_image(), [32., 0., 32., 64.], SIZE),
        ]);
        for frame in 1..=3 {
            let image = render(&mut renderer, &scene)?;
            assert_eq!(pixel(&image, 16, 32), BLUE);
            assert_eq!(pixel(&image, 48, 32), GREEN);
            assert_eq!(renderer.effects.runs(), frame * 2);
        }
        Ok(())
    }

    #[test]
    fn steps_read_and_write_single_mip_levels() -> Result<()> {
        let level = |mip| EffectTarget::Texture { index: 0, mip };
        let effect = BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: vec![EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba16Float,
                mip_levels: 3,
            }],
            steps: vec![
                draw_step(
                    "return textureLoad(source, vec2i(at.xy), 0);",
                    [0., 0., 64., 64.],
                    EffectBinding::Frame,
                    level(0),
                ),
                EffectStep::Compute {
                    shader: EffectShader {
                        label: "test_half",
                        source: "
                            @group(0) @binding(0) var linear: sampler;
                            @group(0) @binding(1) var source: texture_2d<f32>;
                            @group(0) @binding(2) var half: texture_storage_2d<rgba16float, write>;
                            @compute @workgroup_size(8, 8)
                            fn shrink(@builtin(global_invocation_id) id: vec3u) {
                                let at = (vec2f(id.xy) + 0.5) / vec2f(textureDimensions(half));
                                textureStore(half, id.xy, textureSampleLevel(source, linear, at, 0.).gbra);
                            }
                        ",
                        half_source: None,
                    },
                    entry: "shrink",
                    bindings: vec![
                        EffectBinding::LinearSampler,
                        EffectBinding::TextureMip(0, 0),
                        EffectBinding::Target,
                    ],
                    target: level(1),
                    workgroups: [4, 4],
                },
                draw_step(
                    "return textureLoad(source, vec2i(at.xy) * 2, 0).gbra;",
                    [0., 0., 16., 16.],
                    EffectBinding::TextureMip(0, 1),
                    level(2),
                ),
                draw_step(
                    "return textureSampleLevel(source, linear, vec2f(0.5), floor(at.x / 16.));",
                    [0., 0., 48., 64.],
                    EffectBinding::Texture(0),
                    EffectTarget::Frame,
                ),
            ],
        };
        let mut renderer = test_renderer(64, 64)?;
        let image = render(&mut renderer, &scene([effect]))?;
        assert_eq!(pixel(&image, 8, 32), RED);
        assert_eq!(pixel(&image, 24, 32), BLUE);
        assert_eq!(pixel(&image, 40, 32), GREEN);
        assert_eq!(pixel(&image, 56, 32), RED);
        Ok(())
    }

    #[test]
    fn textures_are_written_in_the_formats_that_allow_it() -> Result<()> {
        for (format, drawable, writable) in [
            (EffectFormat::R8Unorm, false, false),
            (EffectFormat::R32Float, false, true),
            (EffectFormat::Rgba8Unorm, true, true),
            (EffectFormat::Rgba16Float, true, true),
        ] {
            let mut renderer = test_renderer(64, 64)?;
            let mut image = test_effects::green_image();
            Rc::get_mut(&mut image)
                .context("the image is shared")?
                .texture
                .format = format;
            let area = [0., 0., 64., 64.];
            let drawn = render(
                &mut renderer,
                &scene([test_effects::image_over(image, area, SIZE)]),
            )?;
            assert_eq!(
                pixel(&drawn, 32, 32),
                if drawable { GREEN } else { RED },
                "{format:?}"
            );

            let storage_format = match format {
                EffectFormat::R32Float => "r32float",
                EffectFormat::Rgba16Float => "rgba16float",
                EffectFormat::Rgba8Unorm | EffectFormat::R8Unorm => "rgba8unorm",
            };
            let source = format!(
                "@group(0) @binding(0) var written: texture_storage_2d<{storage_format}, write>;
                @compute @workgroup_size(8, 8)
                fn store(@builtin(global_invocation_id) id: vec3u) {{
                    textureStore(written, id.xy, vec4f(0.5, 0., 0., 1.));
                }}"
            );
            let effect = BackdropEffect {
                bounds: bounds(0., 0., 64., 64.),
                textures: vec![EffectTexture {
                    size: SIZE,
                    format,
                    mip_levels: 1,
                }],
                steps: vec![
                    EffectStep::Compute {
                        shader: EffectShader {
                            label: "test_write",
                            source: Box::leak(source.into()),
                            half_source: None,
                        },
                        entry: "store",
                        bindings: vec![EffectBinding::Target],
                        target: EffectTarget::Texture { index: 0, mip: 0 },
                        workgroups: [8, 8],
                    },
                    draw_step(
                        "return vec4f(0., 0., textureLoad(source, vec2i(at.xy), 0).r * 2., 1.);",
                        area,
                        EffectBinding::Texture(0),
                        EffectTarget::Frame,
                    ),
                ],
            };
            let image = render(&mut renderer, &scene([effect]))?;
            let [blue, _, red, _] = pixel(&image, 32, 32);
            assert_eq!((blue > 250, red == 0), (writable, writable), "{format:?}");
        }
        Ok(())
    }

    #[test]
    fn a_kept_image_holds_the_frame_of_the_effect_that_wrote_it() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let kept = test_effects::kept_image(SIZE);
        for (color, inverted) in [(gpui::red(), CYAN), (gpui::blue(), [0, 255, 255, 255])] {
            let mut scene = Scene::default();
            fill(&mut scene, bounds(0., 0., 64., 64.), color);
            paint(&mut scene, test_effects::keep(kept.clone()), 64.);
            fill(
                &mut scene,
                bounds(0., 0., 64., 64.),
                gpui::rgb(0x00ff00).into(),
            );
            paint(
                &mut scene,
                test_effects::image_over(kept.clone(), [32., 0., 32., 64.], SIZE),
                64.,
            );
            scene.finish();
            let image = render(&mut renderer, &scene)?;
            assert_eq!(pixel(&image, 16, 32), GREEN);
            assert_eq!(pixel(&image, 48, 32), inverted);
        }
        Ok(())
    }

    #[test]
    fn compute_reads_a_kept_target_after_pool_eviction() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        renderer.effects.pool.bytes_limit = 64 * 64 * 4;
        let small = test_effects::channel_rotation([0., 0., 32., 32.], [32, 32]);
        render(&mut renderer, &scene([small]))?;
        render(&mut renderer, &scene([]))?;
        assert_eq!(renderer.effects.pool.bytes(), 32 * 32 * 4);

        let kept = test_effects::kept_image(SIZE);
        let keep = test_effects::keep(kept.clone());
        let mut rotate = test_effects::channel_rotation([0., 0., 64., 64.], SIZE);
        let EffectStep::Compute { bindings, .. } = &mut rotate.steps[0] else {
            unreachable!()
        };
        bindings[0] = EffectBinding::Image(kept);
        let image = render(&mut renderer, &scene([keep, rotate]))?;
        assert_eq!(renderer.effects.pool.bytes(), 64 * 64 * 4);
        assert_eq!(pixel(&image, 32, 32), [0, 255, 255, 255]);
        Ok(())
    }

    #[test]
    fn a_damaged_corner_redraws_everything_that_the_effect_draws() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let scene = |corner| {
            let mut scene = Scene::default();
            fill(&mut scene, bounds(0., 0., 64., 64.), gpui::white());
            fill(&mut scene, bounds(9., 9., 3., 3.), corner);
            paint(
                &mut scene,
                test_effects::mirror([8., 8., 48., 48.], SIZE),
                64.,
            );
            scene.finish();
            scene
        };
        renderer.render_region(&scene(gpui::red()), CLEAR, None)?;
        let blue = scene(gpui::blue());
        let mut damage = Damage::default();
        damage.bounds = DamageRegion {
            left: 0,
            top: 0,
            right: 13,
            bottom: 13,
        };
        renderer.render_region(&blue, CLEAR, Some(&damage))?;
        let damaged = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert_eq!(pixel(&damaged, 53, 10), BLUE);
        assert!(damaged == render(&mut renderer, &blue)?);
        assert_eq!(renderer.effects.runs(), 3);

        // Away from the effect it isn't run.
        damage.bounds = DamageRegion {
            left: 0,
            top: 58,
            right: 64,
            bottom: 64,
        };
        renderer.render_region(&blue, CLEAR, Some(&damage))?;
        assert_eq!(renderer.effects.runs(), 3);
        assert!(damaged == renderer.read_render_target(WindowBackgroundAppearance::Opaque)?);
        Ok(())
    }

    #[test]
    fn distant_changes_below_a_pixel_effect_leave_the_gap_alone() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let scene = |corners, gap| {
            let mut scene = Scene::default();
            fill(&mut scene, bounds(0., 0., 64., 64.), gpui::white());
            fill(&mut scene, bounds(4., 4., 4., 4.), corners);
            fill(&mut scene, bounds(28., 28., 8., 8.), gap);
            fill(&mut scene, bounds(56., 56., 4., 4.), corners);
            let whole = [0., 0., 64., 64.];
            paint(&mut scene, test_effects::pixel_inversion(whole, SIZE), 64.);
            scene.finish();
            scene
        };
        let mut changes = gpui::FrameDamage::default();
        let mut advance = |scene: &Scene| {
            let target = gpui::FrameTarget {
                width: 64,
                height: 64,
                clear_color: CLEAR,
            };
            changes.advance(scene, &gpui::AtlasChanges::default(), target, 1)
        };
        let first = scene(gpui::red(), gpui::green());
        advance(&first);
        let damage = advance(&scene(gpui::blue(), gpui::green()));
        assert!(damage.sparse_regions().is_some());
        // The gap is marked with another color. Drawing it would show it.
        renderer.render_region(&first, CLEAR, None)?;
        renderer.render_region(&scene(gpui::blue(), gpui::red()), CLEAR, Some(&damage))?;
        let partial = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(partial == render(&mut renderer, &scene(gpui::blue(), gpui::green()))?);
        Ok(())
    }

    #[test]
    fn temporary_resources_are_released() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        renderer.effects.pool.bytes_limit = 64 * 64 * 4;
        let rotations = |effect_size| {
            scene([0., 32.].map(|x| test_effects::channel_rotation([x, 0., 32., 64.], effect_size)))
        };
        let two = rotations(SIZE);
        let green = scene([test_effects::image_over(
            test_effects::green_image(),
            [0., 0., 64., 64.],
            SIZE,
        )]);
        render(&mut renderer, &two)?;
        assert!(renderer.effects.snapshot.is_some());
        let within_budget = renderer.effects.pool.len();
        assert_eq!(within_budget, 1);

        render(&mut renderer, &green)?;
        assert!(renderer.effects.snapshot.is_none());
        assert_eq!(renderer.effects.images.len(), 1);
        drop(green);
        for _ in 0..=IDLE_FRAMES {
            render(&mut renderer, &Scene::default())?;
        }
        assert!(renderer.effects.pool.is_empty());
        assert!(renderer.effects.buffers.is_empty());
        assert!(renderer.effects.images.is_empty());
        Ok(())
    }

    #[test]
    fn a_shader_that_does_not_compile_only_costs_its_effect() -> Result<()> {
        let broken = || {
            with_new_shaders(
                test_effects::inversion([0., 0., 32., 64.], SIZE),
                |source| source.replace("textureLoad", "textureLode"),
            )
        };
        let mut renderer = test_renderer(64, 64)?;
        let both = scene([broken(), test_effects::inversion([32., 0., 32., 64.], SIZE)]);
        for _ in 0..2 {
            let image = render(&mut renderer, &both)?;
            assert_eq!(pixel(&image, 16, 32), RED);
            assert_eq!(pixel(&image, 48, 32), CYAN);
        }
        assert!(renderer.supports_backdrop_effects());
        let logged = renderer
            .effects
            .reported
            .iter()
            .filter(|message| message.contains("textureLode"));
        assert_eq!(logged.count(), 1);

        // With nothing else to show, the app has to draw something instead.
        let alone = scene([broken()]);
        renderer.effects.waits_for_shaders = false;
        while {
            render(&mut renderer, &alone)?;
            renderer.effects.incomplete()
        } {
            std::thread::yield_now();
        }
        assert!(!renderer.supports_backdrop_effects());
        let image = render(&mut renderer, &alone)?;
        assert!(!renderer.holds_frame());
        assert_eq!(pixel(&image, 16, 32), RED);
        Ok(())
    }

    #[test]
    fn a_device_without_compute_shaders_draws_the_rest() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        renderer.effects.supported = false;
        assert!(!renderer.supports_backdrop_effects());
        let image = render(&mut renderer, &order_scene())?;
        assert_eq!(pixel(&image, 12, 12), RED);
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert_eq!(renderer.effects.runs(), 0);
        Ok(())
    }

    #[test]
    fn a_frame_never_waits_for_shaders() -> Result<()> {
        let new = |area| with_new_shaders(test_effects::inversion(area, SIZE), str::to_owned);
        let mut renderer = test_renderer(64, 64)?;
        renderer.effects.waits_for_shaders = false;
        let (sender, ready) = std::sync::mpsc::channel();
        renderer.on_effects_ready(Arc::new(move || _ = sender.send(())));
        assert!(renderer.supports_backdrop_effects());

        // Nothing of the first effect can be drawn, so the app is asked for another scene.
        let left = scene([new([0., 0., 32., 64.])]);
        renderer.render(&left, CLEAR)?;
        assert!(renderer.holds_frame());
        assert_eq!(renderer.effects.runs(), 0);
        let fallback = scene([]);
        let image = render(&mut renderer, &fallback)?;
        assert!(!renderer.holds_frame());
        assert_eq!(pixel(&image, 16, 32), RED);
        ready.recv()?;
        assert!(renderer.supports_backdrop_effects());
        let image = render(&mut renderer, &left)?;
        assert!(!renderer.holds_frame());
        assert_eq!(pixel(&image, 16, 32), CYAN);
        assert_eq!(renderer.effects.runs(), 1);

        // One that comes later is left out until it is ready. Its image isn't shared with another effect.
        let image = test_effects::green_image();
        let late = test_effects::image_over(image, [32., 0., 32., 64.], SIZE);
        let mut both = scene([]);
        for effect in [
            BackdropEffect {
                bounds: bounds(0., 0., 32., 64.),
                textures: Vec::new(),
                steps: left
                    .customs
                    .iter()
                    .filter_map(PaintCustom::effect)
                    .flat_map(|placed| placed.effect.steps.clone())
                    .collect(),
            },
            with_new_shaders(late, str::to_owned),
        ] {
            paint(&mut both, effect, 64.);
        }
        both.finish();
        // Not even a window that could keep its last frame waits for it.
        let resources = renderer.resources.as_mut().context("no resources")?;
        resources.shows_frame = true;
        let image = render(&mut renderer, &both)?;
        assert!(!renderer.holds_frame() && !renderer.defers_frame());
        assert!(renderer.supports_backdrop_effects());
        assert!(renderer.effects.incomplete());
        assert_eq!(pixel(&image, 16, 32), CYAN);
        assert_eq!(pixel(&image, 48, 32), RED);
        ready.recv()?;
        let image = render(&mut renderer, &both)?;
        assert!(!renderer.effects.incomplete());
        assert_eq!(pixel(&image, 48, 32), GREEN);
        Ok(())
    }

    /// A red frame with a green group over it that inverts the red.
    fn group(start: BackdropEffect, end: BackdropEffect) -> Scene {
        let everywhere = bounds(0., 0., 64., 64.);
        let mut scene = Scene::default();
        fill(&mut scene, everywhere, gpui::red());
        paint(&mut scene, start, 64.);
        fill(&mut scene, everywhere, gpui::rgb(0x00ff00).into());
        paint(&mut scene, end, 64.);
        scene.finish();
        scene
    }

    #[test]
    fn a_frame_never_shows_a_part_of_a_group() -> Result<()> {
        let new = |effect| with_new_shaders(effect, str::to_owned);
        let mut renderer = test_renderer(64, 64)?;
        let kept = test_effects::kept_image(SIZE);
        let start = || test_effects::keep(kept.clone());
        let end = || test_effects::image_over(kept.clone(), [0., 0., 64., 64.], SIZE);
        let image = render(&mut renderer, &group(start(), end()))?;
        assert_eq!(pixel(&image, 32, 32), CYAN);

        renderer.effects.waits_for_shaders = false;
        let (sender, ready) = std::sync::mpsc::channel();
        renderer.on_effects_ready(Arc::new(move || _ = sender.send(())));
        for scene in [group(start(), new(end())), group(new(start()), end())] {
            renderer.render(&scene, CLEAR)?;
            assert!(renderer.holds_frame());
            ready.recv()?;
            assert!(renderer.supports_backdrop_effects());
            let image = render(&mut renderer, &scene)?;
            assert!(!renderer.holds_frame());
            assert_eq!(pixel(&image, 32, 32), CYAN);
        }
        Ok(())
    }

    #[test]
    fn a_window_keeps_its_last_frame_while_a_group_lacks_shaders() -> Result<()> {
        // Whether the app has to draw a scene without effects, and whether the last frame stays.
        const REFUSED: (bool, bool) = (true, false);
        const DEFERRED: (bool, bool) = (false, true);
        const SHOWN: (bool, bool) = (false, false);
        let window = TestWindow::new()?;
        let mut renderer = window.renderer(&DirectXDevices::new()?)?;
        let small = size(DevicePixels(64), DevicePixels(64));
        renderer.try_resize(small)?;
        let (sender, ready) = std::sync::mpsc::channel();
        renderer.on_effects_ready(Arc::new(move || _ = sender.send(())));
        let draw = |renderer: &mut D3D11Renderer, scene: &Scene| -> Result<_> {
            while !renderer.supports_backdrop_effects() {
                ready.recv()?;
            }
            renderer.draw(scene, WindowBackgroundAppearance::Opaque)?;
            Ok((renderer.holds_frame(), renderer.defers_frame()))
        };
        let new = |effect| with_new_shaders(effect, str::to_owned);
        let kept = test_effects::kept_image(SIZE);
        let start = || test_effects::keep(kept.clone());
        let end = || test_effects::image_over(kept.clone(), [0., 0., 64., 64.], SIZE);
        let unfinished = || group(start(), new(end()));
        let plain = scene([]);
        // Nothing has to wait for the shaders of `start` below.
        renderer.effects.waits_for_shaders = true;
        renderer.render(&group(start(), end()), CLEAR)?;
        renderer.effects.waits_for_shaders = false;

        // There is no frame that could stay.
        assert_eq!(draw(&mut renderer, &unfinished())?, REFUSED);
        assert_eq!(draw(&mut renderer, &plain)?, SHOWN);
        let scene = unfinished();
        assert_eq!(draw(&mut renderer, &scene)?, DEFERRED);
        while draw(&mut renderer, &scene)? != SHOWN {
            ready.recv()?;
        }
        // Without any effect that can be drawn, the app loses nothing.
        assert_eq!(
            draw(&mut renderer, &group(new(start()), new(end())))?,
            REFUSED
        );

        // The wait has an end, and the next one starts over.
        assert_eq!(draw(&mut renderer, &plain)?, SHOWN);
        assert_eq!(draw(&mut renderer, &unfinished())?, DEFERRED);
        let since = renderer.effects.waits_since.as_mut().context("no wait")?;
        *since = since.checked_sub(LONGEST_WAIT).context("no earlier time")?;
        assert_eq!(draw(&mut renderer, &unfinished())?, REFUSED);
        assert_eq!(draw(&mut renderer, &plain)?, SHOWN);
        assert_eq!(draw(&mut renderer, &unfinished())?, DEFERRED);

        // The last frame doesn't fill a window of another size.
        assert_eq!(draw(&mut renderer, &plain)?, SHOWN);
        renderer.try_resize(size(DevicePixels(80), DevicePixels(64)))?;
        assert_eq!(draw(&mut renderer, &unfinished())?, REFUSED);
        // The buffers of a window that was minimized are new.
        assert_eq!(draw(&mut renderer, &plain)?, SHOWN);
        renderer.release_window_buffers()?;
        renderer.try_resize(small)?;
        assert_eq!(draw(&mut renderer, &unfinished())?, REFUSED);
        Ok(())
    }

    #[test]
    fn a_lost_device_takes_no_effect_with_it() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let kept = test_effects::kept_image(SIZE);
        let scene = scene([
            test_effects::keep(kept.clone()),
            test_effects::channel_rotation([0., 0., 16., 64.], SIZE),
            test_effects::image_over(test_effects::green_image(), [16., 0., 16., 64.], SIZE),
            test_effects::image_over(kept, [32., 0., 16., 64.], SIZE),
        ]);
        let check = |renderer: &mut D3D11Renderer| -> Result<()> {
            let image = render(renderer, &scene)?;
            for (x, expected) in [(8, BLUE), (24, GREEN), (40, CYAN), (56, RED)] {
                assert_eq!(pixel(&image, x, 32), expected);
            }
            Ok(())
        };
        check(&mut renderer)?;
        let ready = Arc::new(AtomicBool::new(false));
        renderer.on_effects_ready(Arc::new({
            let ready = ready.clone();
            move || ready.store(true, Ordering::Release)
        }));

        renderer.handle_device_lost(&DirectXDevices::new()?)?;
        assert!(
            renderer.effects.shaders.effects().programs.is_empty()
                && renderer.effects.images.is_empty()
        );
        assert!(renderer.effects.on_ready.is_some());
        // The compiled shaders outlive the device, so this frame doesn't have to wait.
        renderer.effects.waits_for_shaders = false;
        assert!(renderer.supports_backdrop_effects());
        check(&mut renderer)?;
        assert!(!renderer.effects.incomplete() && !ready.load(Ordering::Acquire));
        assert_eq!(renderer.effects.runs(), 4);
        Ok(())
    }

    #[test]
    fn subpixel_text_covers_a_frame_that_an_effect_cleared() -> Result<()> {
        const TEXT_GROUP: EffectShader = EffectShader {
            label: "text_group",
            half_source: None,
            source: "
                @group(0) @binding(0) var frame: texture_2d<f32>;
                @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    return vec4f(f32(i & 1u) * 4. - 1., f32(i >> 1u) * 4. - 1., 0., 1.);
                }
                @fragment fn clear() -> @location(0) vec4f {
                    return vec4f(0.);
                }
                @fragment fn over_white(@builtin(position) at: vec4f) -> @location(0) vec4f {
                    let text = textureLoad(frame, vec2i(at.xy), 0);
                    return text + vec4f(1. - text.a);
                }
            ",
        };
        let mut renderer = test_renderer(64, 64)?;
        let key = gpui::RenderGlyphParams {
            font_id: gpui::FontId(0),
            glyph_id: gpui::GlyphId(1),
            font_size: gpui::px(16.),
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji: false,
            subpixel_rendering: true,
            dilation: 0,
        };
        let tile = renderer
            .sprite_atlas()
            .get_or_insert_with(key.into(), &mut || {
                let size = size(gpui::DevicePixels(16), gpui::DevicePixels(16));
                Ok(Some((size, vec![255; 16 * 16 * 4].into())))
            })?
            .context("no glyph tile")?;
        let area = bounds(0., 0., 64., 64.);
        let draw = |fragment, bindings| BackdropEffect {
            bounds: area,
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader: TEXT_GROUP,
                vertex: "vertex",
                fragment,
                bindings,
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 0..3,
                area: Some(area),
            }],
        };
        for is_cleared in [false, true] {
            let mut scene = Scene::default();
            fill(&mut scene, area, gpui::white());
            if is_cleared {
                paint(&mut scene, draw("clear", Vec::new()), 64.);
            }
            for (x, color) in [(16., gpui::black()), (32., gpui::black().opacity(0.5))] {
                let bounds = bounds(x, 16., 16., 16.);
                scene.insert_primitive(gpui::SubpixelSprite {
                    order: 0,
                    pad: 0,
                    bounds,
                    content_mask: gpui::ContentMask { bounds },
                    color,
                    tile,
                    transformation: gpui::TransformationMatrix::unit(),
                });
            }
            if is_cleared {
                paint(
                    &mut scene,
                    draw("over_white", vec![EffectBinding::Frame]),
                    64.,
                );
            }
            scene.finish();
            let image = render(&mut renderer, &scene)?;
            assert_eq!(pixel(&image, 8, 24), [255; 4], "{is_cleared}");
            assert_eq!(pixel(&image, 24, 24), BLACK, "{is_cleared}");
            let [blue, green, red, alpha] = pixel(&image, 40, 24);
            assert_eq!(alpha, 255, "{is_cleared}");
            for channel in [blue, green, red] {
                assert!((126..=129).contains(&channel), "{is_cleared}: {channel}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_generated_shader_is_compiled_once_and_draws_its_instances() -> Result<()> {
        let mut renderers = [test_renderer(64, 64)?, test_renderer(64, 64)?];
        let program = test_effects::generated("color");
        let effect = |instances| test_effects::generated_fill(&program, instances, SIZE);
        let (state, build) = renderers[0].prepare_backdrop_effect(&effect(0..1));
        assert_eq!(state, EffectState::Building);
        let build = build.context("nothing to wait for")?;
        // Nobody else waits for it, in this window or another one.
        for renderer in &renderers {
            let (state, build) = renderer.prepare_backdrop_effect(&effect(0..1));
            assert!(!matches!(state, EffectState::Failed(_)), "{state:?}");
            assert!(build.is_none());
        }
        std::thread::spawn(build)
            .join()
            .map_err(|_| anyhow::anyhow!("waiting failed"))?;
        for renderer in &mut renderers {
            renderer.effects.waits_for_shaders = false;
            let (state, build) = renderer.prepare_backdrop_effect(&effect(0..2));
            assert_eq!(state, EffectState::Ready);
            assert!(build.is_none());
            for (instances, expected) in [
                (0..1, [GREEN, RED]),
                (0..2, [GREEN, GREEN]),
                (1..2, [RED, GREEN]),
                (0..0, [RED, RED]),
            ] {
                let image = render(renderer, &scene([effect(instances)]))?;
                assert_eq!([16, 48].map(|x| pixel(&image, x, 32)), expected);
            }
        }
        Ok(())
    }

    #[test]
    fn a_generated_shader_does_not_turn_the_other_effects_off() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        renderer.effects.waits_for_shaders = false;
        let (sender, ready) = std::sync::mpsc::channel();
        renderer.on_effects_ready(Arc::new(move || _ = sender.send(())));
        let fill =
            |result| test_effects::generated_fill(&test_effects::generated(result), 0..2, SIZE);

        // The app should have asked first. It gets a frame without the effect, and later another one.
        let late = scene([fill("color")]);
        let image = render(&mut renderer, &late)?;
        assert!(!renderer.holds_frame() && renderer.supports_backdrop_effects());
        assert!(renderer.effects.incomplete());
        assert_eq!(pixel(&image, 32, 32), RED);
        ready.recv()?;
        let image = render(&mut renderer, &late)?;
        assert!(!renderer.effects.incomplete());
        assert_eq!(pixel(&image, 32, 32), GREEN);

        let broken = scene([fill("missing")]);
        renderer.render(&broken, CLEAR)?;
        ready.recv()?;
        let image = render(&mut renderer, &broken)?;
        assert!(!renderer.holds_frame() && renderer.supports_backdrop_effects());
        assert_eq!(pixel(&image, 32, 32), RED);

        // It doesn't turn them on either.
        let inversion = test_effects::inversion([0., 0., 32., 64.], SIZE);
        let glass = scene([with_new_shaders(inversion, |_| "fn".to_owned())]);
        renderer.render(&glass, CLEAR)?;
        ready.recv()?;
        renderer.render(&glass, CLEAR)?;
        assert!(!renderer.supports_backdrop_effects());
        let image = render(&mut renderer, &late)?;
        assert!(!renderer.holds_frame() && !renderer.supports_backdrop_effects());
        assert_eq!(pixel(&image, 32, 32), GREEN);
        Ok(())
    }

    #[test]
    fn a_generated_shader_does_not_speak_for_the_other_effects() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let (sender, ready) = std::sync::mpsc::channel();
        renderer.on_effects_ready(Arc::new(move || _ = sender.send(())));
        let [color, missing] = ["color", "missing"].map(test_effects::generated);
        let fill = |program| test_effects::generated_fill(program, 0..2, SIZE);
        for program in [&color, &missing] {
            let (_, build) = renderer.prepare_backdrop_effect(&fill(program));
            build.context("nothing to wait for")?();
        }
        renderer.effects.waits_for_shaders = false;

        // Glass can't be drawn yet, although the shader below it can.
        let inversion = || test_effects::inversion([0., 0., 32., 64.], SIZE);
        let glass = with_new_shaders(inversion(), str::to_owned);
        let both = scene([fill(&color), glass]);
        renderer.render(&both, CLEAR)?;
        assert!(renderer.holds_frame());
        // The app hears when it can, also if it drew the shader alone until then.
        render(&mut renderer, &scene([fill(&color)]))?;
        assert!(!renderer.holds_frame());
        ready.recv()?;
        assert!(renderer.supports_backdrop_effects());
        let image = render(&mut renderer, &both)?;
        assert!(!renderer.holds_frame() && renderer.supports_backdrop_effects());
        assert_eq!([16, 48].map(|x| pixel(&image, x, 32)), [MAGENTA, GREEN]);

        // A step that no renderer accepts isn't a broken shader, also not beside one.
        let mut without_area = inversion();
        if let [EffectStep::Draw { area, .. }] = without_area.steps.as_mut_slice() {
            *area = None;
        }
        render(&mut renderer, &scene([without_area, fill(&missing)]))?;
        assert!(!renderer.holds_frame() && renderer.supports_backdrop_effects());
        Ok(())
    }

    #[test]
    fn windows_share_the_shaders_of_their_device() -> Result<()> {
        let source = EffectSource::Program(test_effects::generated("color"));
        let entry_points = EffectEntryPoints::Draw {
            vertex: "vertex",
            fragment: "fragment",
        };
        let shaders = |renderer: &mut D3D11Renderer| -> Result<_> {
            let device = &renderer.devices.as_ref().context("no device")?.device;
            anyhow::ensure!(
                renderer
                    .effects
                    .ensure_shader(device, &source, entry_points)?,
                "the effect has no shaders"
            );
            let program = Program::new(&source, entry_points);
            let Some(Some(idx)) = renderer.effects.local_shaders.get(&program) else {
                anyhow::bail!("the effect has no shaders");
            };
            let Some(Some(Shaders::Draw(vertex, fragment, ..))) =
                renderer.effects.shader_table.get(*idx as usize)
            else {
                anyhow::bail!("the effect has no shaders");
            };
            let pipelines = &renderer.pipelines;
            Ok((
                [&pipelines.quad_pipeline.vertex, vertex].map(Clone::clone),
                [
                    &pipelines.quad_pipeline.fragment,
                    &pipelines.opaque_quad_pipeline.fragment,
                    fragment,
                ]
                .map(Clone::clone),
            ))
        };
        let font_params = crate::FontRenderingParams {
            gamma_ratios: [0.0; 4],
            grayscale_enhanced_contrast: 0.0,
            subpixel_enhanced_contrast: 0.0,
            is_bgr: false,
        };
        let devices = DirectXDevices::new()?;
        let created = shaders(&mut D3D11Renderer::new_offscreen(&devices, font_params)?)?;
        let mut renderers = [
            D3D11Renderer::new_offscreen(&devices, font_params)?,
            D3D11Renderer::new_offscreen(&devices, font_params)?,
        ];
        for renderer in &mut renderers {
            assert_eq!(shaders(renderer)?, created);
        }

        // Shaders can't move to the device that replaces a lost one.
        let replacement = DirectXDevices::new()?;
        for renderer in &mut renderers {
            renderer.handle_device_lost(&replacement)?;
        }
        let [recovered, other] = renderers.each_mut().map(shaders);
        let recovered = recovered?;
        assert_ne!(recovered, created);
        assert_eq!(recovered, other?);
        let mut remaining = D3D11Renderer::new_offscreen(&replacement, font_params)?;
        drop(renderers);
        assert!(!remaining.effects.shaders.effects().programs.is_empty());
        drop(source);
        render(&mut remaining, &scene([]))?;
        assert!(remaining.effects.shaders.effects().programs.is_empty());
        Ok(())
    }

    #[test]
    fn what_a_generated_shader_compiled_goes_with_it() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let [program, kept] = ["color", "color.rbga"].map(test_effects::generated);
        let [gone, stays] = [&program, &kept].map(|program| Arc::as_ptr(program) as usize);
        for program in [&program, &kept] {
            render(
                &mut renderer,
                &scene([test_effects::generated_fill(program, 0..2, SIZE)]),
            )?;
        }
        let known = |renderer: &D3D11Renderer, source: usize| {
            let shared = renderer.effects.shaders.effects();
            let mut programs = shared.programs.keys();
            (
                COMPILER.knows(source),
                programs.any(|program| program.source == source),
            )
        };
        render(&mut renderer, &scene([]))?;
        assert_eq!(known(&renderer, gone), (true, true));
        drop(program);
        render(&mut renderer, &scene([]))?;
        assert_eq!(known(&renderer, gone), (false, false));
        assert_eq!(known(&renderer, stays), (true, true));
        let replacement = test_effects::generated("color");
        let image = render(
            &mut renderer,
            &scene([
                test_effects::generated_fill(&replacement, 0..1, SIZE),
                test_effects::generated_fill(&kept, 1..2, SIZE),
            ]),
        )?;
        assert_eq!(pixel(&image, 16, 32), GREEN);
        assert_eq!(pixel(&image, 48, 32), BLUE);
        assert_eq!(renderer.effects.shader_table.len(), 2);
        Ok(())
    }

    #[test]
    fn overlapping_effects_see_each_other() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let scene = scene([
            test_effects::inversion([0., 0., 64., 64.], SIZE),
            test_effects::channel_rotation([0., 0., 32., 64.], SIZE),
        ]);
        let image = render(&mut renderer, &scene)?;
        assert_eq!(pixel(&image, 48, 32), CYAN);
        // Red gets the green, green the blue and blue the red of cyan.
        assert_eq!(pixel(&image, 16, 32), [0, 255, 255, 255]);
        assert_ne!(pixel(&image, 16, 32), MAGENTA);
        Ok(())
    }

    #[test]
    fn effect_reuses_finished_textures_in_draw_chain() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let mut effect = test_effects::inversion([0., 0., 64., 64.], SIZE);
        let mut draw = effect.steps.pop().context("missing draw step")?;
        for index in 0..4 {
            effect.textures.push(EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            });
            let mut offscreen = draw.clone();
            let EffectStep::Draw { target, area, .. } = &mut offscreen else {
                unreachable!()
            };
            *target = EffectTarget::Texture { index, mip: 0 };
            *area = None;
            effect.steps.push(offscreen);
            let EffectStep::Draw { bindings, .. } = &mut draw else {
                unreachable!()
            };
            bindings[1] = EffectBinding::Texture(index);
        }
        effect.steps.push(draw);
        let image = render(&mut renderer, &scene([effect]))?;
        // Five inversions turn red into cyan while reusing two pooled textures for all four slots.
        assert_eq!(pixel(&image, 32, 32), CYAN);
        assert_eq!(renderer.effects.pool.len(), 2);
        Ok(())
    }

    #[test]
    fn effect_pool_evicts_before_allocating_over_budget() -> Result<()> {
        assert_eq!(gpui::EFFECT_POOL_BYTES, 32 << 20);
        let mut renderer = test_renderer(64, 64)?;
        let budget = 64 * 64 * 4 + 56 * 56 * 4;
        renderer.effects.pool.bytes_limit = budget;
        render(
            &mut renderer,
            &scene([test_effects::channel_rotation([0., 0., 64., 64.], [48, 48])]),
        )?;
        render(
            &mut renderer,
            &scene([test_effects::channel_rotation([0., 0., 64., 64.], [64, 64])]),
        )?;
        assert_eq!(renderer.effects.pool.len(), 2);
        render(
            &mut renderer,
            &scene([test_effects::channel_rotation([0., 0., 64., 64.], [56, 56])]),
        )?;
        assert_eq!(renderer.effects.pool.len(), 2);
        let sizes: Vec<[u32; 2]> = renderer
            .effects
            .pool
            .iter()
            .map(|p| p.texture.description.size)
            .collect();
        assert!(sizes.contains(&[64, 64]));
        assert!(sizes.contains(&[56, 56]));
        assert!(!sizes.contains(&[48, 48]));
        assert!(renderer.effects.pool.peak_bytes() <= budget);
        Ok(())
    }

    #[test]
    fn steady_over_budget_effects_do_not_evict_each_other() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        renderer.effects.pool.bytes_limit = 64 * 64 * 4;
        let two = scene([
            test_effects::channel_rotation([0., 0., 32., 64.], [48, 48]),
            test_effects::channel_rotation([32., 0., 32., 64.], [64, 64]),
        ]);
        render(&mut renderer, &two)?;
        assert_eq!(renderer.effects.pool.len(), 2);
        let mut ptrs_before: Vec<usize> = renderer
            .effects
            .pool
            .iter()
            .map(|p| Rc::as_ptr(&p.texture) as usize)
            .collect();
        ptrs_before.sort_unstable();

        for _ in 0..3 {
            render(&mut renderer, &two)?;
        }
        assert_eq!(renderer.effects.pool.len(), 2);
        let mut ptrs_after: Vec<usize> = renderer
            .effects
            .pool
            .iter()
            .map(|p| Rc::as_ptr(&p.texture) as usize)
            .collect();
        ptrs_after.sort_unstable();
        assert_eq!(ptrs_before, ptrs_after);
        Ok(())
    }

    #[test]
    fn release_window_buffers_frees_transient_effect_resources_and_invalidates_shows() -> Result<()>
    {
        let window = TestWindow::new()?;
        let mut renderer = window.renderer(&DirectXDevices::new()?)?;
        renderer.effects.waits_for_shaders = true;
        let target = size(DevicePixels(64), DevicePixels(64));
        renderer.try_resize(target)?;

        let kept = test_effects::kept_image(SIZE);
        let effect_scene = scene([
            test_effects::keep(kept.clone()),
            test_effects::channel_rotation([0., 0., 16., 64.], SIZE),
            test_effects::image_over(test_effects::green_image(), [16., 0., 16., 64.], SIZE),
            test_effects::image_over(kept, [32., 0., 16., 64.], SIZE),
        ]);
        renderer.draw(&effect_scene, WindowBackgroundAppearance::Opaque)?;
        assert!(renderer.effects.snapshot.is_some());
        assert!(!renderer.effects.pool.is_empty());
        assert!(!renderer.effects.images.is_empty());
        assert!(renderer.effects.buffer_count() > 0);
        assert!(!renderer.effects.shaders.effects().programs.is_empty());

        renderer.release_window_buffers()?;
        assert!(renderer.effects.snapshot.is_none());
        assert!(renderer.effects.pool.is_empty());
        assert!(renderer.effects.images.is_empty());
        assert_eq!(renderer.effects.buffer_count(), 0);
        // Compiled shaders stay cached across minimize/restore.
        assert!(!renderer.effects.shaders.effects().programs.is_empty());
        assert!(!renderer.shows(&effect_scene, WindowBackgroundAppearance::Opaque));

        // Restoring the window redraws cleanly without waiting on shader recompilation.
        renderer.try_resize(target)?;
        renderer.effects.waits_for_shaders = false;
        let image = render(&mut renderer, &effect_scene)?;
        assert!(!renderer.effects.incomplete());
        for (x, expected) in [(8, BLUE), (24, GREEN), (40, CYAN), (56, RED)] {
            assert_eq!(pixel(&image, x, 32), expected);
        }
        Ok(())
    }

    #[test]
    fn failed_effect_step_returns_pooled_buffers_and_rejects_invalid_steps() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let (device, device_context) = {
            let devices = renderer.devices.as_ref().context("devices missing")?;
            (devices.device.clone(), devices.device_context.clone())
        };
        let effect = test_effects::channel_rotation([0., 0., 64., 64.], SIZE);
        render(
            &mut renderer,
            &scene([test_effects::channel_rotation([0., 0., 64., 64.], SIZE)]),
        )?;
        assert!(renderer.effects.buffer_count() > 0);

        // Trigger a mid-step error in `draw` after allocating a Uniform pooled buffer:
        // the first binding allocates a buffer, and the second references a missing texture.
        let mut failing_draw = effect
            .steps
            .iter()
            .find(|step| matches!(step, EffectStep::Draw { .. }))
            .context("expected draw step")?
            .clone();
        if let EffectStep::Draw { bindings, .. } = &mut failing_draw {
            *bindings = vec![
                EffectBinding::Uniform(vec![1.0, 2.0, 3.0, 4.0].into()),
                EffectBinding::Texture(99),
            ];
        }
        let sources = Sources {
            textures: &[],
            snapshot: None,
            image: None,
        };
        let target_view = renderer
            .resources
            .as_ref()
            .context("resources missing")?
            .render_target_view
            .clone();
        let gpu = GpuContext {
            device: &device,
            context: &device_context,
            context1: None,
        };
        assert!(
            renderer
                .effects
                .draw(
                    gpu,
                    &failing_draw,
                    &sources,
                    None,
                    DrawTarget {
                        view: &target_view,
                        target_res_ptr: 0,
                        is_frame_target: true,
                        size: SIZE,
                        scissors: &[DamageRegion {
                            left: 0,
                            top: 0,
                            right: 64,
                            bottom: 64,
                        }],
                    },
                    &mut EffectPassState::new(),
                )
                .is_err()
        );
        assert!(
            renderer.effects.buffers.iter().all(|pooled| !pooled.in_use),
            "pooled buffers leaked as in_use after a failing draw step"
        );

        // Reject more bindings than D3D11 supports.
        let too_many_bindings = EffectStep::Draw {
            shader: EffectShader {
                label: "too_many",
                half_source: None,
                source: "",
            },
            vertex: "vs",
            fragment: "fs",
            bindings: vec![
                EffectBinding::Frame;
                D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT as usize + 1
            ],
            target: EffectTarget::Frame,
            blend: EffectBlend::Replace,
            area: Some(bounds(0., 0., 64., 64.)),
            vertices: 0..4,
        };
        assert!(check_step(&too_many_bindings, &[], None).is_err());

        // Reject duplicate Target bindings in a compute step.
        let tex = EffectTexture {
            size: SIZE,
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        };
        let dup_targets = EffectStep::Compute {
            shader: EffectShader {
                label: "dup_targets",
                half_source: None,
                source: "",
            },
            entry: "cs",
            bindings: vec![EffectBinding::Target, EffectBinding::Target],
            target: EffectTarget::Texture { index: 0, mip: 0 },
            workgroups: [1, 1],
        };
        assert!(check_step(&dup_targets, &[tex], None).is_err());

        // Reject overflowing EffectContents::Pixels dimensions without panicking.
        let overflow_image = Rc::new(EffectImage {
            texture: EffectTexture {
                size: [u32::MAX, 2],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Pixels(vec![0; 16]),
        });
        assert!(
            renderer
                .effects
                .prepare_image_with_depth(gpu, &overflow_image, 0, &mut EffectPassState::new())
                .is_err()
        );

        // Reject deeply nested EffectContents::Steps exceeding MAX_EFFECT_IMAGE_DEPTH.
        let mut nested = test_effects::green_image();
        let leaf_shader = EffectShader {
            label: "nested_copy",
            half_source: None,
            source: "",
        };
        for _ in 0..=MAX_EFFECT_IMAGE_DEPTH + 1 {
            nested = Rc::new(EffectImage {
                texture: tex,
                contents: EffectContents::Steps {
                    textures: Vec::new(),
                    steps: vec![EffectStep::Draw {
                        shader: leaf_shader,
                        vertex: "vs",
                        fragment: "fs",
                        bindings: vec![EffectBinding::Image(nested)],
                        target: EffectTarget::Image,
                        blend: EffectBlend::Replace,
                        area: None,
                        vertices: 0..4,
                    }],
                },
            });
        }
        assert!(
            renderer
                .effects
                .prepare_image_with_depth(gpu, &nested, 0, &mut EffectPassState::new())
                .is_err()
        );

        Ok(())
    }

    #[test]
    fn release_idle_drops_snapshot_pool_buffers_and_expired_images_but_keeps_live_images()
    -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let live_image = test_effects::green_image();
        let dropped_image = Rc::new(EffectImage {
            texture: EffectTexture {
                size: [4, 4],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Pixels(vec![255; 4 * 4 * 4]),
        });
        let draw_image = |image: &Rc<EffectImage>| {
            let shader = EffectShader {
                label: "idle_image_test",
                half_source: None,
                source: "
                    @group(0) @binding(0) var image: texture_2d<f32>;
                    @group(0) @binding(1) var linear: sampler;
                    @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                        var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                        return vec4f(corners[i], 0., 1.);
                    }
                    @fragment fn fragment(@builtin(position) at: vec4f) -> @location(0) vec4f {
                        return textureSample(image, linear, at.xy / vec2f(64., 64.));
                    }
                ",
            };
            BackdropEffect {
                bounds: bounds(0., 0., 64., 64.),
                textures: Vec::new(),
                steps: vec![EffectStep::Draw {
                    shader,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![
                        EffectBinding::Image(image.clone()),
                        EffectBinding::LinearSampler,
                    ],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    area: Some(bounds(0., 0., 64., 64.)),
                    vertices: 0..4,
                }],
            }
        };

        let first_scene = scene([
            test_effects::channel_rotation([0., 0., 64., 64.], SIZE),
            draw_image(&live_image),
            draw_image(&dropped_image),
        ]);
        render(&mut renderer, &first_scene)?;
        assert!(renderer.effects.has_snapshot());
        assert!(!renderer.effects.pool.is_empty());
        assert!(renderer.effects.buffer_count() > 0);
        assert_eq!(renderer.effects.cached_image_count(), 2);

        drop(first_scene);
        drop(dropped_image);
        renderer.release_idle_buffers()?;
        assert!(!renderer.effects.has_snapshot());
        assert!(renderer.effects.pool.is_empty());
        assert_eq!(renderer.effects.buffer_count(), 0);
        assert_eq!(renderer.effects.cached_image_count(), 1);

        // Rendering again after idle release recreates snapshot/pool and reuses the live image.
        let second_scene = scene([
            test_effects::channel_rotation([0., 0., 64., 64.], SIZE),
            draw_image(&live_image),
        ]);
        let after_idle = render(&mut renderer, &second_scene)?;
        let mut fresh = test_renderer(64, 64)?;
        let reference = render(&mut fresh, &second_scene)?;
        assert!(after_idle == reference);
        Ok(())
    }

    #[test]
    fn steady_effect_reuses_cached_buffers_and_skips_vs_srv_unbinds() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let shader_cs = EffectShader {
            label: "cached_uniform_cs",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var dst: texture_storage_2d<rgba8unorm, write>;
                @group(0) @binding(2) var<uniform> params: vec3f;
                @compute @workgroup_size(8, 8)
                fn main(@builtin(global_invocation_id) id: vec3u) {
                    let dims = textureDimensions(dst);
                    if (id.x >= dims.x || id.y >= dims.y) { return; }
                    let c = textureLoad(src, vec2i(id.xy), 0);
                    textureStore(dst, vec2i(id.xy), vec4f(params.x, params.y, params.z, c.a));
                }
            ",
        };
        let shader_draw = EffectShader {
            label: "cached_uniform_draw",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var samp: sampler;
                @group(0) @binding(2) var<uniform> gain: vec3f;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                    let c = textureSample(src, samp, pos.xy / vec2f(64., 64.));
                    return vec4f(c.rgb * gain, 1.0);
                }
            ",
        };
        let make_scene = |color: [f32; 3], gain: [f32; 3]| {
            let effect = BackdropEffect {
                bounds: bounds(0., 0., 64., 64.),
                textures: vec![EffectTexture {
                    size: SIZE,
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                }],
                steps: vec![
                    EffectStep::Compute {
                        shader: shader_cs,
                        entry: "main",
                        bindings: vec![
                            EffectBinding::Frame,
                            EffectBinding::Target,
                            EffectBinding::Uniform(Rc::from(color)),
                        ],
                        target: EffectTarget::Texture { index: 0, mip: 0 },
                        workgroups: [8, 8],
                    },
                    EffectStep::Draw {
                        shader: shader_draw,
                        vertex: "vs",
                        fragment: "fs",
                        bindings: vec![
                            EffectBinding::Texture(0),
                            EffectBinding::LinearSampler,
                            EffectBinding::Uniform(Rc::from(gain)),
                        ],
                        target: EffectTarget::Frame,
                        blend: EffectBlend::Replace,
                        vertices: 0..4,
                        area: Some(bounds(0., 0., 64., 64.)),
                    },
                ],
            };
            scene([effect])
        };

        let first_scene = make_scene([0.0, 1.0, 0.0], [1.0, 1.0, 1.0]);
        let first_image = render(&mut renderer, &first_scene)?;
        assert_eq!(pixel(&first_image, 32, 32), GREEN);
        assert_eq!(
            renderer.effects.vs_srv_unbinds, 0,
            "draw step without Storage bindings should not unbind VS SRVs"
        );

        let maps_after_first = renderer.effects.buffer_maps;
        assert!(
            maps_after_first > 0,
            "first frame should upload compute workgroups and uniform buffers"
        );
        let second_image = render(&mut renderer, &first_scene)?;
        assert!(second_image == first_image);
        assert_eq!(
            renderer.effects.buffer_maps, maps_after_first,
            "steady-state frame should reuse cached uniform and workgroup buffers without remapping"
        );

        // Animated uniforms update pixels accurately and stay bounded by `MAX_CACHED_BUFFERS`.
        for step in 0..(MAX_CACHED_BUFFERS + 8) {
            let blue = if step % 2 == 0 { 1.0 } else { 0.0 };
            let animated = make_scene([0.0, 1.0 - blue, blue], [1.0, 1.0, 1.0]);
            let image = render(&mut renderer, &animated)?;
            let expected = if step % 2 == 0 { BLUE } else { GREEN };
            assert_eq!(pixel(&image, 32, 32), expected);
            assert!(renderer.effects.buffer_count() <= MAX_CACHED_BUFFERS);
        }

        renderer.release_idle_buffers()?;
        assert_eq!(renderer.effects.buffer_count(), 0);
        let after_idle = render(&mut renderer, &first_scene)?;
        assert!(after_idle == first_image);
        Ok(())
    }

    #[test]
    fn nonzero_vertex_start_and_storage_bindings_render_accurately() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let ps_only_shader = EffectShader {
            label: "offset_storage_draw_ps_only",
            half_source: None,
            source: "
                @group(0) @binding(0) var<storage, read> palette: array<vec4f>;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(
                        vec2f(0., 0.), vec2f(0., 0.), vec2f(0., 0.), vec2f(0., 0.),
                        vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.)
                    );
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs() -> @location(0) vec4f {
                    return palette[0];
                }
            ",
        };
        let ps_only_effect = BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader: ps_only_shader,
                vertex: "vs",
                fragment: "fs",
                bindings: vec![EffectBinding::Storage(Rc::from([0.0f32, 1.0, 1.0, 1.0]))],
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 4..8,
                area: Some(bounds(0., 0., 64., 64.)),
            }],
        };
        let image = render(&mut renderer, &scene([ps_only_effect]))?;
        assert_eq!(pixel(&image, 32, 32), CYAN);
        assert_eq!(
            renderer.effects.vs_srv_unbinds, 0,
            "fragment-only Storage binding should not bind or unbind VS SRVs"
        );

        let vs_storage_shader = EffectShader {
            label: "offset_storage_draw_vs",
            half_source: None,
            source: "
                @group(0) @binding(0) var<storage, read> palette: array<vec4f>;
                struct Out {
                    @builtin(position) pos: vec4f,
                    @location(0) color: vec4f,
                }
                @vertex fn vs(@builtin(vertex_index) i: u32) -> Out {
                    var corners = array(
                        vec2f(0., 0.), vec2f(0., 0.), vec2f(0., 0.), vec2f(0., 0.),
                        vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.)
                    );
                    return Out(vec4f(corners[i], 0., 1.), palette[0]);
                }
                @fragment fn fs(in: Out) -> @location(0) vec4f {
                    return in.color;
                }
            ",
        };
        let vs_storage_effect = BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader: vs_storage_shader,
                vertex: "vs",
                fragment: "fs",
                bindings: vec![EffectBinding::Storage(Rc::from([0.0f32, 1.0, 0.0, 1.0]))],
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 4..8,
                area: Some(bounds(0., 0., 64., 64.)),
            }],
        };
        let image = render(&mut renderer, &scene([vs_storage_effect]))?;
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert!(
            renderer.effects.vs_srv_unbinds > 0,
            "vertex Storage binding must unbind VS SRV after drawing"
        );
        Ok(())
    }

    #[test]
    fn parse_dxbc_bindings_discovers_stage_masks_and_falls_back_on_malformed() -> Result<()> {
        assert_eq!(parse_dxbc_bindings(&[]), StageBindings::ALL);
        assert_eq!(parse_dxbc_bindings(b"not dxbc"), StageBindings::ALL);

        let shader = EffectShader {
            label: "rdef_reflection_test",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var<uniform> tint: vec4f;
                @group(0) @binding(2) var samp: sampler;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                    return textureSampleLevel(src, samp, pos.xy * 0.01, 0.0) * tint;
                }
            ",
        };
        let source = EffectSource::Shader(shader);
        let entry_points = EffectEntryPoints::Draw {
            vertex: "vs",
            fragment: "fs",
        };
        let compiled = COMPILER.wait(Program::new(&source, entry_points), &source);
        let bytecode = compiled.as_ref().as_ref().expect("shader should compile");
        let vs = parse_dxbc_bindings(&bytecode[0]);
        let ps = parse_dxbc_bindings(&bytecode[1]);
        assert!(!vs.uses_cbv(1), "vertex shader does not read b1");
        assert!(!vs.uses_srv(0), "vertex shader does not read t0");
        assert!(ps.uses_cbv(1), "fragment shader reads b1");
        assert!(ps.uses_srv(0), "fragment shader reads t0");
        assert!(ps.uses_sampler(2), "fragment shader reads s2");
        assert!(!ps.uses_cbv(CONSTANTS_SLOT as usize));
        Ok(())
    }

    #[test]
    fn large_multi_chunk_uniforms_pack_into_frame_uniform_table_and_render() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let cbuffer_offsetting = renderer
            .devices
            .as_ref()
            .is_some_and(|devices| devices.cbuffer_offsetting);
        let shader = EffectShader {
            label: "large_uniform_draw",
            half_source: None,
            source: "
                struct BigParams {
                    area: vec4f,
                    padding: array<vec4f, 80>,
                    tail_color: vec4f,
                }
                @group(0) @binding(0) var<uniform> params: BigParams;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    let corner = vec2f(f32(i & 1u), f32(i >> 1u));
                    let at = (params.area.xy + corner * params.area.zw) / vec2f(64., 64.);
                    return vec4f(at.x * 2. - 1., 1. - at.y * 2., 0., 1.);
                }
                @fragment fn fs() -> @location(0) vec4f {
                    return params.tail_color;
                }
            ",
        };
        let make_effect = |x: f32, color: [f32; 4]| {
            let mut data = vec![0.0f32; 328]; // 1312 bytes = 6 chunks
            data[0..4].copy_from_slice(&[x, 0., 32., 64.]);
            data[324..328].copy_from_slice(&color);
            BackdropEffect {
                bounds: bounds(x, 0., 32., 64.),
                textures: Vec::new(),
                steps: vec![EffectStep::Draw {
                    shader,
                    vertex: "vs",
                    fragment: "fs",
                    bindings: vec![EffectBinding::Uniform(Rc::from(data))],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds(x, 0., 32., 64.)),
                }],
            }
        };
        let test_scene = scene([
            make_effect(0., [1., 0., 0., 1.]),
            make_effect(32., [0., 0., 1., 1.]),
        ]);
        let image = render(&mut renderer, &test_scene)?;
        assert_eq!(pixel(&image, 16, 32), RED);
        assert_eq!(pixel(&image, 48, 32), BLUE);
        if cbuffer_offsetting {
            assert!(
                renderer.effects.buffers.is_empty(),
                "1312-byte uniforms should pack into FrameUniformTable without fallback buffers"
            );
            let maps = renderer.effects.buffer_maps;
            let second = render(&mut renderer, &test_scene)?;
            assert!(second == image);
            assert_eq!(
                renderer.effects.buffer_maps, maps,
                "unchanged multi-chunk uniform table should skip remapping"
            );
        }
        Ok(())
    }

    #[test]
    fn kept_groups_and_cached_filters_match_full_redraw_across_recycled_images() -> Result<()> {
        use gpui::{ContentMask, Quad};
        const KEPT_SHADER: EffectShader = EffectShader {
            label: "d3d11_kept_group_test",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn copy_frag(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                    return textureLoad(src, vec2i(pos.xy), 0);
                }
            ",
        };
        let make_kept = || {
            Rc::new(EffectImage {
                texture: EffectTexture {
                    size: [64, 64],
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
                contents: EffectContents::Kept,
            })
        };
        let build_scene = |images: &[Rc<EffectImage>], caret: bool| {
            let mut s = Scene::default();
            let full = bounds(0., 0., 64., 64.);
            let clip = ContentMask { bounds: full };
            s.insert_primitive(Quad {
                bounds: full,
                content_mask: clip,
                background: gpui::red().into(),
                ..Default::default()
            });
            for (i, img) in images.iter().enumerate() {
                let x = (i % 5) as f32 * 8.;
                let y = (i / 5) as f32 * 8.;
                let area = bounds(x, y, 6., 6.);
                let gclip = ContentMask { bounds: area };
                s.insert_primitive(PaintCustom::backdrop_effect(
                    Rc::new(BackdropEffect {
                        bounds: area,
                        textures: Vec::new(),
                        steps: vec![EffectStep::Draw {
                            shader: KEPT_SHADER,
                            vertex: "vs",
                            fragment: "copy_frag",
                            bindings: vec![EffectBinding::Frame, EffectBinding::Image(img.clone())],
                            target: EffectTarget::Kept,
                            blend: EffectBlend::Replace,
                            vertices: 0..4,
                            area: None,
                        }],
                    }),
                    gclip,
                ));
                s.insert_primitive(PaintCustom::backdrop_effect(
                    Rc::new(BackdropEffect {
                        bounds: area,
                        textures: Vec::new(),
                        steps: vec![EffectStep::Draw {
                            shader: KEPT_SHADER,
                            vertex: "vs",
                            fragment: "copy_frag",
                            bindings: vec![EffectBinding::Image(img.clone())],
                            target: EffectTarget::Frame,
                            blend: EffectBlend::Replace,
                            vertices: 0..4,
                            area: Some(area),
                        }],
                    }),
                    gclip,
                ));
            }
            let mut filter = test_effects::channel_rotation([0., 32., 64., 32.], [64, 64]);
            filter.bounds = bounds(0., 32., 64., 32.);
            s.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(filter),
                ContentMask {
                    bounds: bounds(0., 32., 64., 32.),
                },
            ));
            if caret {
                s.insert_primitive(Quad {
                    bounds: bounds(20., 40., 4., 12.),
                    content_mask: clip,
                    background: gpui::white().into(),
                    ..Default::default()
                });
            }
            s.finish();
            s
        };

        let images_a: Vec<_> = (0..10).map(|_| make_kept()).collect();
        let mut images_swapped = images_a.clone();
        images_swapped.reverse();

        let mut partial = test_renderer(64, 64)?;
        let mut full = test_renderer(64, 64)?;

        let frame1 = build_scene(&images_a, false);
        partial.render_changes(&frame1, CLEAR, 1)?;
        let got1 = partial.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(got1 == render(&mut full, &frame1)?);
        let dispatches_after_1 = partial.effects.dispatches;
        assert_eq!(dispatches_after_1, 1);

        let frame2 = build_scene(&images_swapped, false);
        let runs_before_2 = partial.effects.runs();
        partial.render_changes(&frame2, CLEAR, 1)?;
        assert_eq!(partial.effects.runs(), runs_before_2);
        assert_eq!(partial.effects.dispatches, dispatches_after_1);

        let frame3 = build_scene(&images_a, true);
        partial.render_changes(&frame3, CLEAR, 1)?;
        let got3 = partial.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(got3 == render(&mut full, &frame3)?);
        assert_eq!(
            partial.effects.dispatches, dispatches_after_1,
            "unchanged filter below caret should hit the retained filter cache despite 20 kept customs"
        );
        Ok(())
    }

    #[test]
    fn frame_uniform_table_batches_scrolling_effects_and_handles_overflow_fallback() -> Result<()> {
        const SOLID_SHADER: EffectShader = EffectShader {
            label: "solid_uniform_batch_test",
            source: "
                @group(0) @binding(0) var<uniform> color: vec4<f32>;

                @vertex
                fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                    let x = select(-1.0, 1.0, (index & 1u) != 0u);
                    let y = select(1.0, -1.0, (index & 2u) != 0u);
                    return vec4<f32>(x, y, 0.0, 1.0);
                }

                @fragment
                fn fs() -> @location(0) vec4<f32> {
                    return color;
                }
            ",
            half_source: None,
        };

        let make_effect = |x: f32, y: f32, w: f32, h: f32, rgba: [f32; 4]| BackdropEffect {
            bounds: bounds(x, y, w, h),
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader: SOLID_SHADER,
                vertex: "vs",
                fragment: "fs",
                bindings: vec![EffectBinding::Uniform(rgba.to_vec().into())],
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 0..4,
                area: Some(bounds(x, y, w, h)),
            }],
        };

        let mut renderer = test_renderer(64, 64)?;
        let cbuffer_offsetting = renderer
            .devices
            .as_ref()
            .is_some_and(|devices| devices.cbuffer_offsetting && devices.device_context1.is_some());

        // Frame 1: 4 distinct uniforms across consecutive effects in one Customs batch.
        let frame1 = scene([
            make_effect(0., 0., 16., 64., [1.0, 0.0, 0.0, 1.0]),
            make_effect(16., 0., 16., 64., [0.0, 1.0, 0.0, 1.0]),
            make_effect(32., 0., 16., 64., [0.0, 0.0, 1.0, 1.0]),
            make_effect(48., 0., 16., 64., [0.0, 1.0, 1.0, 1.0]),
        ]);
        let image1 = render(&mut renderer, &frame1)?;
        for (x, expected) in [(8, RED), (24, GREEN), (40, BLUE), (56, CYAN)] {
            assert_eq!(pixel(&image1, x, 32), expected);
        }
        let maps_after_1 = renderer.effects.buffer_maps;
        if cbuffer_offsetting {
            assert_eq!(
                maps_after_1, 1,
                "all 4 distinct effect uniforms should upload in one FrameUniformTable map"
            );
            assert!(renderer.effects.buffers.is_empty());
        }

        // Frame 2: identical uniforms skip uploading completely.
        let image2 = render(&mut renderer, &frame1)?;
        assert!(image2 == image1);
        assert_eq!(renderer.effects.buffer_maps, maps_after_1);

        // Frame 3: all 4 uniforms change (simulating scroll) -> still only 1 map on D3D11.1.
        let frame3 = scene([
            make_effect(0., 0., 16., 64., [0.0, 1.0, 1.0, 1.0]),
            make_effect(16., 0., 16., 64., [0.0, 0.0, 1.0, 1.0]),
            make_effect(32., 0., 16., 64., [0.0, 1.0, 0.0, 1.0]),
            make_effect(48., 0., 16., 64., [1.0, 0.0, 0.0, 1.0]),
        ]);
        let image3 = render(&mut renderer, &frame3)?;
        for (x, expected) in [(8, CYAN), (24, BLUE), (40, GREEN), (56, RED)] {
            assert_eq!(pixel(&image3, x, 32), expected);
        }
        if cbuffer_offsetting {
            assert_eq!(renderer.effects.buffer_maps, maps_after_1 + 1);
        }

        // Frame 4: overflow past MAX_FRAME_UNIFORM_CHUNKS falls back cleanly to pooled buffers.
        let total = MAX_FRAME_UNIFORM_CHUNKS + 4;
        let mut overflow_effects = Vec::with_capacity(total);
        for i in 0..total {
            let x = if i + 1 == total { 32. } else { 0. };
            let rgba = if i + 1 == total {
                [0.0, 1.0, 0.0, 1.0]
            } else {
                [(i as f32 + 1.0) / (total as f32 + 1.0), 0.0, 0.0, 1.0]
            };
            overflow_effects.push(make_effect(x, 0., 32., 64., rgba));
        }
        let image4 = render(&mut renderer, &scene(overflow_effects))?;
        assert_eq!(pixel(&image4, 48, 32), GREEN);
        assert!(
            !renderer.effects.buffers.is_empty(),
            "overflow uniforms past MAX_FRAME_UNIFORM_SLOTS must fall back to pooled buffers"
        );
        renderer.effects.release_idle();
        assert_eq!(renderer.effects.buffer_count(), 0);
        Ok(())
    }

    #[test]
    fn kept_texture_pool_reuses_dropped_kept_images_and_releases_on_idle() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let first = test_effects::kept_image(SIZE);
        let first_ptr = Rc::as_ptr(&first);
        let _ = render(&mut renderer, &scene([test_effects::keep(first.clone())]))?;
        let first_tex_ptr = Rc::as_ptr(
            &renderer
                .effects
                .images
                .get(&first_ptr)
                .expect("first kept image cached")
                .texture,
        );
        drop(first);

        let second = test_effects::kept_image(SIZE);
        let second_ptr = Rc::as_ptr(&second);
        let mut rotate = test_effects::channel_rotation([0., 0., 64., 64.], SIZE);
        let EffectStep::Compute { bindings, .. } = &mut rotate.steps[0] else {
            unreachable!()
        };
        bindings[0] = EffectBinding::Image(second.clone());
        let image = render(
            &mut renderer,
            &scene([test_effects::keep(second.clone()), rotate]),
        )?;
        assert_eq!(pixel(&image, 32, 32), [0, 255, 255, 255]);
        let second_tex_ptr = Rc::as_ptr(
            &renderer
                .effects
                .images
                .get(&second_ptr)
                .expect("second kept image cached")
                .texture,
        );
        assert_eq!(second_tex_ptr, first_tex_ptr);
        assert!(renderer.effects.kept_pool.is_empty());

        drop(second);
        let _ = render(
            &mut renderer,
            &scene([test_effects::channel_rotation([0., 0., 64., 64.], SIZE)]),
        )?;
        assert_eq!(renderer.effects.kept_pool.len(), 1);
        assert!(renderer.effects.kept_pool_bytes > 0);

        assert!(renderer.effects.release_idle());
        assert!(renderer.effects.kept_pool.is_empty());
        assert_eq!(renderer.effects.kept_pool_bytes, 0);
        Ok(())
    }

    #[test]
    fn interleaved_effects_and_scene_batches_preserve_pass_state_and_pixels() -> Result<()> {
        use gpui::{ContentMask, Quad};
        let mut renderer = test_renderer(64, 64)?;
        let full = bounds(0., 0., 64., 64.);
        let clip = ContentMask { bounds: full };
        let mut s = Scene::default();
        // Base red quad across the frame.
        s.insert_primitive(Quad {
            bounds: full,
            content_mask: clip,
            background: gpui::rgb(0xff0000).into(),
            ..Default::default()
        });
        // First Customs batch: channel rotation turns red -> blue on the left half.
        s.insert_primitive(PaintCustom::backdrop_effect(
            Rc::new(test_effects::channel_rotation([0., 0., 32., 64.], SIZE)),
            ContentMask {
                bounds: bounds(0., 0., 32., 64.),
            },
        ));
        // Intervening regular quad batch: green strip in the middle.
        s.insert_primitive(Quad {
            bounds: bounds(16., 0., 32., 64.),
            content_mask: clip,
            background: gpui::rgb(0x00ff00).into(),
            ..Default::default()
        });
        // Second Customs batch in the same frame: invert right half (red -> cyan, green -> magenta).
        s.insert_primitive(PaintCustom::backdrop_effect(
            Rc::new(test_effects::inversion([32., 0., 32., 64.], SIZE)),
            ContentMask {
                bounds: bounds(32., 0., 32., 64.),
            },
        ));
        // Final regular quad after the second Customs batch: blue square at bottom-right.
        s.insert_primitive(Quad {
            bounds: bounds(48., 48., 16., 16.),
            content_mask: clip,
            background: gpui::rgb(0x0000ff).into(),
            ..Default::default()
        });
        s.finish();

        let image = render(&mut renderer, &s)?;
        assert_eq!(pixel(&image, 8, 32), BLUE);
        assert_eq!(pixel(&image, 24, 32), GREEN);
        assert_eq!(pixel(&image, 40, 32), MAGENTA);
        assert_eq!(pixel(&image, 56, 16), CYAN);
        assert_eq!(pixel(&image, 56, 56), BLUE);
        Ok(())
    }

    #[test]
    fn ping_pong_compute_chain_and_snapshot_reuse_render_accurately() -> Result<()> {
        const ROTATE_CS: EffectShader = EffectShader {
            label: "ping_pong_rotate_cs",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var dst: texture_storage_2d<rgba8unorm, write>;
                @compute @workgroup_size(8, 8)
                fn main(@builtin(global_invocation_id) id: vec3u) {
                    let c = textureLoad(src, vec2i(id.xy), 0);
                    textureStore(dst, vec2i(id.xy), vec4f(c.g, c.b, c.r, c.a));
                }
            ",
        };
        const BLIT_DRAW: EffectShader = EffectShader {
            label: "ping_pong_blit_draw",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                    return textureLoad(src, vec2i(pos.xy), 0);
                }
            ",
        };

        let mut renderer = test_renderer(64, 64)?;
        let kept = test_effects::kept_image(SIZE);
        // Three compute steps ping-ponging tex0 -> tex1 -> tex0 (3 channel rotations = identity),
        // preceded by a Kept write (which does not modify Frame, exercising snapshot reuse) and
        // followed by a Frame inversion (which must observe the updated Frame after the draw).
        let ping_pong = BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: vec![
                EffectTexture {
                    size: SIZE,
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
                EffectTexture {
                    size: SIZE,
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
            ],
            steps: vec![
                EffectStep::Compute {
                    shader: ROTATE_CS,
                    entry: "main",
                    bindings: vec![EffectBinding::Frame, EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Compute {
                    shader: ROTATE_CS,
                    entry: "main",
                    bindings: vec![EffectBinding::Texture(0), EffectBinding::Target],
                    target: EffectTarget::Texture { index: 1, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Compute {
                    shader: ROTATE_CS,
                    entry: "main",
                    bindings: vec![EffectBinding::Texture(1), EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Draw {
                    shader: BLIT_DRAW,
                    vertex: "vs",
                    fragment: "fs",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds(0., 0., 64., 64.)),
                },
            ],
        };
        let frame_scene = scene([
            test_effects::keep(kept),
            ping_pong,
            test_effects::inversion([0., 0., 32., 64.], SIZE),
        ]);
        // `scene(...)` paints a red quad underneath. After keep + 3x rotate (still red):
        // left half inverted -> cyan, right half remains red.
        let image = render(&mut renderer, &frame_scene)?;
        assert_eq!(pixel(&image, 16, 32), CYAN);
        assert_eq!(pixel(&image, 48, 32), RED);
        Ok(())
    }

    #[test]
    fn shader_fast_cache_invalidates_when_generated_program_is_released() -> Result<()> {
        let make_program = |r: f32, g: f32, b: f32| {
            Arc::new(gpui::EffectProgram {
                label: "fast_cache_program".into(),
                source: format!(
                    "
                    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {{
                        var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                        return vec4f(corners[i], 0., 1.);
                    }}
                    @fragment fn fs() -> @location(0) vec4f {{
                        return vec4f({r}, {g}, {b}, 1.0);
                    }}
                    "
                ),
            })
        };
        let program_scene = |program: &Arc<gpui::EffectProgram>| {
            scene([BackdropEffect {
                bounds: bounds(0., 0., 64., 64.),
                textures: Vec::new(),
                steps: vec![EffectStep::Program {
                    program: program.clone(),
                    vertex: "vs",
                    fragment: "fs",
                    bindings: Vec::new(),
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    instances: 0..1,
                    area: Some(bounds(0., 0., 64., 64.)),
                }],
            }])
        };

        let mut renderer = test_renderer(64, 64)?;
        let first = make_program(0.0, 1.0, 0.0);
        // Render twice so the second frame populates and hits `shader_fast_cache`.
        let img1 = render(&mut renderer, &program_scene(&first))?;
        assert_eq!(pixel(&img1, 32, 32), GREEN);
        let img1_cached = render(&mut renderer, &program_scene(&first))?;
        assert_eq!(pixel(&img1_cached, 32, 32), GREEN);
        drop(first);

        // Trigger `release_programs` with a new generated program that reuses the freed slot.
        let second = make_program(0.0, 0.0, 1.0);
        let img2 = render(&mut renderer, &program_scene(&second))?;
        assert_eq!(pixel(&img2, 32, 32), BLUE);
        let img2_cached = render(&mut renderer, &program_scene(&second))?;
        assert_eq!(pixel(&img2_cached, 32, 32), BLUE);
        Ok(())
    }

    #[test]
    fn path_srvs_rebind_after_effect_compute_transition_and_pool_eviction() -> Result<()> {
        use gpui::{ContentMask, PaintedPath, PathBuilder};

        const SLOT2_STORAGE_DRAW: EffectShader = EffectShader {
            label: "slot2_storage_draw",
            half_source: None,
            source: "
                @group(0) @binding(0) var<storage, read> pad0: array<vec4f>;
                @group(0) @binding(1) var<storage, read> pad1: array<vec4f>;
                @group(0) @binding(2) var<storage, read> color_buf: array<vec4f>;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    let offset = pad0[0].xy + pad1[0].xy + vec2f(color_buf[0].x - 1.0, 0.0);
                    return vec4f(corners[i] + offset, 0., 1.);
                }
                @fragment fn fs() -> @location(0) vec4f {
                    return pad0[0] + pad1[0] + color_buf[0];
                }
            ",
        };
        const SLOT2_TEX_DRAW: EffectShader = EffectShader {
            label: "slot2_tex_draw",
            half_source: None,
            source: "
                @group(0) @binding(0) var tex0: texture_2d<f32>;
                @group(0) @binding(1) var tex1: texture_2d<f32>;
                @group(0) @binding(2) var tex2: texture_2d<f32>;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                    let p = vec2i(pos.xy);
                    return textureLoad(tex0, p, 0)
                        + textureLoad(tex1, p, 0)
                        + textureLoad(tex2, p, 0);
                }
            ",
        };
        const CLEAR_CS: EffectShader = EffectShader {
            label: "slot2_clear_cs",
            half_source: None,
            source: "
                @group(0) @binding(0) var dst: texture_storage_2d<rgba8unorm, write>;
                @compute @workgroup_size(8, 8)
                fn main(@builtin(global_invocation_id) id: vec3u) {
                    textureStore(dst, vec2i(id.xy), vec4f(0.0, 0.0, 1.0, 1.0));
                }
            ",
        };

        let rect_path = |x: f32, w: f32, color: gpui::Rgba| -> Result<PaintedPath> {
            let mut builder = PathBuilder::fill();
            builder.move_to(gpui::point(gpui::px(x), gpui::px(0.0)));
            builder.line_to(gpui::point(gpui::px(x + w), gpui::px(0.0)));
            builder.line_to(gpui::point(gpui::px(x + w), gpui::px(64.0)));
            builder.line_to(gpui::point(gpui::px(x), gpui::px(64.0)));
            builder.close();
            let mask = ContentMask {
                bounds: Bounds {
                    origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                    size: gpui::size(gpui::px(64.0), gpui::px(64.0)),
                },
            };
            Ok(PaintedPath::new(builder.build()?, 1.0, mask, color.into()))
        };

        let mut renderer = test_renderer(64, 64)?;
        let clip = ContentMask {
            bounds: bounds(0., 0., 64., 64.),
        };
        let storage_zero: Rc<[f32]> = Rc::from([0.0, 0.0, 0.0, 0.0]);
        let storage_color: Rc<[f32]> = Rc::from([1.0, 1.0, 0.0, 1.0]);
        let tex_desc = EffectTexture {
            size: SIZE,
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        };

        // Case 1: Draw step clobbers VS/PS SRV slot 2, then a compute step unbinds VS/PS SRVs
        // before `pause_pass`. The path batch after the effect must still rebind path buffers.
        let effect_band = bounds(0., 16., 64., 32.);
        let compute_transition_effect = BackdropEffect {
            bounds: effect_band,
            textures: vec![tex_desc],
            steps: vec![
                EffectStep::Draw {
                    shader: SLOT2_STORAGE_DRAW,
                    vertex: "vs",
                    fragment: "fs",
                    bindings: vec![
                        EffectBinding::Storage(storage_zero.clone()),
                        EffectBinding::Storage(storage_zero.clone()),
                        EffectBinding::Storage(storage_color.clone()),
                    ],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(effect_band),
                },
                EffectStep::Draw {
                    shader: SLOT2_TEX_DRAW,
                    vertex: "vs",
                    fragment: "fs",
                    bindings: vec![
                        EffectBinding::Texture(0),
                        EffectBinding::Texture(0),
                        EffectBinding::Texture(0),
                    ],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(effect_band),
                },
                EffectStep::Compute {
                    shader: CLEAR_CS,
                    entry: "main",
                    bindings: vec![EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
            ],
        };
        let mut s1 = Scene::default();
        s1.insert_primitive(rect_path(0., 16., gpui::rgb(0xff0000))?);
        s1.insert_primitive(PaintCustom::backdrop_effect(
            Rc::new(compute_transition_effect),
            clip,
        ));
        s1.insert_primitive(rect_path(40., 20., gpui::rgb(0x00ff00))?);
        s1.finish();
        assert_eq!(
            s1.batches()
                .filter(|b| matches!(b, gpui::PrimitiveBatch::Paths(_)))
                .count(),
            2
        );

        let img1 = render(&mut renderer, &s1)?;
        assert_eq!(pixel(&img1, 8, 8), RED);
        assert_eq!(pixel(&img1, 50, 32), GREEN);
        assert_eq!(renderer.last_pass_stats.path_binds, 2);

        // Case 2: Age the unused pooled texture from Case 1 past the pool's protection window so
        // `pool.end_run()` actually evicts it and unbinds draw SRVs after slot 2 is bound.
        assert_eq!(renderer.effects.pool.len(), 1);
        let make_eviction_effect = || BackdropEffect {
            bounds: effect_band,
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader: SLOT2_STORAGE_DRAW,
                vertex: "vs",
                fragment: "fs",
                bindings: vec![
                    EffectBinding::Storage(storage_zero.clone()),
                    EffectBinding::Storage(storage_zero.clone()),
                    EffectBinding::Storage(storage_color.clone()),
                ],
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 0..4,
                area: Some(effect_band),
            }],
        };
        // Advance `pool.frame()` by one without touching the pooled texture so that the following
        // frame satisfies `last_frame + 1 < frame` in `TrimMode::ProtectRecent`.
        let _ = render(&mut renderer, &scene([make_eviction_effect()]))?;
        assert_eq!(renderer.effects.pool.len(), 1);

        renderer.effects.pool.bytes_limit = 0;
        let mut s2 = Scene::default();
        s2.insert_primitive(rect_path(0., 16., gpui::rgb(0xff0000))?);
        s2.insert_primitive(PaintCustom::backdrop_effect(
            Rc::new(make_eviction_effect()),
            clip,
        ));
        s2.insert_primitive(rect_path(40., 20., gpui::rgb(0x0000ff))?);
        s2.finish();
        assert_eq!(
            s2.batches()
                .filter(|b| matches!(b, gpui::PrimitiveBatch::Paths(_)))
                .count(),
            2
        );

        let img2 = render(&mut renderer, &s2)?;
        assert!(
            renderer.effects.pool.is_empty(),
            "expected aged unused pooled texture to be evicted during end_run"
        );
        assert_eq!(pixel(&img2, 8, 8), RED);
        assert_eq!(pixel(&img2, 50, 32), BLUE);
        assert_eq!(renderer.last_pass_stats.path_binds, 2);
        Ok(())
    }

    #[test]
    fn skipped_effect_rolls_back_frame_uniform_table_entries() -> Result<()> {
        const UNIFORM_FILL: EffectShader = EffectShader {
            label: "rollback_uniform_fill",
            half_source: None,
            source: "
                @group(0) @binding(0) var<uniform> color: vec4f;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs() -> @location(0) vec4f {
                    return color;
                }
            ",
        };
        const BROKEN_SHADER: EffectShader = EffectShader {
            label: "rollback_broken_shader",
            half_source: None,
            source: "this is not valid wgsl",
        };

        let make_fill_step = |rgba: [f32; 4]| EffectStep::Draw {
            shader: UNIFORM_FILL,
            vertex: "vs",
            fragment: "fs",
            bindings: vec![EffectBinding::Uniform(Rc::from(rgba))],
            target: EffectTarget::Frame,
            blend: EffectBlend::Replace,
            vertices: 0..4,
            area: Some(bounds(0., 0., 64., 64.)),
        };

        let mut renderer = test_renderer(64, 64)?;
        // Warm `UNIFORM_FILL` so step 0 of the skipped effects packs into `frame_uniforms` during
        // `scan_and_prepare_steps` before step 1 triggers failure or pending compilation.
        let ready_uniform = [0.0, 1.0, 0.0, 1.0];
        let make_ready_effect = || BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: Vec::new(),
            steps: vec![make_fill_step(ready_uniform)],
        };
        let warm = render(&mut renderer, &scene([make_ready_effect()]))?;
        assert_eq!(pixel(&warm, 32, 32), GREEN);

        let failed_uniform = [0.11, 0.22, 0.33, 1.0];
        let make_failed_effect = || BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: Vec::new(),
            steps: vec![
                make_fill_step(failed_uniform),
                EffectStep::Draw {
                    shader: BROKEN_SHADER,
                    vertex: "vs",
                    fragment: "fs",
                    bindings: Vec::new(),
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds(0., 0., 64., 64.)),
                },
            ],
        };
        // Wait once so `BROKEN_SHADER` finishes failing and is recorded as broken in `local_shaders`.
        let _ = render(
            &mut renderer,
            &scene([make_failed_effect(), make_ready_effect()]),
        )?;

        let pending_program = Arc::new(gpui::EffectProgram {
            label: "rollback_pending_program".into(),
            source: "
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs() -> @location(0) vec4f {
                    return vec4f(0.0, 0.0, 1.0, 1.0);
                }
            "
            .into(),
        });
        let pending_uniform = [0.44, 0.55, 0.66, 1.0];
        let pending_effect = BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: Vec::new(),
            steps: vec![
                make_fill_step(pending_uniform),
                EffectStep::Program {
                    program: pending_program,
                    vertex: "vs",
                    fragment: "fs",
                    bindings: Vec::new(),
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    instances: 0..1,
                    area: Some(bounds(0., 0., 64., 64.)),
                },
            ],
        };

        renderer.effects.waits_for_shaders = false;
        let image = render(
            &mut renderer,
            &scene([make_failed_effect(), pending_effect, make_ready_effect()]),
        )?;
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert!(
            renderer
                .effects
                .frame_uniforms
                .slot_for(&failed_uniform)
                .is_none()
        );
        assert!(
            renderer
                .effects
                .frame_uniforms
                .slot_for(&pending_uniform)
                .is_none()
        );
        if renderer
            .devices
            .as_ref()
            .is_some_and(|devices| devices.cbuffer_offsetting)
        {
            assert!(
                renderer
                    .effects
                    .frame_uniforms
                    .slot_for(&ready_uniform)
                    .is_some()
            );
            assert_eq!(renderer.effects.frame_uniforms.entries.len(), 1);
            assert!(renderer.effects.buffers.is_empty());
        }
        Ok(())
    }

    #[test]
    fn cs_srv_rebinds_after_overlapping_uav_hazard() -> Result<()> {
        const OVERLAP_WRITE_CS: EffectShader = EffectShader {
            label: "overlap_write_cs",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var dst: texture_storage_2d<rgba8unorm, write>;
                @compute @workgroup_size(8, 8)
                fn main(@builtin(global_invocation_id) id: vec3u) {
                    let hazard = textureLoad(src, vec2i(id.xy), 0).r;
                    textureStore(dst, vec2i(id.xy), vec4f(hazard, 1.0, 0.0, 1.0));
                }
            ",
        };
        const COPY_CS: EffectShader = EffectShader {
            label: "overlap_copy_cs",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var dst: texture_storage_2d<rgba8unorm, write>;
                @compute @workgroup_size(8, 8)
                fn main(@builtin(global_invocation_id) id: vec3u) {
                    textureStore(dst, vec2i(id.xy), textureLoad(src, vec2i(id.xy), 0));
                }
            ",
        };
        const BLIT_DRAW: EffectShader = EffectShader {
            label: "overlap_blit_draw",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    var corners = array(vec2f(-1., -1.), vec2f(1., -1.), vec2f(-1., 1.), vec2f(1., 1.));
                    return vec4f(corners[i], 0., 1.);
                }
                @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                    return textureLoad(src, vec2i(pos.xy), 0);
                }
            ",
        };

        let mut renderer = test_renderer(64, 64)?;
        let tex_desc = EffectTexture {
            size: SIZE,
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        };
        let effect = BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: vec![tex_desc, tex_desc],
            steps: vec![
                // Step 0 binds tex0 as both UAV and CS SRV slot 0: D3D11 forces slot 0 to NULL.
                EffectStep::Compute {
                    shader: OVERLAP_WRITE_CS,
                    entry: "main",
                    bindings: vec![EffectBinding::Texture(0), EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
                // Step 1 switches UAV to tex1 and reads tex0 at the same CS SRV slot 0; the slot
                // must be rebound instead of hitting a stale cache entry from step 0.
                EffectStep::Compute {
                    shader: COPY_CS,
                    entry: "main",
                    bindings: vec![EffectBinding::Texture(0), EffectBinding::Target],
                    target: EffectTarget::Texture { index: 1, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Draw {
                    shader: BLIT_DRAW,
                    vertex: "vs",
                    fragment: "fs",
                    bindings: vec![EffectBinding::Texture(1)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds(0., 0., 64., 64.)),
                },
            ],
        };
        let image = render(&mut renderer, &scene([effect]))?;
        assert_eq!(pixel(&image, 32, 32), GREEN);
        Ok(())
    }
}
