mod effect;
mod effect_shaders;
mod shader_cache;
mod shared_shaders;

use std::{
    mem,
    ops::Range,
    path::PathBuf,
    rc::Rc,
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use gpui::{
    AtlasTextureId, BackdropEffect, Bounds, BufferRetention, CornerCurve, Corners, Damage,
    DamageRect, DamageRegion, DevicePixels, Edges, EffectBuild, EffectEntryPoints, EffectShader,
    EffectState, FrameDamage, FrameTarget, GpuSpecs, Hsla, InstanceBufferRetention,
    InstanceScratch, MAX_DAMAGE_REGIONS, MAX_IDLE_BUFFER_BYTES, MAX_INSTANCE_BUFFER_SIZE,
    MonochromeSprite, PaintSurface, PaintedFrame, PartialQuads, PathCurve, PathPaint, PathScratch,
    PathTile, PlatformAtlas, PolychromeSprite, PrimitiveBatch, Quad, Rgba, Scene, Shadow, Size,
    SubpixelSprite, Underline, WindowBackgroundAppearance, can_use_depth16,
    for_each_visible_path_tile_run, quad_depth, quad_depth_scale,
};
use gpui_util::{ResultExt, defer};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
#[cfg(any(test, feature = "headless-renderer"))]
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_USAGE_STAGING,
};
#[cfg(debug_assertions)]
use windows::Win32::Graphics::Direct3D11::{D3D11_RLDO_DETAIL, ID3D11Debug};
use windows::{
    Win32::{
        Foundation::{HWND, RECT, S_OK},
        Graphics::{
            Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_RENDER_TARGET,
                D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA,
                D3D11_BLEND_INV_SRC1_ALPHA, D3D11_BLEND_INV_SRC1_COLOR, D3D11_BLEND_ONE,
                D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_SRC1_ALPHA,
                D3D11_BLEND_SRC1_COLOR, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_CLEAR_DEPTH,
                D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_ALWAYS, D3D11_COMPARISON_GREATER,
                D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_DEFAULT_STENCIL_READ_MASK,
                D3D11_DEFAULT_STENCIL_WRITE_MASK, D3D11_DEPTH_STENCIL_DESC,
                D3D11_DEPTH_STENCILOP_DESC, D3D11_DEPTH_WRITE_MASK, D3D11_DEPTH_WRITE_MASK_ALL,
                D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_FEATURE_D3D11_OPTIONS,
                D3D11_FEATURE_D3D11_OPTIONS1, D3D11_FEATURE_DATA_D3D11_OPTIONS,
                D3D11_FEATURE_DATA_D3D11_OPTIONS1, D3D11_FILL_SOLID,
                D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_MAP_WRITE_DISCARD,
                D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC,
                D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, D3D11_SAMPLER_DESC, D3D11_STENCIL_OP_KEEP,
                D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT,
                ID3D11BlendState, ID3D11Buffer, ID3D11DepthStencilState, ID3D11DepthStencilView,
                ID3D11Device, ID3D11DeviceContext, ID3D11DeviceContext1, ID3D11PixelShader,
                ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
                ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
                ID3DUserDefinedAnnotation,
            },
            DirectComposition::{
                DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                DCOMPOSITION_BORDER_MODE_HARD, DCompositionCreateDevice, IDCompositionDevice,
                IDCompositionTarget, IDCompositionVisual,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D16_UNORM, DXGI_FORMAT_D32_FLOAT,
                    DXGI_SAMPLE_DESC,
                },
                DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_NONE, DXGI_SCALING_STRETCH,
                DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1, IDXGIDevice, IDXGIDevice3,
                IDXGIFactory6, IDXGISwapChain1,
            },
        },
    },
    core::{HSTRING, IUnknown, Interface, Param},
};
use windows_numerics::Matrix3x2;

use crate::FontRenderingParams;
use crate::directx_atlas::{DirectXAtlas, GlyphUploads};
use crate::directx_devices::{DirectXDevices, is_software_adapter, max_texture_dimension};
use crate::directx_renderer::shader_resources::ShaderModule;
pub(crate) use crate::directx_renderer::shared_shaders::SharedShaders;

const RENDER_TARGET_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;

fn scene_depth_format(depth_scale: f32) -> DXGI_FORMAT {
    if can_use_depth16(depth_scale) {
        DXGI_FORMAT_D16_UNORM
    } else {
        DXGI_FORMAT_D32_FLOAT
    }
}

/// Keeps compiled effect shaders in a directory between runs, for all renderers of the process. Shaders that are
/// already compiled aren't added to it. The directory has to be in the user's local application data.
pub fn set_shader_cache_directory(directory: PathBuf) {
    effect_shaders::COMPILER.set_cache_directory(directory);
}

/// Where a renderer's frames go.
#[derive(Clone, Copy)]
enum RenderTargetKind {
    /// A swap chain presented to a window, through DirectComposition unless
    /// `disable_direct_composition` is set.
    Window {
        hwnd: HWND,
        disable_direct_composition: bool,
    },
    /// A texture that is read back or discarded, never presented.
    #[cfg(any(test, feature = "headless-renderer"))]
    Offscreen,
}

impl RenderTargetKind {
    fn uses_direct_composition(&self) -> bool {
        matches!(
            self,
            RenderTargetKind::Window {
                disable_direct_composition: false,
                ..
            }
        )
    }
}

/// Renders GPUI scenes into a window using Direct3D 11.
pub struct D3D11Renderer {
    target: RenderTargetKind,
    pub(super) atlas: Rc<DirectXAtlas>,
    resources: Option<DirectXResources>,
    window_buffers_released: bool,
    globals: DirectXGlobalElements,
    pipelines: DirectXRenderPipelines,
    direct_composition: Option<DirectComposition>,
    /// Whether [`FrameEdges`] covers what the window has gained since its last frame.
    repeats_edges: bool,
    /// Whether nothing behind the window shows through its last frame.
    is_opaque: bool,
    font_rendering_params: FontRenderingParams,
    invalidate_devices: Arc<AtomicBool>,

    width: u32,
    height: u32,

    /// Whether we want to skip drwaing due to device lost events.
    ///
    /// In that case we want to discard the first frame that we draw as we got reset in the middle of a frame
    /// meaning we lost all the allocated gpu textures and scene resources.
    skip_draws: bool,

    damage: FrameDamage,

    /// The parts of the target that the last frame drew into, or nothing if that may be all of it.
    redrawn: Vec<RECT>,

    path_scratch: PathScratch,
    instance_scratch: InstanceScratch,

    effects: effect::Effects,

    /// Whether the last frame was held back, because effects that its scene relies on can't be drawn yet.
    holds_frame: bool,

    /// What the swap chain last presented, unless the next frame has to be presented anyway.
    presented: Option<(WindowBackgroundAppearance, PaintedFrame)>,

    scene_batches: Vec<PrimitiveBatch>,
    scene_batches_retention: BufferRetention,
    effect_runs: Vec<bool>,
    effect_runs_retention: BufferRetention,

    #[cfg(test)]
    last_pass_stats: RenderPassStats,

    /// Declared last because dropping it flushes the context, which has to happen
    /// after the fields above release their resources.
    devices: Option<DirectXRendererDevices>,
}

/// Direct3D objects
pub(crate) struct DirectXRendererDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
    shaders: Arc<SharedShaders>,
    device_context1: Option<ID3D11DeviceContext1>,
    dxgi_device: Option<IDXGIDevice>,
    annotation: Option<ID3DUserDefinedAnnotation>,
    /// Whether the processor draws the frames, as on machines without a GPU.
    is_software: bool,
    clear_depth_rects: bool,
    cbuffer_offsetting: bool,
}

struct DirectXResources {
    // Direct3D rendering objects
    /// `None` for offscreen renderers, which draw into a plain texture.
    swap_chain: Option<IDXGISwapChain1>,
    /// Whether the swap chain has presented a frame of its size, which stays on the screen until the next one.
    shows_frame: bool,
    render_target: Option<ID3D11Texture2D>,
    render_target_view: Option<ID3D11RenderTargetView>,
    depth_stencil_texture: Option<ID3D11Texture2D>,
    depth_stencil_view: Option<ID3D11DepthStencilView>,
    depth_format: DXGI_FORMAT,

    // Cached viewport
    viewport: D3D11_VIEWPORT,
}

struct DirectXRenderPipelines {
    shadow_pipeline: PipelineState<Shadow>,
    quad_pipeline: PipelineState<Quad>,
    opaque_quad_pipeline: OpaqueQuadPipeline,
    path_tile_pipeline: PipelineState<PathTile>,
    path_curves: StructuredBuffer<PathCurve>,
    path_paints: StructuredBuffer<PathPaint>,
    underline_pipeline: PipelineState<Underline>,
    mono_sprites: PipelineState<MonochromeSprite>,
    subpixel_sprites: PipelineState<SubpixelSprite>,
    poly_sprites: PipelineState<PolychromeSprite>,
}

const BATCH_PARAM_SLOT_CONSTANTS: u32 = 16;
const INITIAL_BATCH_PARAM_SLOTS: usize = 16;
const MAX_BATCH_PARAM_SLOTS: usize = 256;

#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct BatchParamsSlot {
    start_index: u32,
    _padding: [u32; 63],
}

const _: () = {
    assert!(std::mem::align_of::<BatchParamsSlot>() <= 16);
    assert!(std::mem::size_of::<BatchParamsSlot>() == BATCH_PARAM_SLOT_CONSTANTS as usize * 16);
};

#[derive(Clone, Copy)]
struct BatchParamsLayout<'a> {
    compacted: bool,
    quad_count: usize,
    initial_painted: usize,
    uploaded_paths: Option<&'a [bool]>,
    damage_rects: &'a [DamageRect],
}

#[derive(Default)]
struct BatchParamsTable {
    buffer: Option<ID3D11Buffer>,
    capacity: usize,
    values: Vec<u32>,
    uploaded: Vec<u32>,
}

impl BatchParamsTable {
    fn upload(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
    ) -> Result<bool> {
        self.values.sort_unstable();
        self.values.dedup();
        if self.values.len() > MAX_BATCH_PARAM_SLOTS {
            self.values.truncate(MAX_BATCH_PARAM_SLOTS);
        }
        if self.values.is_empty() {
            return Ok(false);
        }
        let needed = self
            .values
            .len()
            .next_power_of_two()
            .clamp(INITIAL_BATCH_PARAM_SLOTS, MAX_BATCH_PARAM_SLOTS);
        let mut reallocated = false;
        if self.buffer.is_none() || self.capacity < needed {
            let byte_width = (needed * std::mem::size_of::<BatchParamsSlot>()) as u32;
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
            unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
            self.buffer = buffer;
            self.capacity = needed;
            reallocated = true;
        }
        if !reallocated && self.values == self.uploaded {
            return Ok(false);
        }
        let buffer = self
            .buffer
            .as_ref()
            .context("batch params table buffer missing")?;
        self.uploaded.clear();
        let mut dest = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `buffer` is a live dynamic constant buffer on `device_context`.
        unsafe {
            device_context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
        }
        let _unmap = defer(|| {
            // SAFETY: `Map` succeeded above and `buffer` stays alive while `_unmap` is live.
            unsafe { device_context.Unmap(buffer, 0) };
        });
        anyhow::ensure!(
            !dest.pData.is_null(),
            "dynamic batch params table map returned null data pointer"
        );
        // SAFETY: `dest.pData` points to at least `self.capacity >= self.values.len()` aligned
        // `BatchParamsSlot` entries, and `start_index` is the first `u32` of each slot.
        let slots = dest.pData.cast::<BatchParamsSlot>();
        for (index, &start_index) in self.values.iter().enumerate() {
            unsafe {
                std::ptr::addr_of_mut!((*slots.add(index)).start_index).write(start_index);
            }
        }
        drop(_unmap);
        self.uploaded.clone_from(&self.values);
        Ok(true)
    }

    fn slot_for(&self, first_instance: u32) -> Option<u32> {
        self.values
            .binary_search(&first_instance)
            .ok()
            .map(|index| index as u32)
    }

    fn release(&mut self) -> bool {
        let had =
            self.buffer.is_some() || self.values.capacity() > 0 || self.uploaded.capacity() > 0;
        self.buffer = None;
        self.capacity = 0;
        self.values = Vec::new();
        self.uploaded = Vec::new();
        had
    }
}

struct DirectXGlobalElements {
    rasterizer: ID3D11RasterizerState,
    global_params_buffer: Option<ID3D11Buffer>,
    last_global_params: Option<[u32; 12]>,
    batch_params_buffer: Option<ID3D11Buffer>,
    zero_batch_params_buffer: Option<ID3D11Buffer>,
    batch_params_table: BatchParamsTable,
    sampler: Option<ID3D11SamplerState>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum BoundPipeline {
    Shadow,
    Quad,
    PathTile,
    Underline,
    MonochromeSprite,
    SubpixelSprite,
    PolychromeSprite,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum BoundBatchBuffer {
    Zero,
    TableSlot(u32),
    Dynamic(u32),
}

#[cfg(test)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RenderPassStats {
    pub(crate) draw_calls: usize,
    pub(crate) viewport_sets: usize,
    pub(crate) pipeline_binds: usize,
    pub(crate) blend_binds: usize,
    pub(crate) depth_binds: usize,
    pub(crate) sprite_texture_binds: usize,
    pub(crate) batch_param_maps: usize,
    pub(crate) global_param_maps: usize,
    pub(crate) path_binds: usize,
}

struct RenderPassState {
    viewport_depth: (u32, u32),
    pipeline: Option<BoundPipeline>,
    blend: Option<BlendMode>,
    depth_write: Option<bool>,
    sprite_texture: Option<AtlasTextureId>,
    batch_buffer: Option<BoundBatchBuffer>,
    paths_bound: bool,
    #[cfg(test)]
    stats: RenderPassStats,
}

impl RenderPassState {
    fn new() -> Self {
        Self {
            viewport_depth: (0.0f32.to_bits(), 1.0f32.to_bits()),
            pipeline: None,
            blend: None,
            depth_write: None,
            sprite_texture: None,
            batch_buffer: Some(BoundBatchBuffer::Zero),
            paths_bound: false,
            #[cfg(test)]
            stats: RenderPassStats::default(),
        }
    }

    fn invalidate_pipeline(&mut self) {
        self.pipeline = None;
        self.blend = None;
        self.depth_write = None;
    }

    fn bind_batch_start(
        &mut self,
        devices: &DirectXRendererDevices,
        globals: &DirectXGlobalElements,
        first_instance: u32,
    ) -> Result<()> {
        let device_context = &devices.device_context;
        if first_instance == 0 {
            if self.batch_buffer != Some(BoundBatchBuffer::Zero) {
                // SAFETY: `device_context` and `zero_batch_params_buffer` belong to this device.
                unsafe {
                    device_context.VSSetConstantBuffers(
                        1,
                        Some(slice::from_ref(&globals.zero_batch_params_buffer)),
                    );
                }
                self.batch_buffer = Some(BoundBatchBuffer::Zero);
            }
            return Ok(());
        }
        if devices.cbuffer_offsetting
            && let Some(context1) = devices.device_context1.as_ref()
            && let Some(slot) = globals.batch_params_table.slot_for(first_instance)
        {
            if self.batch_buffer != Some(BoundBatchBuffer::TableSlot(slot)) {
                let first_constant = slot * BATCH_PARAM_SLOT_CONSTANTS;
                let num_constants = BATCH_PARAM_SLOT_CONSTANTS;
                // SAFETY: `context1` and `batch_params_table.buffer` belong to this device, and
                // `first_constant` is a multiple of 16 within the allocated slot capacity.
                unsafe {
                    context1.VSSetConstantBuffers1(
                        1,
                        1,
                        Some(&globals.batch_params_table.buffer),
                        Some(&first_constant),
                        Some(&num_constants),
                    );
                }
                self.batch_buffer = Some(BoundBatchBuffer::TableSlot(slot));
            }
            return Ok(());
        }
        if self.batch_buffer == Some(BoundBatchBuffer::Dynamic(first_instance)) {
            return Ok(());
        }
        let buffer = globals
            .batch_params_buffer
            .as_ref()
            .context("batch params buffer missing")?;
        update_batch_start(device_context, buffer, first_instance)?;
        if !matches!(self.batch_buffer, Some(BoundBatchBuffer::Dynamic(_))) {
            // SAFETY: `device_context` and `batch_params_buffer` belong to this device.
            unsafe {
                device_context
                    .VSSetConstantBuffers(1, Some(slice::from_ref(&globals.batch_params_buffer)));
            }
        }
        self.batch_buffer = Some(BoundBatchBuffer::Dynamic(first_instance));
        #[cfg(test)]
        {
            self.stats.batch_param_maps += 1;
        }
        Ok(())
    }

    fn set_viewport_depth(
        &mut self,
        device_context: &ID3D11DeviceContext,
        base_viewport: &D3D11_VIEWPORT,
        minimum_depth: f32,
        maximum_depth: f32,
    ) {
        let key = (minimum_depth.to_bits(), maximum_depth.to_bits());
        if self.viewport_depth == key {
            return;
        }
        // Equal endpoints collapse every shader depth to the same value.
        let viewport = D3D11_VIEWPORT {
            MinDepth: minimum_depth,
            MaxDepth: maximum_depth,
            ..*base_viewport
        };
        // SAFETY: `device_context` is live and `viewport` lives through the call.
        unsafe {
            device_context.RSSetViewports(Some(slice::from_ref(&viewport)));
        }
        self.viewport_depth = key;
        #[cfg(test)]
        {
            self.stats.viewport_sets += 1;
        }
    }

    fn unbind_sprite_texture(&mut self, device_context: &ID3D11DeviceContext) {
        if self.sprite_texture.take().is_some() {
            let unbound = [None];
            // SAFETY: `device_context` is live and `unbound` holds a single null SRV slot.
            unsafe {
                device_context.VSSetShaderResources(0, Some(&unbound));
                device_context.PSSetShaderResources(0, Some(&unbound));
            }
        }
    }
}

struct Annotation<'a>(&'a ID3DUserDefinedAnnotation);

impl<'a> Annotation<'a> {
    fn new(annotation: &'a ID3DUserDefinedAnnotation, label: HSTRING) -> Self {
        unsafe { annotation.BeginEvent(&label) };
        Self(annotation)
    }
}

impl Drop for Annotation<'_> {
    fn drop(&mut self) {
        unsafe { self.0.EndEvent() };
    }
}

struct DirectComposition {
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    comp_root: IDCompositionVisual,
    comp_visual: IDCompositionVisual,
    edges: FrameEdges,
}

/// Repeats a column and a row of the frame past its right and bottom edges.
///
/// The compositor shows a window's new size before the app has presented a frame of it. Without
/// this, the part that the window has gained would show what lies behind the window.
#[derive(Default)]
struct FrameEdges {
    /// A child of the composition's root, below the frame. It's here for as long as it can be in the
    /// tree, so an error can't leave behind visuals that nothing removes.
    strips: Option<EdgeStrips>,
    /// Whether the compositor doesn't know the latest change yet.
    needs_commit: bool,
}

/// How far inside a frame the strips may repeat it. Placing them takes a commit, which would slow
/// down every step of a drag if they followed each new size.
const MOST_INSIDE: u32 = 128;

struct EdgeStrips {
    group: IDCompositionVisual,
    /// The size of the newest frame.
    frame: [u32; 2],
    /// The strips repeat what lies just inside this size, which isn't always that of the frame.
    size: [u32; 2],
    /// Past the right edge, past the bottom edge, and in the corner between them.
    visuals: [IDCompositionVisual; 3],
}

impl DirectXRendererDevices {
    fn glyph_uploads(&self) -> GlyphUploads {
        if self.is_software {
            GlyphUploads::Direct
        } else {
            GlyphUploads::Batched
        }
    }

    pub(crate) fn new(
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context,
            shaders,
        } = directx_devices;
        let dxgi_device = if disable_direct_composition {
            None
        } else {
            Some(device.cast().context("Creating DXGI device")?)
        };
        let annotation = device_context.cast().ok();
        let device_context1 = device_context.cast().ok();
        // SAFETY: the adapter is a live COM object.
        let is_software =
            unsafe { adapter.GetDesc1() }.is_ok_and(|desc| is_software_adapter(&desc));
        let clear_depth_rects = device_context1.is_some() && supports_depth_clear_view(device);
        let cbuffer_offsetting = device_context1.is_some() && supports_cbuffer_offsetting(device);

        Ok(Self {
            adapter: adapter.clone(),
            dxgi_factory: dxgi_factory.clone(),
            device: device.clone(),
            device_context: device_context.clone(),
            shaders: shaders.clone(),
            device_context1,
            dxgi_device,
            annotation,
            is_software,
            clear_depth_rects,
            cbuffer_offsetting,
        })
    }

    /// How many buffers a window's swap chain has. Without a GPU the processor finishes a
    /// frame before presenting it, so a third buffer would only take memory.
    fn buffer_count(&self) -> usize {
        if self.is_software { 2 } else { 3 }
    }
}

fn supports_cbuffer_offsetting(device: &ID3D11Device) -> bool {
    let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
    // SAFETY: the feature selects OPTIONS, and the matching output buffer lives through the call.
    let result = unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    };
    result.is_ok() && options.ConstantBufferOffsetting.as_bool()
}

fn supports_depth_clear_view(device: &ID3D11Device) -> bool {
    let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS1::default();
    // SAFETY: the feature selects OPTIONS1, and the matching output buffer lives through the call.
    let result = unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS1,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    };
    result.is_ok() && options.ClearViewAlsoSupportsDepthOnlyFormats.as_bool()
}

/// A smaller interior isn't worth clearing. The quad pass draws it with the edges.
const MIN_CLEARED_INTERIOR: i64 = 1024;

/// The part of a quad that's one opaque color.
enum SolidFill {
    None,
    /// An edge is too close to the center of a pixel to tell which side it's on.
    Uncertain,
    Pixels(DamageRegion, Hsla),
}

fn solid_fill(quad: &Quad) -> SolidFill {
    let Some(color) = quad.background.as_solid().filter(|color| color.a >= 1.0) else {
        return SolidFill::None;
    };
    let clip = quad.bounds.intersect(&quad.content_mask.bounds);
    let edges = [clip.left(), clip.top(), clip.right(), clip.bottom()].map(|edge| edge.as_f32());
    let is_shaped =
        quad.corner_radii != Corners::default() || quad.border_widths != Edges::default();
    let [left, top, right, bottom] = if is_shaped {
        // The same interior as in `opaque_quad_position`, without the pixels on its edges.
        let radii = &quad.corner_radii;
        let radius = radii
            .top_left
            .max(radii.top_right)
            .max(radii.bottom_left)
            .max(radii.bottom_right)
            .as_f32();
        let reach = match quad.corner_curve {
            CornerCurve::Circular => radius,
            CornerCurve::Continuous => radius * 1.53,
        };
        let borders = &quad.border_widths;
        let mut inset_x = borders.left.max(borders.right).as_f32();
        let mut inset_y = borders.top.max(borders.bottom).as_f32();
        if quad.bounds.size.width >= quad.bounds.size.height {
            inset_x = inset_x.max(reach);
        } else {
            inset_y = inset_y.max(reach);
        }
        [
            edges[0]
                .max(quad.bounds.left().as_f32() + inset_x + 1.0)
                .ceil(),
            edges[1]
                .max(quad.bounds.top().as_f32() + inset_y + 1.0)
                .ceil(),
            edges[2]
                .min(quad.bounds.right().as_f32() - inset_x - 1.0)
                .floor(),
            edges[3]
                .min(quad.bounds.bottom().as_f32() - inset_y - 1.0)
                .floor(),
        ]
    } else {
        // Drawing a rectangle fills the pixels whose center is inside.
        let is_uncertain = |edge: &f32| (edge - edge.floor() - 0.5).abs() < 0.01;
        if edges.iter().any(is_uncertain) {
            return SolidFill::Uncertain;
        }
        edges.map(f32::round)
    };
    let region = DamageRegion {
        left: left as i32,
        top: top as i32,
        right: right as i32,
        bottom: bottom as i32,
    };
    if region.is_empty() || (is_shaped && region.area() < MIN_CLEARED_INTERIOR) {
        return SolidFill::None;
    }
    SolidFill::Pixels(region, color)
}

fn rect(region: DamageRegion) -> RECT {
    RECT {
        left: region.left,
        top: region.top,
        right: region.right,
        bottom: region.bottom,
    }
}

impl Drop for DirectXRendererDevices {
    /// Lets D3D11 destroy the renderer's resources. The context keeps whatever it
    /// has bound alive, and only destroys released objects at the next flush or
    /// present, which may never come if no other window draws.
    fn drop(&mut self) {
        // SAFETY: the immediate context is still alive and each renderer binds
        // its own pipeline state before drawing on this shared context.
        unsafe {
            self.device_context.ClearState();
            self.device_context.Flush();
        }
    }
}

impl D3D11Renderer {
    pub(crate) fn new(
        hwnd: HWND,
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
        font_rendering_params: FontRenderingParams,
        invalidate_devices: Arc<AtomicBool>,
    ) -> Result<Self> {
        if disable_direct_composition {
            log::info!("Direct Composition is disabled.");
        }
        Self::with_target(
            RenderTargetKind::Window {
                hwnd,
                disable_direct_composition,
            },
            directx_devices,
            font_rendering_params,
            invalidate_devices,
        )
    }

    /// Creates a renderer that draws into an offscreen texture instead of a window.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn new_offscreen(
        directx_devices: &DirectXDevices,
        font_rendering_params: FontRenderingParams,
    ) -> Result<Self> {
        Self::with_target(
            RenderTargetKind::Offscreen,
            directx_devices,
            font_rendering_params,
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn with_target(
        target: RenderTargetKind,
        directx_devices: &DirectXDevices,
        font_rendering_params: FontRenderingParams,
        invalidate_devices: Arc<AtomicBool>,
    ) -> Result<Self> {
        let devices =
            DirectXRendererDevices::new(directx_devices, !target.uses_direct_composition())
                .context("Creating DirectX devices")?;
        let atlas = Rc::new(DirectXAtlas::new(
            &devices.device,
            &devices.device_context,
            devices.glyph_uploads(),
        ));

        let resources =
            DirectXResources::new(&devices, 1, 1, target).context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectX global elements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device, &devices.shaders)
            .context("Creating DirectX render pipelines")?;
        let direct_composition = create_direct_composition(&devices, &resources, target)?;

        let waits_for_shaders = !matches!(target, RenderTargetKind::Window { .. });

        Ok(Self {
            target,
            atlas,
            effects: effect::Effects::new(
                &devices.device,
                devices.shaders.clone(),
                globals.sampler.clone(),
                waits_for_shaders,
            ),
            holds_frame: false,
            devices: Some(devices),
            resources: Some(resources),
            window_buffers_released: false,
            globals,
            pipelines,
            direct_composition,
            repeats_edges: false,
            is_opaque: false,
            font_rendering_params,
            invalidate_devices,
            width: 1,
            height: 1,
            skip_draws: false,
            damage: FrameDamage::default(),
            redrawn: Vec::new(),
            path_scratch: PathScratch::default(),
            instance_scratch: InstanceScratch::default(),
            presented: None,
            scene_batches: Vec::new(),
            scene_batches_retention: BufferRetention::default(),
            effect_runs: Vec::new(),
            effect_runs_retention: BufferRetention::default(),
            #[cfg(test)]
            last_pass_stats: RenderPassStats::default(),
        })
    }

    /// Returns the atlas used to store sprites for this renderer.
    pub fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    #[cfg(feature = "bench-support")]
    pub(crate) fn device_context(&self) -> &ID3D11DeviceContext {
        &self
            .devices
            .as_ref()
            .expect("offscreen renderers keep their devices")
            .device_context
    }

    /// Submits recorded commands to the GPU without waiting for them.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn flush(&self) {
        if let Some(devices) = &self.devices {
            unsafe { devices.device_context.Flush() };
        }
    }

    /// Fails if the device was removed, which offscreen renderers don't recover from.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn check_device(&self) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        unsafe { devices.device.GetDeviceRemovedReason() }
            .context("DirectX device was lost during headless rendering")
    }

    #[cfg(test)]
    pub(crate) fn render_target(&self) -> Option<ID3D11Texture2D> {
        self.resources.as_ref()?.render_target.clone()
    }

    /// Draw each pass in isolation. For a scene of shaped quads the second pass
    /// alone paints every pixel, giving us a reference without early depth rejection.
    #[cfg(test)]
    pub(crate) fn isolated_quad_passes(
        &mut self,
        scene: &Scene,
    ) -> Result<(gpui::BgraImage, gpui::BgraImage)> {
        let count = scene.quads.len();
        let scale = quad_depth_scale(count);
        let raw = WindowBackgroundAppearance::Opaque;
        self.pre_draw(&[0.0; 4], scale, None)?;
        self.instance_scratch.deactivate();
        self.upload_scene_buffers(scene, &[])?;
        let mut opaque_pass = RenderPassState::new();
        self.draw_opaque_quads(&mut opaque_pass, &scene.quads, 0..scene.quads.len(), true)?;
        let opaque = self.read_render_target(raw)?;
        self.pre_draw(&[0.0; 4], scale, None)?;
        let mut pass = RenderPassState::new();
        self.draw_range(
            &mut pass,
            BoundPipeline::Quad,
            &self.pipelines.quad_pipeline,
            None,
            (0.0, 1.0),
            0,
            count,
        )?;
        Ok((opaque, self.read_render_target(raw)?))
    }

    /// Renders the quads of `scene` with solid ones cleared, and with all of them drawn.
    #[cfg(test)]
    pub(crate) fn cleared_and_drawn_quads(
        &mut self,
        scene: &Scene,
    ) -> Result<(gpui::BgraImage, gpui::BgraImage)> {
        let count = scene.quads.len();
        let scale = quad_depth_scale(count);
        let raw = WindowBackgroundAppearance::Opaque;
        self.pre_draw(&[0.0; 4], scale, None)?;
        self.instance_scratch.deactivate();
        self.upload_scene_buffers(scene, &[])?;
        let mut pass = RenderPassState::new();
        self.clear_opaque_quads(&mut pass, &scene.quads, 0..count, scale, None)?;
        self.draw_range(
            &mut pass,
            BoundPipeline::Quad,
            &self.pipelines.quad_pipeline,
            None,
            (0.0, 1.0),
            0,
            count,
        )?;
        let cleared = self.read_render_target(raw)?;
        self.pre_draw(&[0.0; 4], scale, None)?;
        let mut pass = RenderPassState::new();
        self.draw_opaque_quads(&mut pass, &scene.quads, 0..scene.quads.len(), true)?;
        self.draw_range(
            &mut pass,
            BoundPipeline::Quad,
            &self.pipelines.quad_pipeline,
            None,
            (0.0, 1.0),
            0,
            count,
        )?;
        Ok((cleared, self.read_render_target(raw)?))
    }

    #[cfg(test)]
    pub(crate) fn is_software(&self) -> bool {
        self.devices
            .as_ref()
            .is_some_and(|devices| devices.is_software)
    }

    pub(crate) fn supports_sparse_damage(&self) -> bool {
        self.devices
            .as_ref()
            .is_some_and(|devices| devices.clear_depth_rects)
    }

    fn pre_draw(
        &mut self,
        clear_color: &[f32; 4],
        depth_scale: f32,
        damage: Option<&Damage>,
    ) -> Result<bool> {
        let resources = self.resources.as_ref().context("resources missing")?;
        let devices = self.devices.as_ref().context("devices missing")?;
        let device_context = &devices.device_context;
        // Clearing part of a target takes Direct3D 11.1.
        let partial = devices.device_context1.as_ref().zip(damage);
        let clear_depth_rects = self.supports_sparse_damage();
        let regions = damage
            .filter(|_| clear_depth_rects)
            .and_then(Damage::sparse_regions)
            .filter(|regions| regions.len() <= MAX_DAMAGE_REGIONS);
        let scissor = match partial {
            Some((_, damage)) => rect(damage.bounds),
            None => RECT {
                left: 0,
                top: 0,
                right: self.width as i32,
                bottom: self.height as i32,
            },
        };
        let FontRenderingParams {
            gamma_ratios,
            grayscale_enhanced_contrast,
            subpixel_enhanced_contrast,
            is_bgr,
        } = self.font_rendering_params;
        let global_params = GlobalParams {
            gamma_ratios,
            viewport_size: [resources.viewport.Width, resources.viewport.Height],
            grayscale_enhanced_contrast,
            subpixel_enhanced_contrast,
            is_bgr: is_bgr as u32,
            depth_scale,
            sparse_damage: regions.is_some() as u32,
            _pad: 0,
        };
        let global_params_key = global_params.bits_key();
        let mapped_globals = if self.globals.last_global_params != Some(global_params_key) {
            self.globals.last_global_params = None;
            update_buffer(
                device_context,
                self.globals
                    .global_params_buffer
                    .as_ref()
                    .context("global params buffer missing")?,
                &[global_params],
            )?;
            self.globals.last_global_params = Some(global_params_key);
            true
        } else {
            false
        };
        let render_target_view = resources
            .render_target_view
            .as_ref()
            .context("missing render target view")?;
        let depth_view = resources
            .depth_stencil_view
            .as_ref()
            .context("missing depth stencil view")?;
        // SAFETY: both views belong to this device. The clipped rectangle slices and
        // constant buffer references live through their respective D3D calls.
        unsafe {
            if let Some((context, damage)) = partial {
                let bounds = slice::from_ref(&scissor);
                // All pipelines test GREATER with depths in [0, 1]. A depth of 1 rejects
                // every fragment in the gaps, so one submission covers all regions.
                let depth = if regions.is_some() { 1.0 } else { 0.0 };
                // WARP clears small rectangles faster than the whole buffer. On hardware, use
                // ClearView for both steps of the sparse mask. A full depth clear followed by
                // rectangular clears can leave the gaps writable on Intel UHD.
                let clear_bounds = if devices.is_software {
                    let area = i64::from(self.width) * i64::from(self.height);
                    clear_depth_rects && damage.bounds.area() <= area / 2
                } else {
                    regions.is_some()
                };
                if clear_bounds {
                    context.ClearView(depth_view, &[depth; 4], Some(bounds));
                } else {
                    device_context.ClearDepthStencilView(depth_view, D3D11_CLEAR_DEPTH.0, depth, 0);
                }
                let mut rects = [RECT::default(); MAX_DAMAGE_REGIONS];
                let rects = if let Some(regions) = regions {
                    for (target, region) in rects.iter_mut().zip(regions) {
                        *target = rect(*region);
                    }
                    let rects = &rects[..regions.len()];
                    context.ClearView(depth_view, &[0.0; 4], Some(rects));
                    rects
                } else {
                    bounds
                };
                context.ClearView(render_target_view, clear_color, Some(rects));
            } else {
                device_context.ClearRenderTargetView(render_target_view, clear_color);
                device_context.ClearDepthStencilView(depth_view, D3D11_CLEAR_DEPTH.0, 0.0, 0);
            }
        }
        self.bind_frame(&scissor)?;
        Ok(mapped_globals)
    }

    /// Binds the render target and everything else that the passes of a frame share.
    fn bind_frame(&self, scissor: &RECT) -> Result<()> {
        let resources = self.resources.as_ref().context("resources missing")?;
        let devices = self.devices.as_ref().context("devices missing")?;
        let device_context = &devices.device_context;
        // SAFETY: everything belongs to this device and outlives the calls.
        unsafe {
            device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
            device_context.RSSetState(&self.globals.rasterizer);
            device_context.RSSetScissorRects(Some(slice::from_ref(scissor)));
            device_context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
            device_context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            device_context.PSSetSamplers(0, Some(slice::from_ref(&self.globals.sampler)));
            device_context
                .VSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
            device_context.VSSetConstantBuffers(
                1,
                Some(slice::from_ref(&self.globals.zero_batch_params_buffer)),
            );
            device_context
                .PSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
        }
        Ok(())
    }

    /// Restores only the main-pass D3D11 bindings that backdrop effects actually modified.
    fn rebind_frame_after_effects(
        &self,
        scissor: &RECT,
        dirty: effect::EffectDirtyState,
        pass: &mut RenderPassState,
    ) -> Result<()> {
        let resources = self.resources.as_ref().context("resources missing")?;
        let devices = self.devices.as_ref().context("devices missing")?;
        let device_context = &devices.device_context;
        // SAFETY: everything belongs to this device and outlives the calls.
        unsafe {
            device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
            if dirty.scissor_changed {
                device_context.RSSetScissorRects(Some(slice::from_ref(scissor)));
            }
            match dirty.viewport {
                effect::ViewportAfterEffects::Unchanged => {}
                effect::ViewportAfterEffects::FrameDefault => {
                    pass.viewport_depth = (0.0f32.to_bits(), 1.0f32.to_bits());
                }
                effect::ViewportAfterEffects::NeedsRestore => {
                    device_context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
                    pass.viewport_depth = (0.0f32.to_bits(), 1.0f32.to_bits());
                }
            }
            if dirty.vs_cbv0_dirty {
                device_context.VSSetConstantBuffers(
                    0,
                    Some(slice::from_ref(&self.globals.global_params_buffer)),
                );
            }
            if dirty.vs_cbv1_dirty {
                device_context.VSSetConstantBuffers(
                    1,
                    Some(slice::from_ref(&self.globals.zero_batch_params_buffer)),
                );
                pass.batch_buffer = Some(BoundBatchBuffer::Zero);
            }
            if dirty.ps_cbv0_dirty {
                device_context.PSSetConstantBuffers(
                    0,
                    Some(slice::from_ref(&self.globals.global_params_buffer)),
                );
            }
        }
        if dirty.draw_ran {
            pass.pipeline = None;
            pass.blend = None;
            pass.depth_write = None;
        }
        pass.sprite_texture = None;
        if dirty.path_srvs_dirty {
            pass.paths_bound = false;
        }
        Ok(())
    }

    fn use_depth_format(&mut self, depth_format: DXGI_FORMAT) -> Result<()> {
        let resources = self.resources.as_mut().context("resources missing")?;
        if resources.depth_stencil_view.is_some() && resources.depth_format == depth_format {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let (texture, view) = create_depth_stencil_texture_and_view(
            &devices.device,
            self.width,
            self.height,
            depth_format,
        )?;
        resources.depth_stencil_texture = Some(texture);
        resources.depth_stencil_view = view;
        resources.depth_format = depth_format;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn depth_format(&self) -> Option<DXGI_FORMAT> {
        let resources = self.resources.as_ref()?;
        resources
            .depth_stencil_view
            .is_some()
            .then_some(resources.depth_format)
    }

    fn discard_depth_buffer(&self) -> Option<()> {
        let context1 = self.devices.as_ref()?.device_context1.as_ref()?;
        let depth_stencil_view = self.resources.as_ref()?.depth_stencil_view.as_ref()?;
        unsafe { context1.DiscardView(depth_stencil_view) };
        Some(())
    }

    #[inline]
    /// Presents the back buffer. Returns whether DXGI reported nothing that would hide it.
    fn present(&mut self) -> Result<bool> {
        let resources = self.resources.as_mut().context("resources missing")?;
        let swap_chain = resources
            .swap_chain
            .as_ref()
            .context("offscreen renderers have no swap chain to present")?;
        gpui::note_frame_presented("Direct3D 11", &"flip sequential, sync interval 0");
        let _stage = gpui::enter_frame_stage(gpui::FrameStage::Present);
        // The compositor only has to look at these. The rest of the buffer is what the window already shows.
        // DXGI requires the first present after creation or resize to cover the whole buffer, and
        // `pDirtyRects` must be null when `DirtyRectsCount` is zero.
        let parameters = if self.redrawn.is_empty() || !resources.shows_frame {
            DXGI_PRESENT_PARAMETERS::default()
        } else {
            DXGI_PRESENT_PARAMETERS {
                DirtyRectsCount: self.redrawn.len() as u32,
                pDirtyRects: self.redrawn.as_mut_ptr(),
                ..Default::default()
            }
        };
        // SAFETY: the rectangles lie within the buffer and outlive the call.
        let result = unsafe { swap_chain.Present1(0, DXGI_PRESENT(0), &parameters) };
        if let Err(error) = result.ok().context("Presenting swap chain failed") {
            self.damage.reset();
            return Err(error);
        }
        resources.shows_frame = true;
        self.update_edges().log_err();
        // Other success codes, such as `DXGI_STATUS_OCCLUDED`, may mean nobody sees the frame
        // and DXGI may not have rotated the swap chain.
        if result != S_OK {
            self.damage.reset();
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn handle_device_lost(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        self.handle_device_lost_impl(directx_devices)
            .context("D3D11Renderer handling device lost")
    }

    fn handle_device_lost_impl(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        let target = self.target;

        #[cfg(debug_assertions)]
        let old_device = self.devices.as_ref().map(|devices| devices.device.clone());
        #[cfg(debug_assertions)]
        if let Some(device) = &old_device {
            report_live_objects(device)
                .context("Failed to report live objects after device lost")
                .log_err();
        }

        self.skip_draws = true;
        self.effects.release();
        self.resources.take();
        self.direct_composition.take();
        self.devices.take();

        #[cfg(debug_assertions)]
        if let Some(device) = old_device {
            report_live_objects(&device)
                .context("Failed to report live objects after device lost")
                .log_err();
        }

        let devices =
            DirectXRendererDevices::new(directx_devices, !target.uses_direct_composition())
                .context("Recreating DirectX devices")?;
        let max_dimension = max_texture_dimension(&devices.device);
        self.width = self.width.min(max_dimension);
        self.height = self.height.min(max_dimension);
        let resources = if self.window_buffers_released {
            None
        } else {
            Some(
                DirectXResources::new(&devices, self.width, self.height, target)
                    .context("Creating DirectX resources")?,
            )
        };
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectXGlobalElements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device, &devices.shaders)
            .context("Creating DirectXRenderPipelines")?;

        let direct_composition = if let Some(resources) = &resources {
            create_direct_composition(&devices, resources, target)?
        } else {
            None
        };

        self.atlas.handle_device_lost(
            &devices.device,
            &devices.device_context,
            devices.glyph_uploads(),
        );

        if let Some(resources) = &resources {
            // SAFETY: The immediate context and both views use the recovered device.
            unsafe {
                devices.device_context.OMSetRenderTargets(
                    Some(slice::from_ref(&resources.render_target_view)),
                    resources.depth_stencil_view.as_ref(),
                );
            }
        }
        self.effects.recreate(
            &devices.device,
            devices.shaders.clone(),
            globals.sampler.clone(),
        );
        self.devices = Some(devices);
        self.resources = resources;
        self.globals = globals;
        self.pipelines = pipelines;
        self.direct_composition = direct_composition;
        self.damage.reset();
        self.presented = None;
        Ok(())
    }

    /// Renders and presents a scene unless drawing is paused after device recovery.
    pub fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        self.holds_frame = false;
        if self.skip_draws || self.resources.is_none() {
            // skip drawing this frame, we just recovered from a device lost event
            // and so likely do not have the textures anymore that are required for drawing
            return Ok(());
        }
        let mut painted = self
            .presented
            .take()
            .map(|(_, painted)| painted)
            .unwrap_or_default();
        self.render(scene, clear_color(background_appearance))?;
        if self.holds_frame {
            return Ok(());
        }
        // The frame shows the tiles as they are now. Without a GPU, `render` already took these.
        self.atlas.take_changes();
        self.is_opaque = background_appearance == WindowBackgroundAppearance::Opaque;
        if self.present()?
            && !self.effects.incomplete()
            && painted.record_with_damage(scene, &self.damage)
        {
            self.presented = Some((background_appearance, painted));
        }
        Ok(())
    }

    /// Whether the last scene wasn't presented, because it relies on backdrop effects whose shaders aren't ready. The
    /// app has to draw another one, for which [`Self::supports_backdrop_effects`] is false.
    pub fn holds_frame(&self) -> bool {
        self.holds_frame && self.effects.refused()
    }

    /// Whether the last scene wasn't presented, because shaders for a part of a group of backdrop effects aren't
    /// ready. The window shows its last frame until the app draws the scene again.
    pub fn defers_frame(&self) -> bool {
        self.holds_frame && !self.effects.refused()
    }

    /// Whether the next scene's backdrop effects will be drawn. This can change with every frame: it is false while
    /// shaders are being compiled that the last scene can't do without, and if they can't be.
    pub fn supports_backdrop_effects(&self) -> bool {
        self.effects.supported()
    }

    /// Compiles a shader on another thread before an effect needs it.
    pub fn prepare_effect_shader(&self, shader: EffectShader, entry_points: EffectEntryPoints) {
        self.effects.prepare_shader(&shader, entry_points);
    }

    /// Whether `effect` can be drawn now, and what has to run on another thread until it can.
    pub fn prepare_backdrop_effect(
        &self,
        effect: &BackdropEffect,
    ) -> (EffectState, Option<EffectBuild>) {
        self.effects.state(effect)
    }

    /// Calls `callback` on another thread when shaders are ready that a frame lacked. The app has to draw again then.
    pub fn on_effects_ready(&mut self, callback: Arc<dyn Fn() + Send + Sync>) {
        self.effects.on_ready(callback);
    }

    /// Whether the window already shows `scene`, so that presenting it would change nothing.
    pub fn shows(&self, scene: &Scene, background_appearance: WindowBackgroundAppearance) -> bool {
        !self.skip_draws
            && !self.window_buffers_released
            && self.resources.is_some()
            && !self.atlas.has_changes()
            && self
                .presented
                .as_ref()
                .is_some_and(|(appearance, painted)| {
                    *appearance == background_appearance && painted.matches(scene)
                })
    }

    /// Makes the next frame be presented even if its scene is the same.
    pub fn forget_presented_frame(&mut self) {
        self.presented = None;
    }

    /// Draws `scene` over `clear_color` into the render target, without presenting.
    /// Shared by [`draw`](Self::draw) (which then presents) and
    /// [`render_to_image`](Self::render_to_image) (which reads the target back
    /// instead), so the two cannot drift.
    ///
    /// Windows only redraw what their next swap-chain buffer doesn't show yet, and pass those
    /// regions to `Present1` so the compositor skips unchanged areas. Offscreen frames are
    /// drawn from scratch, so that each of them can be measured.
    pub(crate) fn render(&mut self, scene: &Scene, clear_color: [f32; 4]) -> Result<()> {
        self.redrawn.clear();
        let buffer_count = self
            .devices
            .as_ref()
            .map(DirectXRendererDevices::buffer_count);
        let result = match (self.target, buffer_count) {
            (RenderTargetKind::Window { .. }, Some(buffer_count)) => {
                self.render_changes(scene, clear_color, buffer_count)
            }
            (RenderTargetKind::Window { .. }, None) => self.render_region(scene, clear_color, None),
            #[cfg(any(test, feature = "headless-renderer"))]
            (RenderTargetKind::Offscreen, _) => self.render_region(scene, clear_color, None),
        };
        if result.is_ok() && !self.holds_frame {
            self.atlas.finish_frame();
        }
        result
    }

    /// Redraws what changed since the render target was last drawn, `buffer_count` frames ago.
    pub(crate) fn render_changes(
        &mut self,
        scene: &Scene,
        clear_color: [f32; 4],
        buffer_count: usize,
    ) -> Result<()> {
        let mut batches = mem::take(&mut self.scene_batches);
        let (damage, has_batches) = self.damage.advance_with_effects_into(
            scene,
            &self.atlas.take_changes(),
            FrameTarget {
                width: self.width,
                height: self.height,
                clear_color,
            },
            buffer_count,
            &mut self.effects.pool,
            Some(&mut batches),
        );
        if damage.bounds.is_empty() {
            shrink_retained_vec(&mut batches, &mut self.scene_batches_retention);
            self.scene_batches = batches;
            return Ok(());
        }
        self.scene_batches = batches;
        let result =
            self.render_region_with_batches(scene, clear_color, Some(&damage), has_batches);
        if result.is_err() || self.holds_frame || self.effects.incomplete() {
            // The target doesn't show the scene that the next one is compared with.
            self.damage.reset();
        }
        result
    }

    /// Clear the damaged regions of the render target, or all of it, to `clear_color` and encode
    /// every primitive batch of `scene` into it.
    pub(crate) fn render_region(
        &mut self,
        scene: &Scene,
        clear_color: [f32; 4],
        damage: Option<&Damage>,
    ) -> Result<()> {
        self.render_region_with_batches(scene, clear_color, damage, false)
    }

    fn render_region_with_batches(
        &mut self,
        scene: &Scene,
        clear_color: [f32; 4],
        damage: Option<&Damage>,
        precomputed_batches: bool,
    ) -> Result<()> {
        let whole_target = DamageRegion {
            left: 0,
            top: 0,
            right: self.width as i32,
            bottom: self.height as i32,
        };
        let devices = self.devices.as_ref().context("devices missing")?;
        let (device, context) = (devices.device.clone(), devices.device_context.clone());
        let effect_context1 = devices
            .cbuffer_offsetting
            .then(|| devices.device_context1.clone())
            .flatten();
        // Clearing part of a target takes Direct3D 11.1.
        let damage = damage.filter(|_| devices.device_context1.is_some());
        let resources = self.resources.as_ref().context("resources missing")?;
        let render_target = resources
            .render_target
            .clone()
            .context("render target missing")?;
        let render_target_view = resources.render_target_view.clone();
        let size = [self.width, self.height];
        let covered = damage
            .filter(|_| !scene.customs.is_empty())
            .map(|damage| damage.over_effects(scene, size, self.supports_sparse_damage()));
        let sparse_supported = self.supports_sparse_damage();
        let damage = covered.as_ref().or(damage).filter(|damage| {
            damage.bounds != whole_target || (sparse_supported && damage.sparse_regions().is_some())
        });
        let regions = match damage {
            Some(damage) => damage
                .sparse_regions()
                .filter(|_| self.supports_sparse_damage())
                .unwrap_or(slice::from_ref(&damage.bounds)),
            None => slice::from_ref(&whole_target),
        };
        let bounds = damage.map_or(whole_target, |damage| damage.bounds);
        let frame = effect::Frame {
            texture: &render_target,
            view: &render_target_view,
            shows_last: resources.shows_frame,
            size,
            regions,
        };
        let mut effect_runs = mem::take(&mut self.effect_runs);
        let begin_result = self.effects.begin_frame(
            &device,
            &context,
            effect_context1.is_some(),
            scene,
            &frame,
            &mut effect_runs,
        );
        let holds_frame = match begin_result {
            Ok(holds_frame) => holds_frame,
            Err(error) => {
                shrink_retained_vec(&mut effect_runs, &mut self.effect_runs_retention);
                self.effect_runs = effect_runs;
                if precomputed_batches {
                    shrink_retained_vec(&mut self.scene_batches, &mut self.scene_batches_retention);
                }
                return Err(error);
            }
        };
        self.holds_frame = holds_frame;
        if holds_frame {
            shrink_retained_vec(&mut effect_runs, &mut self.effect_runs_retention);
            self.effect_runs = effect_runs;
            if precomputed_batches {
                shrink_retained_vec(&mut self.scene_batches, &mut self.scene_batches_retention);
            }
            return Ok(());
        }
        let mut damage_rect_storage = [DamageRect::from_scissor((0, 0, 0, 0)); MAX_DAMAGE_REGIONS];
        let damage_rects: &[DamageRect] = if damage.is_some() {
            for (dst, &region) in damage_rect_storage.iter_mut().zip(regions) {
                *dst = DamageRect::from_device_bounds(Bounds::from(region));
            }
            &damage_rect_storage[..regions.len()]
        } else {
            &[]
        };
        if damage_rects.is_empty() {
            self.instance_scratch.deactivate();
        } else {
            self.instance_scratch
                .prepare(scene, damage_rects, PartialQuads::Compacted);
        }
        let compacted = self.instance_scratch.active;
        let quad_count = self.instance_scratch.slices(scene).quads.len();

        let runs_effect = |index: usize| effect_runs.get(index).is_some_and(|runs| *runs);
        // Only the opaque quads below an effect are drawn before it, so that it doesn't see one that belongs above.
        // These are the ends of those ranges.
        let mut effect_quads = scene
            .customs
            .iter()
            .enumerate()
            .filter(|(index, _)| runs_effect(*index))
            .map(|(_, custom)| {
                scene
                    .quads
                    .partition_point(|quad| quad.order <= custom.order)
            });
        let mut painted = effect_quads.next().map_or(quad_count, |original| {
            self.instance_scratch.compact_quad_range(0..original).end
        });

        let depth_scale = quad_depth_scale(quad_count);
        let mut batches = mem::take(&mut self.scene_batches);
        if !precomputed_batches {
            batches.clear();
            batches.extend(scene.batches());
        }
        let frame_result = (|| -> Result<()> {
            self.use_depth_format(scene_depth_format(depth_scale))?;
            let mapped_globals = self.pre_draw(&clear_color, depth_scale, damage)?;
            let (uploaded_paths, has_uploaded_paths) =
                self.upload_scene_buffers(scene, damage_rects)?;

            let annotation = self
                .devices
                .as_ref()
                .and_then(|devices| devices.annotation.clone())
                .filter(|annotation| unsafe { annotation.GetStatus().as_bool() });

            let mut pass = RenderPassState::new();
            #[cfg(test)]
            if mapped_globals {
                pass.stats.global_param_maps += 1;
            }
            #[cfg(not(test))]
            let _ = mapped_globals;
            if self.prepare_batch_params_table(
                scene,
                &batches,
                BatchParamsLayout {
                    compacted,
                    quad_count,
                    initial_painted: painted,
                    uploaded_paths: uploaded_paths.as_deref(),
                    damage_rects,
                },
                &runs_effect,
            )? {
                #[cfg(test)]
                {
                    pass.stats.batch_param_maps += 1;
                }
            }
            if quad_count > 0 {
                let _annotation = annotation.as_ref().map(|annotation| {
                    Annotation::new(
                        annotation,
                        HSTRING::from(format!("opaque quads ({quad_count})")),
                    )
                });
                let quads = self.instance_scratch.slices(scene).quads;
                self.paint_opaque_quads(&mut pass, quads, 0..painted, depth_scale, damage)?;
            }

            let mut quad_cursor: u32 = 0;
            let mut path_tile_cursor = 0;
            let mut effect_pass = effect::EffectPassState::with_frame_defaults();
            let batch_result = (|| -> Result<()> {
                for batch in &batches {
                    let _annotation = annotation.as_ref().map(|annotation| {
                        Annotation::new(annotation, HSTRING::from(batch.label()))
                    });

                    // Quad shaders assign each quad its own depth.
                    // In every other batch type, the depth is fixed to the position of the quad cursor.
                    let batch_depth = || {
                        let depth = quad_depth(quad_cursor, depth_scale);
                        (depth, depth)
                    };

                    match batch {
                        PrimitiveBatch::Shadows(range) => {
                            let range = self
                                .instance_scratch
                                .shadows
                                .range_if(compacted, range.clone());
                            self.draw_range(
                                &mut pass,
                                BoundPipeline::Shadow,
                                &self.pipelines.shadow_pipeline,
                                None,
                                batch_depth(),
                                range.start,
                                range.len(),
                            )
                        }
                        PrimitiveBatch::Quads(range) => {
                            let range = self.instance_scratch.compact_quad_range(range.clone());
                            quad_cursor += range.len() as u32;
                            self.draw_range(
                                &mut pass,
                                BoundPipeline::Quad,
                                &self.pipelines.quad_pipeline,
                                None,
                                (0.0, 1.0),
                                range.start,
                                range.len(),
                            )
                        }
                        PrimitiveBatch::Paths(range) => {
                            if has_uploaded_paths && !pass.paths_bound {
                                self.bind_paths(true)?;
                                pass.paths_bound = true;
                                #[cfg(test)]
                                {
                                    pass.stats.path_binds += 1;
                                }
                            }
                            let depth_range = batch_depth();
                            let mut result = Ok(());
                            if let Some(uploaded) = uploaded_paths.as_deref() {
                                let count: usize = scene.paths[range.clone()]
                                    .iter()
                                    .enumerate()
                                    .filter(|(offset, _)| uploaded[range.start + offset])
                                    .map(|(_, path)| path.tile_count())
                                    .sum();
                                if count > 0 {
                                    result = self.draw_range(
                                        &mut pass,
                                        BoundPipeline::PathTile,
                                        &self.pipelines.path_tile_pipeline,
                                        None,
                                        depth_range,
                                        path_tile_cursor,
                                        count,
                                    );
                                    path_tile_cursor += count;
                                }
                            } else {
                                let single_damage =
                                    (damage_rects.len() == 1).then(|| damage_rects[0]);
                                path_tile_cursor = for_each_visible_path_tile_run(
                                    &scene.paths[range.clone()],
                                    path_tile_cursor,
                                    single_damage,
                                    None,
                                    |tiles| {
                                        if result.is_ok() {
                                            result = self.draw_range(
                                                &mut pass,
                                                BoundPipeline::PathTile,
                                                &self.pipelines.path_tile_pipeline,
                                                None,
                                                depth_range,
                                                tiles.start,
                                                tiles.len(),
                                            );
                                        }
                                    },
                                );
                            }
                            result
                        }
                        PrimitiveBatch::Underlines(range) => {
                            let range = self
                                .instance_scratch
                                .underlines
                                .range_if(compacted, range.clone());
                            self.draw_range(
                                &mut pass,
                                BoundPipeline::Underline,
                                &self.pipelines.underline_pipeline,
                                None,
                                batch_depth(),
                                range.start,
                                range.len(),
                            )
                        }
                        PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                            let range = self
                                .instance_scratch
                                .monochrome_sprites
                                .range_if(compacted, range.clone());
                            self.draw_range(
                                &mut pass,
                                BoundPipeline::MonochromeSprite,
                                &self.pipelines.mono_sprites,
                                Some(*texture_id),
                                batch_depth(),
                                range.start,
                                range.len(),
                            )
                        }
                        PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                            let range = self
                                .instance_scratch
                                .subpixel_sprites
                                .range_if(compacted, range.clone());
                            self.draw_range(
                                &mut pass,
                                BoundPipeline::SubpixelSprite,
                                &self.pipelines.subpixel_sprites,
                                Some(*texture_id),
                                batch_depth(),
                                range.start,
                                range.len(),
                            )
                        }
                        PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                            let range = self
                                .instance_scratch
                                .polychrome_sprites
                                .range_if(compacted, range.clone());
                            self.draw_range(
                                &mut pass,
                                BoundPipeline::PolychromeSprite,
                                &self.pipelines.poly_sprites,
                                Some(*texture_id),
                                batch_depth(),
                                range.start,
                                range.len(),
                            )
                        }
                        // Custom passes other than effects have no D3D11 renderer yet.
                        PrimitiveBatch::Customs(range) => {
                            let mut frame_is_bound = true;
                            let gpu = effect::GpuContext {
                                device: &device,
                                context: &context,
                                context1: effect_context1.as_ref(),
                            };
                            for index in range.clone().filter(|index| runs_effect(*index)) {
                                if let Some(placed) = scene.customs[index].effect() {
                                    if frame_is_bound {
                                        pass.unbind_sprite_texture(&context);
                                    }
                                    self.effects.run(
                                        gpu,
                                        &frame,
                                        placed,
                                        Some(index),
                                        &mut effect_pass,
                                    );
                                    frame_is_bound = false;
                                }
                                let start = painted;
                                painted = effect_quads.next().map_or(quad_count, |original| {
                                    self.instance_scratch.compact_quad_range(0..original).end
                                });
                                if start < painted {
                                    let dirty = self.effects.pause_pass(
                                        &context,
                                        &mut effect_pass,
                                        frame.size,
                                        bounds,
                                    );
                                    self.rebind_frame_after_effects(
                                        &rect(bounds),
                                        dirty,
                                        &mut pass,
                                    )?;
                                    frame_is_bound = true;
                                    let quads = self.instance_scratch.slices(scene).quads;
                                    self.paint_opaque_quads(
                                        &mut pass,
                                        quads,
                                        start..painted,
                                        depth_scale,
                                        damage,
                                    )?;
                                }
                            }
                            if !frame_is_bound {
                                let dirty = self.effects.pause_pass(
                                    &context,
                                    &mut effect_pass,
                                    frame.size,
                                    bounds,
                                );
                                self.rebind_frame_after_effects(&rect(bounds), dirty, &mut pass)?;
                            }
                            Ok(())
                        }
                        PrimitiveBatch::Surfaces(range) => {
                            self.draw_surfaces(&scene.surfaces[range.clone()])
                        }
                        // Native views are only composited on macOS.
                        PrimitiveBatch::NativeViews(_) => Ok(()),
                    }
                    .with_context(|| format!("scene too large: {}", scene.summary()))?;
                }
                Ok(())
            })();
            pass.unbind_sprite_texture(&context);
            #[cfg(test)]
            {
                self.last_pass_stats = pass.stats;
            }
            batch_result
        })();
        shrink_retained_vec(&mut batches, &mut self.scene_batches_retention);
        self.scene_batches = batches;
        shrink_retained_vec(&mut effect_runs, &mut self.effect_runs_retention);
        self.effect_runs = effect_runs;
        frame_result?;
        self.instance_scratch.finish_frame();
        self.discard_depth_buffer();
        if damage.is_some() && (regions.len() > 1 || bounds != whole_target) {
            self.redrawn.extend(regions.iter().copied().map(rect));
        }
        Ok(())
    }

    /// Render `scene` to an offscreen CPU image **without presenting** so
    /// the window need never be shown or visible (the macOS headless path
    /// goes through MetalRenderer; this is the Windows analogue). Draws into
    /// the existing render target, copies it into a `D3D11_USAGE_STAGING`
    /// texture, and reads back its BGRA pixels.
    #[cfg(feature = "test-support")]
    pub fn render_to_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<gpui::BgraImage> {
        // A pending device-lost recovery (`skip_draws`) leaves the atlas holding
        // tile references from the previous device; drawing before the forced
        // re-render rebuilds them panics in `DirectXAtlasTextures::texture`.
        anyhow::ensure!(
            !self.skip_draws,
            "render_to_image unavailable while recovering from a lost device"
        );
        // An image is taken once, so it can't lack what comes a moment later.
        let waited = std::mem::replace(&mut self.effects.waits_for_shaders, true);
        let result = self.render(scene, clear_color(background_appearance));
        self.effects.waits_for_shaders = waited;
        result?;
        // Without a present, the next frame draws into this buffer again.
        self.damage.reset();
        self.presented = None;
        self.read_render_target(background_appearance)
    }

    /// Copies the render target into a CPU-readable texture and returns it as BGRA.
    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn read_render_target(
        &self,
        background: WindowBackgroundAppearance,
    ) -> Result<gpui::BgraImage> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let device = &devices.device;
        let context = &devices.device_context;
        let resources = self.resources.as_ref().context("resources missing")?;
        let render_target = resources
            .render_target
            .as_ref()
            .context("render target missing")?;

        let (width, height, pixels) = Self::read_texture(device, context, render_target)?;
        let opaque = background == WindowBackgroundAppearance::Opaque;
        gpui::bgra_image_from_readback(width, height, pixels, opaque)
    }

    #[cfg(any(test, feature = "headless-renderer"))]
    pub(crate) fn read_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        render_target: &ID3D11Texture2D,
    ) -> Result<(u32, u32, Vec<u8>)> {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { render_target.GetDesc(&mut desc) };
        let width = desc.Width;
        let height = desc.Height;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
        let staging = staging.context("creating staging texture")?;
        unsafe { context.CopyResource(&staging, render_target) };

        let pixel_bytes = match desc.Format {
            DXGI_FORMAT_R8_UNORM => 1,
            DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM => 4,
            format => anyhow::bail!("unsupported readback format {format:?}"),
        };
        let row_bytes = usize::try_from(width)
            .ok()
            .and_then(|width| width.checked_mul(pixel_bytes))
            .context("render target row size overflows usize")?;
        let height_usize =
            usize::try_from(height).context("render target height overflows usize")?;
        let total_bytes = row_bytes
            .checked_mul(height_usize)
            .context("render target buffer size overflows usize")?;

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let _unmap = defer(|| {
            // SAFETY: `Map` succeeded above and `staging` lives until `_unmap` drops.
            unsafe { context.Unmap(&staging, 0) };
        });
        anyhow::ensure!(
            !mapped.pData.is_null(),
            "staging texture map returned null data pointer"
        );
        let row_pitch = mapped.RowPitch as usize;
        anyhow::ensure!(
            row_pitch >= row_bytes,
            "staging texture row pitch {row_pitch} is smaller than row width {row_bytes}"
        );
        let mut pixels = vec![0u8; total_bytes];
        // SAFETY: `Map` succeeded, `mapped.pData` is non-null, `row_pitch >= row_bytes`,
        // `pixels` holds `row_bytes * height_usize` bytes, and `pixels` cannot overlap `pData`.
        unsafe {
            let src = mapped.pData as *const u8;
            for row in 0..height_usize {
                let s = src.add(row * row_pitch);
                let d = pixels.as_mut_ptr().add(row * row_bytes);
                std::ptr::copy_nonoverlapping(s, d, row_bytes);
            }
        }
        drop(_unmap);
        Ok((width, height, pixels))
    }

    /// Draws the opaque ones of `quads[range]` ahead of everything else in the range.
    fn paint_opaque_quads(
        &self,
        pass: &mut RenderPassState,
        quads: &[Quad],
        range: Range<usize>,
        depth_scale: f32,
        damage: Option<&Damage>,
    ) -> Result<()> {
        if self
            .devices
            .as_ref()
            .is_some_and(|devices| devices.is_software && devices.clear_depth_rects)
        {
            self.clear_opaque_quads(pass, quads, range, depth_scale, damage)
        } else {
            self.draw_opaque_quads(pass, quads, range, true)
        }
    }

    /// Has the same result as [`draw_opaque_quads`](Self::draw_opaque_quads), but clears the
    /// color and depth of solid quads instead of drawing them, which is much cheaper on WARP.
    fn clear_opaque_quads(
        &self,
        pass: &mut RenderPassState,
        quads: &[Quad],
        range: Range<usize>,
        depth_scale: f32,
        damage: Option<&Damage>,
    ) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        let context = devices
            .device_context1
            .as_ref()
            .context("clearing rectangles takes Direct3D 11.1")?;
        let render_target_view = resources
            .render_target_view
            .as_ref()
            .context("missing render target view")?;
        let depth_view = resources
            .depth_stencil_view
            .as_ref()
            .context("missing depth stencil view")?;
        let whole_target = DamageRegion {
            left: 0,
            top: 0,
            right: self.width as i32,
            bottom: self.height as i32,
        };
        let regions = match damage {
            Some(damage) => damage
                .sparse_regions()
                .unwrap_or(slice::from_ref(&damage.bounds)),
            None => slice::from_ref(&whole_target),
        };

        let mut draw_solid = false;
        for (quad_id, quad) in range.clone().zip(&quads[range.clone()]) {
            let (region, color) = match solid_fill(quad) {
                SolidFill::None => continue,
                SolidFill::Uncertain => {
                    draw_solid = true;
                    continue;
                }
                SolidFill::Pixels(region, color) => (region, color),
            };
            let mut rects = [RECT::default(); MAX_DAMAGE_REGIONS];
            let mut count = 0;
            let mut overflowed = false;
            for damaged in regions {
                let cleared = region.intersect(*damaged);
                if !cleared.is_empty() {
                    if count == rects.len() {
                        overflowed = true;
                        break;
                    }
                    rects[count] = rect(cleared);
                    count += 1;
                }
            }
            if overflowed {
                draw_solid = true;
                continue;
            }
            if count == 0 {
                continue;
            }
            let rects = &rects[..count];
            let color = Rgba::from(color);
            let depth = quad_depth(quad_id as u32, depth_scale);
            // SAFETY: both views belong to the context's device, and the colors and rectangles
            // outlive the calls.
            unsafe {
                context.ClearView(
                    render_target_view,
                    &[color.r, color.g, color.b, 1.0],
                    Some(rects),
                );
                context.ClearView(depth_view, &[depth; 4], Some(rects));
            }
        }
        // The depth test skips the pixels that were cleared.
        self.draw_opaque_quads(pass, quads, range, draw_solid)
    }

    fn prepare_batch_params_table(
        &mut self,
        scene: &Scene,
        batches: &[PrimitiveBatch],
        layout: BatchParamsLayout<'_>,
        runs_effect: &impl Fn(usize) -> bool,
    ) -> Result<bool> {
        let BatchParamsLayout {
            compacted,
            quad_count,
            initial_painted,
            uploaded_paths,
            damage_rects,
        } = layout;
        let devices = self.devices.as_ref().context("devices missing")?;
        let values = &mut self.globals.batch_params_table.values;
        values.clear();
        if !devices.cbuffer_offsetting {
            return Ok(false);
        }

        let mut push_start = |start: usize| {
            if start > 0
                && let Ok(start) = u32::try_from(start)
            {
                values.push(start);
            }
        };

        if initial_painted > 1 {
            push_start(initial_painted - 1);
        }
        let mut painted = initial_painted;
        for (index, custom) in scene.customs.iter().enumerate() {
            if !runs_effect(index) {
                continue;
            }
            let original = scene
                .quads
                .partition_point(|quad| quad.order <= custom.order);
            let next_painted = self.instance_scratch.compact_quad_range(0..original).end;
            if next_painted > painted && next_painted > 1 {
                push_start(next_painted - 1);
            }
            painted = next_painted;
        }
        if quad_count > painted && quad_count > 1 {
            push_start(quad_count - 1);
        }

        let mut path_tile_cursor = 0usize;
        for batch in batches {
            match batch {
                PrimitiveBatch::Shadows(range) => {
                    let range = self
                        .instance_scratch
                        .shadows
                        .range_if(compacted, range.clone());
                    if !range.is_empty() {
                        push_start(range.start);
                    }
                }
                PrimitiveBatch::Quads(range) => {
                    let range = self.instance_scratch.compact_quad_range(range.clone());
                    if !range.is_empty() {
                        push_start(range.start);
                    }
                }
                PrimitiveBatch::Paths(range) => {
                    if let Some(uploaded) = uploaded_paths {
                        let count: usize = scene.paths[range.clone()]
                            .iter()
                            .enumerate()
                            .filter(|(offset, _)| uploaded[range.start + offset])
                            .map(|(_, path)| path.tile_count())
                            .sum();
                        if count > 0 {
                            push_start(path_tile_cursor);
                            path_tile_cursor += count;
                        }
                    } else {
                        let single_damage = (damage_rects.len() == 1).then(|| damage_rects[0]);
                        path_tile_cursor = for_each_visible_path_tile_run(
                            &scene.paths[range.clone()],
                            path_tile_cursor,
                            single_damage,
                            None,
                            |tiles| {
                                if !tiles.is_empty() {
                                    push_start(tiles.start);
                                }
                            },
                        );
                    }
                }
                PrimitiveBatch::Underlines(range) => {
                    let range = self
                        .instance_scratch
                        .underlines
                        .range_if(compacted, range.clone());
                    if !range.is_empty() {
                        push_start(range.start);
                    }
                }
                PrimitiveBatch::MonochromeSprites { range, .. } => {
                    let range = self
                        .instance_scratch
                        .monochrome_sprites
                        .range_if(compacted, range.clone());
                    if !range.is_empty() {
                        push_start(range.start);
                    }
                }
                PrimitiveBatch::SubpixelSprites { range, .. } => {
                    let range = self
                        .instance_scratch
                        .subpixel_sprites
                        .range_if(compacted, range.clone());
                    if !range.is_empty() {
                        push_start(range.start);
                    }
                }
                PrimitiveBatch::PolychromeSprites { range, .. } => {
                    let range = self
                        .instance_scratch
                        .polychrome_sprites
                        .range_if(compacted, range.clone());
                    if !range.is_empty() {
                        push_start(range.start);
                    }
                }
                PrimitiveBatch::Customs(_)
                | PrimitiveBatch::Surfaces(_)
                | PrimitiveBatch::NativeViews(_) => {}
            }
        }

        self.globals
            .batch_params_table
            .upload(&devices.device, &devices.device_context)
    }

    fn draw_opaque_quads(
        &self,
        pass: &mut RenderPassState,
        quads: &[Quad],
        range: Range<usize>,
        draw_solid: bool,
    ) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.opaque_quad_pipeline.draw(
            devices,
            &self.globals,
            pass,
            &self.pipelines.quad_pipeline,
            quads,
            range,
            draw_solid,
        )
    }

    /// Releases transient GPU and CPU buffers while keeping the swap chain configured and
    /// displaying its last presented frame.
    pub fn release_idle_buffers(&mut self) -> Result<()> {
        if self.window_buffers_released || self.skip_draws || self.resources.is_none() {
            return Ok(());
        }
        let mut released = self.effects.release_idle();
        released |= self.atlas.release_staging_buffers();
        released |= self.globals.batch_params_table.release();
        let had_depth = self
            .resources
            .as_ref()
            .is_some_and(|resources| resources.depth_stencil_view.is_some());
        if let Some(devices) = &self.devices {
            let shrunk_buffers = self.pipelines.shrink_buffers(&devices.device)?;
            let needs_flush = had_depth || shrunk_buffers || released;
            if needs_flush {
                let unbound = [None, None, None];
                // SAFETY: The immediate context is alive. Unbind render targets/depth and
                // replaced instance SRV slots so released buffers flush immediately while idle.
                unsafe {
                    devices.device_context.OMSetRenderTargets(None, None);
                    devices
                        .device_context
                        .VSSetConstantBuffers(1, Some(&[None]));
                    devices
                        .device_context
                        .VSSetShaderResources(1, Some(&unbound));
                    devices
                        .device_context
                        .PSSetShaderResources(1, Some(&unbound));
                }
            }
            if let Some(resources) = self.resources.as_mut() {
                resources.depth_stencil_view = None;
                resources.depth_stencil_texture = None;
            }
            if needs_flush {
                // SAFETY: The context and device remain alive after releasing idle buffers.
                unsafe { devices.device_context.Flush() };
                trim_dxgi_device(&devices.device);
            }
        }
        self.path_scratch.release();
        self.instance_scratch.release();
        self.scene_batches = Vec::new();
        self.scene_batches_retention.reset();
        self.effect_runs = Vec::new();
        self.effect_runs_retention.reset();
        self.redrawn = Vec::new();
        Ok(())
    }

    /// Returns the swap chain, depth buffer, and transient effect textures of a minimized window
    /// to the GPU while keeping compiled effect shaders cached.
    pub fn release_window_buffers(&mut self) -> Result<()> {
        if self.window_buffers_released || !matches!(self.target, RenderTargetKind::Window { .. }) {
            return Ok(());
        }
        if let Some(composition) = &mut self.direct_composition {
            composition.clear_swap_chain()?;
        }
        self.effects.release_transient();
        self.atlas.release_staging_buffers();
        self.globals.batch_params_table.release();
        if let Some(devices) = &self.devices {
            self.pipelines.shrink_buffers(&devices.device).log_err();
            let unbound = [None, None, None];
            // SAFETY: The immediate context is alive. Unbind the views and SRV slots
            // so replaced buffers and render targets flush immediately even when no window presents.
            unsafe {
                devices.device_context.OMSetRenderTargets(None, None);
                devices
                    .device_context
                    .VSSetConstantBuffers(1, Some(&[None]));
                devices
                    .device_context
                    .VSSetShaderResources(1, Some(&unbound));
                devices
                    .device_context
                    .PSSetShaderResources(1, Some(&unbound));
            }
            self.resources.take();
            // SAFETY: The context remains alive after releasing the window buffers.
            unsafe { devices.device_context.Flush() };
            trim_dxgi_device(&devices.device);
        } else {
            self.resources.take();
        }
        self.path_scratch.release();
        self.instance_scratch.release();
        self.scene_batches = Vec::new();
        self.scene_batches_retention.reset();
        self.effect_runs = Vec::new();
        self.effect_runs_retention.reset();
        self.redrawn = Vec::new();
        self.damage.reset();
        self.presented = None;
        self.window_buffers_released = true;
        Ok(())
    }

    /// Sets whether a column and a row of the frame are repeated past its right and bottom edges, so
    /// that a window that grows faster than it is drawn doesn't show what lies behind it.
    pub fn set_repeats_edges(&mut self, repeats_edges: bool) {
        // If the window has no frame of its size yet, presenting that updates the edges.
        if mem::replace(&mut self.repeats_edges, repeats_edges) != repeats_edges && !self.is_blank()
        {
            self.update_edges().log_err();
        }
    }

    fn update_edges(&mut self) -> Result<()> {
        let Some(composition) = &mut self.direct_composition else {
            return Ok(());
        };
        let resources = self.resources.as_ref();
        match resources.and_then(|resources| resources.swap_chain.as_ref()) {
            // Through a frame that isn't opaque, the edges below it would show as a second layer.
            Some(swap_chain) if self.repeats_edges && self.is_opaque => {
                composition.repeat_edges(swap_chain, [self.width, self.height])
            }
            _ => composition.remove_edges(),
        }
    }

    /// Recreates the buffers if a minimized window gave them back.
    pub fn restore_window_buffers(&mut self, new_size: Size<DevicePixels>) {
        if self.window_buffers_released {
            self.resize(new_size);
        }
    }

    /// Whether this window renderer currently holds its swap chain and render target buffers.
    pub fn holds_window_buffers(&self) -> bool {
        !self.window_buffers_released && self.resources.is_some()
    }

    /// Whether no frame was presented to the current buffers yet, so that the window shows nothing.
    pub fn is_blank(&self) -> bool {
        self.resources
            .as_ref()
            .is_some_and(|resources| !resources.shows_frame)
    }

    /// Resizes the render target, requesting device recovery if the resize fails.
    pub fn resize(&mut self, new_size: Size<DevicePixels>) {
        if let Err(error) = self.try_resize(new_size) {
            log::error!("Failed to resize renderer, invalidating devices: {error}");
            // The vsync thread must recreate the devices because the window lost its render target.
            self.invalidate_devices.store(true, Ordering::Release);
        }
    }

    pub(crate) fn try_resize(&mut self, new_size: Size<DevicePixels>) -> Result<()> {
        // A window can span more pixels than fit in a texture. Recovery wouldn't help then.
        let max_dimension = self.atlas.max_texture_dimension().0.max(1);
        let width = new_size.width.0.clamp(1, max_dimension) as u32;
        let height = new_size.height.0.clamp(1, max_dimension) as u32;
        if self.width == width
            && self.height == height
            && !self.window_buffers_released
            && self.resources.is_some()
        {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.damage.reset();
        self.presented = None;

        // Clear the render target before resizing.
        // If recreation fails, device recovery should allocate the restored size, so the buffers
        // don't count as released any more.
        let recreate_window_buffers =
            std::mem::take(&mut self.window_buffers_released) || self.resources.is_none();
        let devices = self.devices.as_ref().context("devices missing")?;
        if recreate_window_buffers {
            let resources = DirectXResources::new(devices, width, height, self.target)?;
            if let Some(composition) = &self.direct_composition {
                let swap_chain = resources
                    .swap_chain
                    .as_ref()
                    .context("Window swap chain missing")?;
                composition.set_swap_chain(swap_chain)?;
            } else {
                self.direct_composition =
                    create_direct_composition(devices, &resources, self.target)?;
            }
            // SAFETY: The views and immediate context belong to the same device.
            unsafe {
                devices.device_context.OMSetRenderTargets(
                    Some(slice::from_ref(&resources.render_target_view)),
                    resources.depth_stencil_view.as_ref(),
                );
            }
            self.resources = Some(resources);
            return Ok(());
        }
        unsafe { devices.device_context.OMSetRenderTargets(None, None) };
        let mut resources = self.resources.take().context("resources missing")?;
        resources.render_target.take();
        resources.render_target_view.take();
        resources.shows_frame = false;

        // Resizing the swap chain requires a call to the underlying DXGI adapter, which can return the device removed error.
        // The app might have moved to a monitor that's attached to a different graphics device.
        // When a graphics device is removed or reset, the desktop resolution often changes, resulting in a window size change.
        // Leave `self.resources` empty on error so no caller can observe half-destroyed views.
        let resize_result = (|| -> Result<()> {
            if let Some(swap_chain) = &resources.swap_chain {
                unsafe {
                    swap_chain
                        .ResizeBuffers(
                            devices.buffer_count() as u32,
                            width,
                            height,
                            RENDER_TARGET_FORMAT,
                            DXGI_SWAP_CHAIN_FLAG(0),
                        )
                        .context("Failed to resize swap chain")?;
                }
            }
            resources.recreate_resources(devices, width, height)
        })();
        if let Err(error) = resize_result {
            self.skip_draws = true;
            return Err(error);
        }

        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
        }
        self.resources = Some(resources);

        Ok(())
    }

    fn upload_scene_buffers(
        &mut self,
        scene: &Scene,
        damage_rects: &[DamageRect],
    ) -> Result<(Option<Vec<bool>>, bool)> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let slices = self.instance_scratch.slices(scene);
        let mut shrunk = false;

        shrunk |= self.pipelines.shadow_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            slices.shadows,
        )?;

        shrunk |= self.pipelines.quad_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            slices.quads,
        )?;

        let uploaded_paths = self.path_scratch.prepare(&scene.paths, damage_rects);
        let has_uploaded_paths = !self.path_scratch.tiles.is_empty();
        shrunk |= self.pipelines.path_tile_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            &self.path_scratch.tiles,
        )?;
        shrunk |= self.pipelines.path_curves.write(
            &devices.device,
            &devices.device_context,
            &self.path_scratch.curves,
        )?;
        shrunk |= self.pipelines.path_paints.write(
            &devices.device,
            &devices.device_context,
            &self.path_scratch.paints,
        )?;
        self.path_scratch.finish_frame();

        shrunk |= self.pipelines.underline_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            slices.underlines,
        )?;

        shrunk |= self.pipelines.mono_sprites.update_buffer(
            &devices.device,
            &devices.device_context,
            slices.monochrome_sprites,
        )?;

        shrunk |= self.pipelines.subpixel_sprites.update_buffer(
            &devices.device,
            &devices.device_context,
            slices.subpixel_sprites,
        )?;

        shrunk |= self.pipelines.poly_sprites.update_buffer(
            &devices.device,
            &devices.device_context,
            slices.polychrome_sprites,
        )?;

        if shrunk {
            // Release any replaced buffers still bound to shader resource slots on the
            // immediate context. Active passes rebind slot 1 before drawing, and slots
            // 2..=3 are rebound below whenever this frame draws paths.
            let unbound = [None, None, None];
            // SAFETY: the immediate context is live and `unbound` holds three null SRV slots.
            unsafe {
                devices
                    .device_context
                    .VSSetShaderResources(1, Some(&unbound));
                devices
                    .device_context
                    .PSSetShaderResources(1, Some(&unbound));
            }
        }

        Ok((uploaded_paths, has_uploaded_paths))
    }

    fn bind_paths(&self, has_paths: bool) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        if has_paths {
            let buffers = [
                self.pipelines.path_curves.view.clone(),
                self.pipelines.path_paints.view.clone(),
            ];
            // SAFETY: the immediate context is live and both SRVs belong to this device.
            unsafe {
                devices
                    .device_context
                    .VSSetShaderResources(2, Some(&buffers));
                devices
                    .device_context
                    .PSSetShaderResources(2, Some(&buffers));
            }
        }

        Ok(())
    }

    fn draw_range<T>(
        &self,
        pass: &mut RenderPassState,
        pipeline_kind: BoundPipeline,
        pipeline: &PipelineState<T>,
        texture_id: Option<AtlasTextureId>,
        viewport_depth: (f32, f32),
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        let device_context = &devices.device_context;
        if let Some(id) = texture_id
            && pass.sprite_texture != Some(id)
        {
            let Some(view) = self.atlas.get_texture_view(id) else {
                return Ok(());
            };
            // SAFETY: `device_context` and `view` belong to the same device and live through the call.
            unsafe {
                device_context.VSSetShaderResources(0, Some(&view));
                device_context.PSSetShaderResources(0, Some(&view));
            }
            pass.sprite_texture = Some(id);
            #[cfg(test)]
            {
                pass.stats.sprite_texture_binds += 1;
            }
        }
        pass.set_viewport_depth(
            device_context,
            &resources.viewport,
            viewport_depth.0,
            viewport_depth.1,
        );
        pipeline.draw_range(
            devices,
            &self.globals,
            pass,
            pipeline_kind,
            start as u32,
            len as u32,
        )
    }

    fn draw_surfaces(&mut self, surfaces: &[PaintSurface]) -> Result<()> {
        if surfaces.is_empty() {
            return Ok(());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn pipeline_buffer_capacities(&self) -> [usize; 9] {
        [
            self.pipelines.shadow_pipeline.instances.capacity,
            self.pipelines.quad_pipeline.instances.capacity,
            self.pipelines.path_tile_pipeline.instances.capacity,
            self.pipelines.path_curves.capacity,
            self.pipelines.path_paints.capacity,
            self.pipelines.underline_pipeline.instances.capacity,
            self.pipelines.mono_sprites.instances.capacity,
            self.pipelines.subpixel_sprites.instances.capacity,
            self.pipelines.poly_sprites.instances.capacity,
        ]
    }

    #[cfg(test)]
    pub(crate) fn grow_quad_buffer_for_test(&mut self, len: usize) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines
            .quad_pipeline
            .instances
            .prepare_capacity(&devices.device, len)?;
        Ok(())
    }

    /// Returns the specifications of the GPU used by this renderer.
    pub fn gpu_specs(&self) -> Result<GpuSpecs> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let desc = unsafe { devices.adapter.GetDesc1() }?;
        let device_name = String::from_utf16_lossy(&desc.Description)
            .trim_matches(char::from(0))
            .to_string();
        let driver_name = match desc.VendorId {
            0x10DE => "NVIDIA Corporation".to_string(),
            0x1002 => "AMD Corporation".to_string(),
            0x8086 => "Intel Corporation".to_string(),
            id => format!("Unknown Vendor (ID: {:#X})", id),
        };
        let driver_version = unsafe { devices.adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
            .map(|version| {
                format!(
                    "{}.{}.{}.{}",
                    version >> 48,
                    (version >> 32) & 0xFFFF,
                    (version >> 16) & 0xFFFF,
                    version & 0xFFFF
                )
            })
            .context("Failed to get gpu driver info")
            .log_err()
            .unwrap_or("Unknown Driver".to_string());
        Ok(GpuSpecs {
            is_software_emulated: devices.is_software,
            device_name,
            driver_name,
            driver_info: driver_version,
        })
    }

    /// Resumes drawing after the scene has been rebuilt with the recovered device.
    /// Drawing stays paused if the recovery failed.
    pub fn mark_drawable(&mut self) {
        self.skip_draws = self.resources.is_none();
    }
}

impl DirectXResources {
    fn new(
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
        target: RenderTargetKind,
    ) -> Result<Self> {
        let swap_chain = match target {
            RenderTargetKind::Window {
                hwnd,
                disable_direct_composition: true,
            } => Some(create_swap_chain(
                &devices.dxgi_factory,
                &devices.device,
                hwnd,
                width,
                height,
                devices.buffer_count(),
            )?),
            RenderTargetKind::Window {
                disable_direct_composition: false,
                ..
            } => Some(create_swap_chain_for_composition(
                &devices.dxgi_factory,
                &devices.device,
                width,
                height,
                devices.buffer_count(),
            )?),
            #[cfg(any(test, feature = "headless-renderer"))]
            RenderTargetKind::Offscreen => None,
        };

        let depth_format = DXGI_FORMAT_D16_UNORM;
        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(devices, swap_chain.as_ref(), width, height, depth_format)?;

        Ok(Self {
            swap_chain,
            shows_frame: false,
            render_target: Some(render_target),
            render_target_view,
            depth_stencil_texture: Some(depth_stencil_texture),
            depth_stencil_view,
            depth_format,
            viewport,
        })
    }

    #[inline]
    fn recreate_resources(
        &mut self,
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(
            devices,
            self.swap_chain.as_ref(),
            width,
            height,
            self.depth_format,
        )?;
        self.render_target = Some(render_target);
        self.render_target_view = render_target_view;
        self.depth_stencil_texture = Some(depth_stencil_texture);
        self.depth_stencil_view = depth_stencil_view;
        self.viewport = viewport;
        Ok(())
    }
}

impl DirectXRenderPipelines {
    fn new(device: &ID3D11Device, shaders: &SharedShaders) -> Result<Self> {
        let alpha_blend = create_blend_state(device, BlendMode::Alpha)?;
        let depth_read = create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ZERO)?;
        let shadow_pipeline = PipelineState::new(
            device,
            shaders,
            "shadow_pipeline",
            ShaderModule::Shadow,
            4,
            BlendMode::Alpha,
            alpha_blend.clone(),
            depth_read.clone(),
        )?;
        let quad_pipeline = PipelineState::new(
            device,
            shaders,
            "quad_pipeline",
            ShaderModule::Quad,
            64,
            BlendMode::Alpha,
            alpha_blend.clone(),
            depth_read.clone(),
        )?;
        let path_tile_pipeline = PipelineState::new(
            device,
            shaders,
            "path_tile_pipeline",
            ShaderModule::PathTile,
            64,
            BlendMode::Alpha,
            alpha_blend.clone(),
            depth_read.clone(),
        )?;
        let path_curves = StructuredBuffer::new(device, "path_curves", 256)?;
        let path_paints = StructuredBuffer::new(device, "path_paints", 64)?;
        let underline_pipeline = PipelineState::new(
            device,
            shaders,
            "underline_pipeline",
            ShaderModule::Underline,
            4,
            BlendMode::Alpha,
            alpha_blend.clone(),
            depth_read.clone(),
        )?;
        let mono_sprites = PipelineState::new(
            device,
            shaders,
            "monochrome_sprite_pipeline",
            ShaderModule::MonochromeSprite,
            512,
            BlendMode::Alpha,
            alpha_blend.clone(),
            depth_read.clone(),
        )?;
        let subpixel_sprites = PipelineState::new(
            device,
            shaders,
            "subpixel_sprite_pipeline",
            ShaderModule::SubpixelSprite,
            512,
            BlendMode::Subpixel,
            create_blend_state(device, BlendMode::Subpixel)?,
            depth_read.clone(),
        )?;
        let poly_sprites = PipelineState::new(
            device,
            shaders,
            "polychrome_sprite_pipeline",
            ShaderModule::PolychromeSprite,
            16,
            BlendMode::Alpha,
            alpha_blend,
            depth_read,
        )?;
        let opaque_quad_pipeline = OpaqueQuadPipeline::new(device, shaders)?;

        Ok(Self {
            shadow_pipeline,
            quad_pipeline,
            opaque_quad_pipeline,
            path_tile_pipeline,
            path_curves,
            path_paints,
            underline_pipeline,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
        })
    }

    fn shrink_buffers(&mut self, device: &ID3D11Device) -> Result<bool> {
        let mut shrunk = false;
        shrunk |= self.shadow_pipeline.instances.shrink_to_initial(device)?;
        shrunk |= self.quad_pipeline.instances.shrink_to_initial(device)?;
        shrunk |= self
            .path_tile_pipeline
            .instances
            .shrink_to_initial(device)?;
        shrunk |= self.path_curves.shrink_to_initial(device)?;
        shrunk |= self.path_paints.shrink_to_initial(device)?;
        shrunk |= self
            .underline_pipeline
            .instances
            .shrink_to_initial(device)?;
        shrunk |= self.mono_sprites.instances.shrink_to_initial(device)?;
        shrunk |= self.subpixel_sprites.instances.shrink_to_initial(device)?;
        shrunk |= self.poly_sprites.instances.shrink_to_initial(device)?;
        Ok(shrunk)
    }
}

impl DirectComposition {
    fn clear_swap_chain(&mut self) -> Result<()> {
        // They would keep the swap chain alive.
        self.remove_edges()?;
        // SAFETY: Both COM objects are live. Null content detaches the swap chain.
        unsafe {
            self.comp_visual.SetContent(None::<&IUnknown>)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }

    fn new(dxgi_device: &IDXGIDevice, hwnd: HWND) -> Result<Self> {
        let comp_device = get_comp_device(dxgi_device)?;
        let comp_target = unsafe { comp_device.CreateTargetForHwnd(hwnd, false) }?;
        let comp_root = unsafe { comp_device.CreateVisual() }?;
        let comp_visual = unsafe { comp_device.CreateVisual() }?;
        // SAFETY: both visuals belong to this device.
        unsafe { comp_root.AddVisual(&comp_visual, false, None::<&IDCompositionVisual>) }?;

        Ok(Self {
            comp_device,
            comp_target,
            comp_root,
            comp_visual,
            edges: FrameEdges::default(),
        })
    }

    fn set_swap_chain(&self, swap_chain: &IDXGISwapChain1) -> Result<()> {
        unsafe {
            self.comp_visual.SetContent(swap_chain)?;
            self.comp_target.SetRoot(&self.comp_root)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }

    /// Covers what the window gains past the frame of `size` that `swap_chain` has presented.
    fn repeat_edges(&mut self, swap_chain: &IDXGISwapChain1, size: [u32; 2]) -> Result<()> {
        if self.edges.strips.is_none() {
            let strips = EdgeStrips::new(&self.comp_device, swap_chain, size)?;
            self.edges
                .attach(strips, &self.comp_root, &self.comp_visual)?;
        }
        self.edges.follow(size)?;
        self.edges.commit(&self.comp_device)
    }

    fn remove_edges(&mut self) -> Result<()> {
        self.edges.detach(&self.comp_root)?;
        self.edges.commit(&self.comp_device)
    }
}

impl FrameEdges {
    /// Puts `strips` into `root`, below `frame`.
    fn attach(
        &mut self,
        strips: EdgeStrips,
        root: &IDCompositionVisual,
        frame: &IDCompositionVisual,
    ) -> Result<()> {
        // SAFETY: all visuals belong to one device, and `frame` is a child of `root`.
        unsafe { root.AddVisual(&strips.group, false, frame)? };
        self.strips = Some(strips);
        self.needs_commit = true;
        Ok(())
    }

    fn detach(&mut self, root: &IDCompositionVisual) -> Result<()> {
        if let Some(strips) = &self.strips {
            // SAFETY: the group is a child of `root`.
            unsafe { root.RemoveVisual(&strips.group)? };
            self.strips = None;
            self.needs_commit = true;
        }
        Ok(())
    }

    /// Places the strips for a new frame of `size`, if they aren't near its edges any more.
    fn follow(&mut self, size: [u32; 2]) -> Result<()> {
        let Some(strips) = &mut self.strips else {
            return Ok(());
        };
        let placed = [0, 1].map(|axis| {
            let kept = strips.size[axis];
            // The compositor shows the frame before until the GPU has finished the new one. What
            // lies inside both can be repeated from either.
            let inside_both = size[axis].min(strips.frame[axis]);
            if inside_both < kept {
                inside_both.saturating_sub(MOST_INSIDE / 2).max(1)
            } else if inside_both - kept > MOST_INSIDE {
                inside_both
            } else {
                kept
            }
        });
        strips.frame = size;
        if strips.size != placed {
            self.needs_commit = true;
            strips.place(placed)?;
        }
        Ok(())
    }

    fn commit(&mut self, device: &IDCompositionDevice) -> Result<()> {
        if self.needs_commit {
            // SAFETY: the device is live.
            unsafe { device.Commit()? };
            self.needs_commit = false;
        }
        Ok(())
    }
}

impl EdgeStrips {
    fn new(
        device: &IDCompositionDevice,
        content: impl Param<IUnknown> + Copy,
        size: [u32; 2],
    ) -> Result<Self> {
        // SAFETY: all visuals belong to `device`.
        unsafe {
            let group = device.CreateVisual()?;
            let visuals = [
                device.CreateVisual()?,
                device.CreateVisual()?,
                device.CreateVisual()?,
            ];
            for visual in &visuals {
                visual.SetContent(content)?;
                visual.SetBitmapInterpolationMode(
                    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                )?;
                visual.SetBorderMode(DCOMPOSITION_BORDER_MODE_HARD)?;
                group.AddVisual(visual, false, None::<&IDCompositionVisual>)?;
            }
            let mut strips = Self {
                group,
                frame: size,
                size,
                visuals,
            };
            strips.place(size)?;
            Ok(strips)
        }
    }

    fn place(&mut self, size: [u32; 2]) -> Result<()> {
        let [width, height] = size.map(|length| length as f32);
        let repeats = [(true, false), (false, true), (true, true)];
        for (visual, (repeats_x, repeats_y)) in self.visuals.iter().zip(repeats) {
            let (left, scale_x, offset_x) = edge_transform(width, repeats_x);
            let (top, scale_y, offset_y) = edge_transform(height, repeats_y);
            let clip = D2D_RECT_F {
                left,
                top,
                right: width,
                bottom: height,
            };
            let transform = Matrix3x2 {
                M11: scale_x,
                M22: scale_y,
                M31: offset_x,
                M32: offset_y,
                ..Default::default()
            };
            // SAFETY: the visual is live, and both calls copy what they point to.
            unsafe {
                visual.SetClip2(&clip)?;
                visual.SetTransform2(&transform)?;
            }
        }
        self.size = size;
        Ok(())
    }
}

/// Where the shown part of a frame starts along an axis, and how it is scaled and moved. If it
/// repeats an edge, the last pixel covers what lies past the frame.
fn edge_transform(length: f32, repeats: bool) -> (f32, f32, f32) {
    // A window grows less than this between two frames. As this is a power of two, `f32` holds the
    // products for the largest textures exactly.
    const SCALE: f32 = 1024.0;
    if !repeats {
        return (0.0, 1.0, 0.0);
    }
    // Inside the last pixel, so that nothing is sampled from the one before.
    let start = length - 0.75;
    (start, SCALE, length - SCALE * start)
}

impl DirectXGlobalElements {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let global_params_buffer = create_constant_buffer::<GlobalParams>(device)?;
        let batch_params_buffer = create_constant_buffer::<BatchParams>(device)?;
        let zero_batch_params_buffer =
            create_immutable_constant_buffer(device, &BatchParams::default())?;

        let sampler = create_linear_clamp_sampler(device)?;

        Ok(Self {
            rasterizer: create_rasterizer_state(device)?,
            global_params_buffer,
            last_global_params: None,
            batch_params_buffer,
            zero_batch_params_buffer,
            batch_params_table: BatchParamsTable::default(),
            sampler,
        })
    }
}

fn create_linear_clamp_sampler(device: &ID3D11Device) -> Result<Option<ID3D11SamplerState>> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_ALWAYS,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: D3D11_FLOAT32_MAX,
    };
    let mut output = None;
    // SAFETY: `device` is live and `desc` and `output` live through the call.
    unsafe { device.CreateSamplerState(&desc, Some(&mut output)) }
        .context("creating linear clamp sampler")?;
    Ok(output)
}

fn shrink_retained_vec<T>(vec: &mut Vec<T>, retention: &mut BufferRetention) {
    let used_bytes = vec.len().saturating_mul(mem::size_of::<T>());
    vec.clear();
    let capacity_bytes = vec.capacity().saturating_mul(mem::size_of::<T>());
    if let Some(target_bytes) =
        retention.shrink_target(used_bytes, capacity_bytes, MAX_IDLE_BUFFER_BYTES)
    {
        let target_len = target_bytes / mem::size_of::<T>().max(1);
        vec.shrink_to(target_len);
    }
}

#[derive(Debug, Default)]
#[repr(C)]
struct GlobalParams {
    gamma_ratios: [f32; 4],
    viewport_size: [f32; 2],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
    is_bgr: u32,
    depth_scale: f32,
    sparse_damage: u32,
    _pad: u32,
}

impl GlobalParams {
    fn bits_key(&self) -> [u32; 12] {
        [
            self.gamma_ratios[0].to_bits(),
            self.gamma_ratios[1].to_bits(),
            self.gamma_ratios[2].to_bits(),
            self.gamma_ratios[3].to_bits(),
            self.viewport_size[0].to_bits(),
            self.viewport_size[1].to_bits(),
            self.grayscale_enhanced_contrast.to_bits(),
            self.subpixel_enhanced_contrast.to_bits(),
            self.is_bgr,
            self.depth_scale.to_bits(),
            self.sparse_damage,
            self._pad,
        ]
    }
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(16))]
struct BatchParams {
    start_index: u32,
    _padding: [u32; 3],
}

struct StructuredBuffer<T> {
    label: &'static str,
    buffer: ID3D11Buffer,
    initial_capacity: usize,
    capacity: usize,
    retention: InstanceBufferRetention,
    view: Option<ID3D11ShaderResourceView>,
    _marker: std::marker::PhantomData<T>,
}

impl<T> StructuredBuffer<T> {
    fn new(device: &ID3D11Device, label: &'static str, initial_capacity: usize) -> Result<Self> {
        let element_size = std::mem::size_of::<T>().max(1);
        let max_capacity = MAX_INSTANCE_BUFFER_SIZE / element_size;
        let buffer = create_buffer(device, std::mem::size_of::<T>(), initial_capacity)?;
        let view = create_buffer_view(device, &buffer)?;
        Ok(StructuredBuffer {
            label,
            buffer,
            initial_capacity,
            capacity: initial_capacity,
            retention: InstanceBufferRetention::new(initial_capacity as u64, max_capacity as u64),
            view,
            _marker: std::marker::PhantomData,
        })
    }

    fn shrink_to_initial(&mut self, device: &ID3D11Device) -> Result<bool> {
        if self.capacity <= self.initial_capacity {
            return Ok(false);
        }
        self.retention.reset();
        self.reallocate(device, self.initial_capacity)?;
        Ok(true)
    }

    fn write(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<bool> {
        let shrunk = self.prepare_capacity(device, data.len())?;
        if !data.is_empty() {
            update_buffer(device_context, &self.buffer, data)?;
        }
        Ok(shrunk)
    }

    fn prepare_capacity(&mut self, device: &ID3D11Device, len: usize) -> Result<bool> {
        if self.capacity < len {
            self.retention.reset();
            let new_capacity =
                self.retention
                    .grow_power_of_two(self.capacity as u64, self.capacity as u64, len as u64)
                    .with_context(|| format!("{} buffer", self.label))? as usize;
            log::debug!(
                "Updating {} buffer size from {} to {}",
                self.label,
                self.capacity,
                new_capacity
            );
            self.reallocate(device, new_capacity)?;
            return Ok(false);
        }

        if let Some(target) = self
            .retention
            .shrink_power_of_two(len as u64, self.capacity as u64)
        {
            let target = target as usize;
            log::debug!(
                "Shrinking {} buffer size from {} to {}",
                self.label,
                self.capacity,
                target
            );
            self.reallocate(device, target)?;
            return Ok(true);
        }

        Ok(false)
    }

    fn reallocate(&mut self, device: &ID3D11Device, new_capacity: usize) -> Result<()> {
        let buffer = create_buffer(device, std::mem::size_of::<T>(), new_capacity)?;
        let view = create_buffer_view(device, &buffer)?;
        self.buffer = buffer;
        self.view = view;
        self.capacity = new_capacity;
        Ok(())
    }
}

struct PipelineState<T> {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    instances: StructuredBuffer<T>,
    blend_mode: BlendMode,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl<T> PipelineState<T> {
    fn new(
        device: &ID3D11Device,
        shaders: &SharedShaders,
        label: &'static str,
        shader_module: ShaderModule,
        buffer_size: usize,
        blend_mode: BlendMode,
        blend_state: ID3D11BlendState,
        depth_stencil_state: ID3D11DepthStencilState,
    ) -> Result<Self> {
        let (vertex, fragment) = shaders.scene(device, shader_module)?;

        Ok(PipelineState {
            vertex,
            fragment,
            instances: StructuredBuffer::new(device, label, buffer_size)?,
            blend_mode,
            blend_state,
            depth_stencil_state,
        })
    }

    fn update_buffer(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<bool> {
        self.instances.write(device, device_context, data)
    }

    fn draw_range(
        &self,
        devices: &DirectXRendererDevices,
        globals: &DirectXGlobalElements,
        pass: &mut RenderPassState,
        pipeline_kind: BoundPipeline,
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        let device_context = &devices.device_context;
        self.ensure_range(first_instance, instance_count)?;
        pass.bind_batch_start(devices, globals, first_instance)?;
        // SAFETY: `ensure_range` verified the instance range and the bound views and pipeline
        // states belong to this device and stay alive through the draw call.
        unsafe {
            if pass.pipeline != Some(pipeline_kind) {
                let buffer_view = slice::from_ref(&self.instances.view);
                device_context.VSSetShaderResources(1, Some(buffer_view));
                if !matches!(
                    pipeline_kind,
                    BoundPipeline::MonochromeSprite | BoundPipeline::SubpixelSprite
                ) {
                    device_context.PSSetShaderResources(1, Some(buffer_view));
                }
                device_context.VSSetShader(&self.vertex, None);
                device_context.PSSetShader(&self.fragment, None);
                pass.pipeline = Some(pipeline_kind);
                #[cfg(test)]
                {
                    pass.stats.pipeline_binds += 1;
                }
            }
            if pass.blend != Some(self.blend_mode) {
                device_context.OMSetBlendState(&self.blend_state, None, 0xFFFFFFFF);
                pass.blend = Some(self.blend_mode);
                #[cfg(test)]
                {
                    pass.stats.blend_binds += 1;
                }
            }
            if pass.depth_write != Some(false) {
                device_context.OMSetDepthStencilState(&self.depth_stencil_state, 0);
                pass.depth_write = Some(false);
                #[cfg(test)]
                {
                    pass.stats.depth_binds += 1;
                }
            }
            device_context.DrawInstanced(4, instance_count, 0, 0);
            #[cfg(test)]
            {
                pass.stats.draw_calls += 1;
            }
        }
        Ok(())
    }

    fn ensure_range(&self, first_instance: u32, instance_count: u32) -> Result<()> {
        anyhow::ensure!(
            first_instance as usize + instance_count as usize <= self.instances.capacity,
            "DirectX instance range exceeds the {} buffer",
            self.instances.label
        );
        Ok(())
    }
}

/// Draws opaque rectangles ahead of everything else, writing depth so that
/// later passes skip the pixels they cover.
struct OpaqueQuadPipeline {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    gradient_vertex: ID3D11VertexShader,
    gradient_fragment: ID3D11PixelShader,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl OpaqueQuadPipeline {
    fn new(device: &ID3D11Device, shaders: &SharedShaders) -> Result<Self> {
        let (vertex, fragment) = shaders.scene(device, ShaderModule::OpaqueQuad)?;
        let (gradient_vertex, gradient_fragment) =
            shaders.scene(device, ShaderModule::OpaqueGradient)?;
        Ok(OpaqueQuadPipeline {
            vertex,
            fragment,
            gradient_vertex,
            gradient_fragment,
            blend_state: create_blend_state(device, BlendMode::Opaque)?,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ALL)?,
        })
    }

    /// Draws every quad of `quads[range]`, last first. The vertex shader keeps only opaque
    /// interiors, leaving borders and rounded corners to the quad pass.
    fn draw(
        &self,
        devices: &DirectXRendererDevices,
        globals: &DirectXGlobalElements,
        pass: &mut RenderPassState,
        quad_pipeline: &PipelineState<Quad>,
        quads: &[Quad],
        range: Range<usize>,
        draw_solid: bool,
    ) -> Result<()> {
        let device_context = &devices.device_context;
        let first_quad = range.start as u32;
        let quads = &quads[range];
        let draw_gradients = quads
            .iter()
            .any(|quad| quad.background.as_solid().is_none());
        if quads.is_empty() || !(draw_solid || draw_gradients) {
            return Ok(());
        }
        let quad_count = quads.len() as u32;
        quad_pipeline.ensure_range(first_quad, quad_count)?;
        // Drawing front to back lets the depth test skip pixels that a later
        // quad already covers.
        pass.bind_batch_start(devices, globals, first_quad + quad_count - 1)?;
        let buffer_view = slice::from_ref(&quad_pipeline.instances.view);
        // SAFETY: `ensure_range` verified the quad range and the views/shaders belong to this device.
        unsafe {
            device_context.VSSetShaderResources(1, Some(buffer_view));
            device_context.PSSetShaderResources(1, Some(buffer_view));
            device_context.OMSetBlendState(&self.blend_state, None, 0xFFFFFFFF);
            device_context.OMSetDepthStencilState(&self.depth_stencil_state, 0);
            if draw_solid {
                device_context.VSSetShader(&self.vertex, None);
                device_context.PSSetShader(&self.fragment, None);
                device_context.DrawInstanced(4, quad_count, 0, 0);
            }
            if draw_gradients {
                device_context.VSSetShader(&self.gradient_vertex, None);
                device_context.PSSetShader(&self.gradient_fragment, None);
                device_context.DrawInstanced(4, quad_count, 0, 0);
            }
        }
        pass.invalidate_pipeline();
        Ok(())
    }
}

impl Drop for D3D11Renderer {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        if let Some(devices) = &self.devices {
            report_live_objects(&devices.device).ok();
        }
    }
}

/// Attaches a window's composition swap chain to the window, if it uses DirectComposition.
fn create_direct_composition(
    devices: &DirectXRendererDevices,
    resources: &DirectXResources,
    target: RenderTargetKind,
) -> Result<Option<DirectComposition>> {
    let RenderTargetKind::Window {
        hwnd,
        disable_direct_composition: false,
    } = target
    else {
        return Ok(None);
    };
    let dxgi_device = devices
        .dxgi_device
        .as_ref()
        .context("DirectComposition needs a DXGI device")?;
    let swap_chain = resources
        .swap_chain
        .as_ref()
        .context("DirectComposition needs a swap chain")?;
    let composition =
        DirectComposition::new(dxgi_device, hwnd).context("Creating DirectComposition")?;
    composition
        .set_swap_chain(swap_chain)
        .context("Setting swap chain for DirectComposition")?;
    Ok(Some(composition))
}

fn trim_dxgi_device(device: &ID3D11Device) {
    if let Ok(dxgi_device) = device.cast::<IDXGIDevice3>() {
        // SAFETY: `dxgi_device` is a live DXGI 1.3 device interface backed by `device`.
        unsafe { dxgi_device.Trim() };
    }
}

/// The color a window's frame starts from before the scene is drawn.
fn clear_color(background_appearance: WindowBackgroundAppearance) -> [f32; 4] {
    match background_appearance {
        WindowBackgroundAppearance::Opaque => [1.0f32; 4],
        _ => [0.0f32; 4],
    }
}

#[inline]
fn get_comp_device(dxgi_device: &IDXGIDevice) -> Result<IDCompositionDevice> {
    Ok(unsafe { DCompositionCreateDevice(dxgi_device)? })
}

fn create_swap_chain_for_composition(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    width: u32,
    height: u32,
    buffer_count: usize,
) -> Result<IDXGISwapChain1> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: buffer_count as u32,
        // Composition SwapChains only support the DXGI_SCALING_STRETCH Scaling.
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: 0,
    };
    Ok(unsafe { dxgi_factory.CreateSwapChainForComposition(device, &desc, None)? })
}

fn create_swap_chain(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
    buffer_count: usize,
) -> Result<IDXGISwapChain1> {
    use windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: buffer_count as u32,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    let swap_chain =
        unsafe { dxgi_factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }?;
    unsafe { dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) }?;
    Ok(swap_chain)
}

#[inline]
fn create_resources(
    devices: &DirectXRendererDevices,
    swap_chain: Option<&IDXGISwapChain1>,
    width: u32,
    height: u32,
    depth_format: DXGI_FORMAT,
) -> Result<(
    ID3D11Texture2D,
    Option<ID3D11RenderTargetView>,
    ID3D11Texture2D,
    Option<ID3D11DepthStencilView>,
    D3D11_VIEWPORT,
)> {
    let (render_target, render_target_view) =
        create_render_target_and_its_view(swap_chain, &devices.device, width, height)?;
    let (depth_stencil_texture, depth_stencil_view) =
        create_depth_stencil_texture_and_view(&devices.device, width, height, depth_format)?;
    let viewport = set_viewport(&devices.device_context, width as f32, height as f32);
    Ok((
        render_target,
        render_target_view,
        depth_stencil_texture,
        depth_stencil_view,
        viewport,
    ))
}

#[inline]
fn create_render_target_and_its_view(
    swap_chain: Option<&IDXGISwapChain1>,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let render_target: ID3D11Texture2D = match swap_chain {
        Some(swap_chain) => unsafe { swap_chain.GetBuffer(0) }?,
        None => {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: RENDER_TARGET_FORMAT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            texture.context("creating offscreen render target")?
        }
    };
    let mut render_target_view = None;
    unsafe { device.CreateRenderTargetView(&render_target, None, Some(&mut render_target_view))? };
    Ok((render_target, render_target_view))
}

#[inline]
fn set_viewport(device_context: &ID3D11DeviceContext, width: f32, height: f32) -> D3D11_VIEWPORT {
    let viewport = [D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width,
        Height: height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }];
    unsafe { device_context.RSSetViewports(Some(&viewport)) };
    viewport[0]
}

#[inline]
fn create_depth_stencil_texture_and_view(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    depth_format: DXGI_FORMAT,
) -> Result<(ID3D11Texture2D, Option<ID3D11DepthStencilView>)> {
    let texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: depth_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.context("CreateTexture2D returned no depth-stencil texture")?
    };
    let mut view = None;
    unsafe { device.CreateDepthStencilView(&texture, None, Some(&mut view))? };
    Ok((texture, view))
}

#[inline]
fn create_rasterizer_state(device: &ID3D11Device) -> Result<ID3D11RasterizerState> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        ScissorEnable: true.into(),
        MultisampleEnable: true.into(),
        AntialiasedLineEnable: false.into(),
    };
    let mut state = None;
    // SAFETY: the descriptor and output slot are valid for the duration of the call.
    unsafe { device.CreateRasterizerState(&desc, Some(&mut state))? };
    state.context("Creating rasterizer state returned no state")
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum BlendMode {
    Alpha,
    Opaque,
    Subpixel,
}

// https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_blend_desc
#[inline]
fn create_blend_state(device: &ID3D11Device, mode: BlendMode) -> Result<ID3D11BlendState> {
    let (enable, src, dest, src_alpha, dest_alpha) = match mode {
        BlendMode::Alpha => (
            true,
            D3D11_BLEND_SRC_ALPHA,
            D3D11_BLEND_INV_SRC_ALPHA,
            D3D11_BLEND_ONE,
            D3D11_BLEND_INV_SRC_ALPHA,
        ),
        BlendMode::Opaque => (
            false,
            D3D11_BLEND_ONE,
            D3D11_BLEND_ZERO,
            D3D11_BLEND_ONE,
            D3D11_BLEND_ZERO,
        ),
        // Opaque pixels stay opaque, and an effect that cleared the frame can place the text.
        BlendMode::Subpixel => (
            true,
            D3D11_BLEND_SRC1_COLOR,
            D3D11_BLEND_INV_SRC1_COLOR,
            D3D11_BLEND_SRC1_ALPHA,
            D3D11_BLEND_INV_SRC1_ALPHA,
        ),
    };
    let mut desc = D3D11_BLEND_DESC::default();
    let rt = &mut desc.RenderTarget[0];
    rt.BlendEnable = enable.into();
    rt.SrcBlend = src;
    rt.DestBlend = dest;
    rt.BlendOp = D3D11_BLEND_OP_ADD;
    rt.SrcBlendAlpha = src_alpha;
    rt.DestBlendAlpha = dest_alpha;
    rt.BlendOpAlpha = D3D11_BLEND_OP_ADD;
    rt.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    let mut state = None;
    // SAFETY: the descriptor and output slot are valid for the duration of the call.
    unsafe { device.CreateBlendState(&desc, Some(&mut state))? };
    state.context("Creating blend state returned no state")
}

#[inline]
fn create_depth_stencil_state(
    device: &ID3D11Device,
    write_mask: D3D11_DEPTH_WRITE_MASK,
) -> Result<ID3D11DepthStencilState> {
    let stencil_op = D3D11_DEPTH_STENCILOP_DESC {
        StencilFailOp: D3D11_STENCIL_OP_KEEP,
        StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
        StencilPassOp: D3D11_STENCIL_OP_KEEP,
        StencilFunc: D3D11_COMPARISON_ALWAYS,
    };
    let desc = D3D11_DEPTH_STENCIL_DESC {
        DepthEnable: true.into(),
        DepthWriteMask: write_mask,
        DepthFunc: D3D11_COMPARISON_GREATER,
        StencilEnable: false.into(),
        StencilReadMask: D3D11_DEFAULT_STENCIL_READ_MASK as u8,
        StencilWriteMask: D3D11_DEFAULT_STENCIL_WRITE_MASK as u8,
        FrontFace: stencil_op,
        BackFace: stencil_op,
    };
    unsafe {
        let mut state = None;
        device.CreateDepthStencilState(&desc, Some(&mut state))?;
        state.context("CreateDepthStencilState returned no state")
    }
}

#[inline]
fn create_vertex_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11VertexShader> {
    unsafe {
        let mut shader = None;
        device.CreateVertexShader(bytes, None, Some(&mut shader))?;
        shader.context("CreateVertexShader returned no shader")
    }
}

#[inline]
fn create_fragment_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11PixelShader> {
    unsafe {
        let mut shader = None;
        device.CreatePixelShader(bytes, None, Some(&mut shader))?;
        shader.context("CreatePixelShader returned no shader")
    }
}

#[inline]
fn create_constant_buffer<T>(device: &ID3D11Device) -> Result<Option<ID3D11Buffer>> {
    const { assert!(std::mem::size_of::<T>() != 0 && std::mem::size_of::<T>().is_multiple_of(16)) };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<T>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer)
}

#[inline]
fn create_buffer(
    device: &ID3D11Device,
    element_size: usize,
    buffer_size: usize,
) -> Result<ID3D11Buffer> {
    let byte_width = element_size
        .checked_mul(buffer_size)
        .and_then(|size| u32::try_from(size).ok())
        .context("structured buffer size overflows u32")?;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_width,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
        StructureByteStride: u32::try_from(element_size)
            .context("structured buffer stride overflows u32")?,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    buffer.context("CreateBuffer returned no structured buffer")
}

#[inline]
fn create_buffer_view(
    device: &ID3D11Device,
    buffer: &ID3D11Buffer,
) -> Result<Option<ID3D11ShaderResourceView>> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(buffer, None, Some(&mut view)) }?;
    Ok(view)
}

#[inline]
fn update_buffer<T>(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    data: &[T],
) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }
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
        "dynamic buffer map returned null data pointer"
    );
    // SAFETY: `dest.pData` is non-null and mapped for write with capacity >= `size_of_val(data)`.
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), dest.pData as _, data.len());
    }
    Ok(())
}

#[inline]
fn create_immutable_constant_buffer<T>(
    device: &ID3D11Device,
    data: &T,
) -> Result<Option<ID3D11Buffer>> {
    const { assert!(std::mem::size_of::<T>() != 0 && std::mem::size_of::<T>().is_multiple_of(16)) };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<T>() as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: (data as *const T).cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut buffer = None;
    // SAFETY: `desc`, `initial`, and `data` live through the call.
    unsafe { device.CreateBuffer(&desc, Some(&initial), Some(&mut buffer)) }?;
    buffer
        .context("CreateBuffer returned no immutable constant buffer")
        .map(Some)
}

#[inline]
fn update_batch_start(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    first_instance: u32,
) -> Result<()> {
    update_buffer(
        device_context,
        buffer,
        &[BatchParams {
            start_index: first_instance,
            _padding: [0; 3],
        }],
    )
}

#[cfg(debug_assertions)]
fn report_live_objects(device: &ID3D11Device) -> Result<()> {
    let debug_device: ID3D11Debug = device.cast()?;
    unsafe {
        debug_device.ReportLiveDeviceObjects(D3D11_RLDO_DETAIL)?;
    }
    Ok(())
}

pub(crate) mod shader_resources {
    use anyhow::Result;

    #[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
    pub(crate) enum ShaderModule {
        Quad,
        OpaqueQuad,
        OpaqueGradient,
        Shadow,
        Underline,
        PathTile,
        MonochromeSprite,
        SubpixelSprite,
        PolychromeSprite,
    }

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderStage {
        Vertex,
        Fragment,
    }

    macro_rules! compiled_shader {
        ($name:literal) => {
            include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".cso"))
        };
    }

    pub(crate) fn shader_bytes(module: ShaderModule, stage: ShaderStage) -> Result<&'static [u8]> {
        let bytes: &'static [u8] = match (module, stage) {
            (ShaderModule::Quad, ShaderStage::Vertex) => compiled_shader!("quad_vs"),
            (ShaderModule::Quad, ShaderStage::Fragment) => compiled_shader!("quad_ps"),
            (ShaderModule::OpaqueQuad, ShaderStage::Vertex) => compiled_shader!("opaque_quad_vs"),
            (ShaderModule::OpaqueQuad, ShaderStage::Fragment) => compiled_shader!("opaque_quad_ps"),
            (ShaderModule::OpaqueGradient, ShaderStage::Vertex) => {
                compiled_shader!("opaque_gradient_vs")
            }
            (ShaderModule::OpaqueGradient, ShaderStage::Fragment) => {
                compiled_shader!("opaque_gradient_ps")
            }
            (ShaderModule::Shadow, ShaderStage::Vertex) => compiled_shader!("shadow_vs"),
            (ShaderModule::Shadow, ShaderStage::Fragment) => compiled_shader!("shadow_ps"),
            (ShaderModule::Underline, ShaderStage::Vertex) => compiled_shader!("underline_vs"),
            (ShaderModule::Underline, ShaderStage::Fragment) => compiled_shader!("underline_ps"),
            (ShaderModule::PathTile, ShaderStage::Vertex) => compiled_shader!("path_tile_vs"),
            (ShaderModule::PathTile, ShaderStage::Fragment) => compiled_shader!("path_tile_ps"),
            (ShaderModule::MonochromeSprite, ShaderStage::Vertex) => {
                compiled_shader!("monochrome_sprite_vs")
            }
            (ShaderModule::MonochromeSprite, ShaderStage::Fragment) => {
                compiled_shader!("monochrome_sprite_ps")
            }
            (ShaderModule::SubpixelSprite, ShaderStage::Vertex) => {
                compiled_shader!("subpixel_sprite_vs")
            }
            (ShaderModule::SubpixelSprite, ShaderStage::Fragment) => {
                compiled_shader!("subpixel_sprite_ps")
            }
            (ShaderModule::PolychromeSprite, ShaderStage::Vertex) => {
                compiled_shader!("polychrome_sprite_vs")
            }
            (ShaderModule::PolychromeSprite, ShaderStage::Fragment) => {
                compiled_shader!("polychrome_sprite_ps")
            }
        };
        // The build script emits empty placeholders when it cannot run fxc.exe.
        anyhow::ensure!(
            !bytes.is_empty(),
            "gpui_renderer_d3d11 was built without compiled shaders; see build.rs"
        );
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        BorderStyle, Bounds, ContentMask, Corners, Edges, PaintedPath, PathBuilder, Point,
        SHRINK_FRAMES, ScaledPixels,
    };
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    use windows::core::GUID;

    const TEST_CLEAR_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

    pub(super) fn test_renderer(width: i32, height: i32) -> Result<D3D11Renderer> {
        let devices = DirectXDevices::new()?;
        let font_params = FontRenderingParams {
            gamma_ratios: gpui::get_gamma_correction_ratios(1.8),
            grayscale_enhanced_contrast: 1.0,
            subpixel_enhanced_contrast: 0.5,
            is_bgr: false,
        };
        let mut renderer = D3D11Renderer::new_offscreen(&devices, font_params)?;
        renderer.try_resize(Size {
            width: DevicePixels(width),
            height: DevicePixels(height),
        })?;
        Ok(renderer)
    }

    #[test]
    fn a_failed_recovery_requests_another_one() -> Result<()> {
        let session = crate::D3D11Session::new(true)?;
        let mut renderer = test_renderer(4, 4)?;
        let offscreen = renderer.target;
        // A swap chain can't be created without a window.
        renderer.target = RenderTargetKind::Window {
            hwnd: HWND::default(),
            disable_direct_composition: true,
        };
        session.recover_renderer(&mut renderer);
        assert!(session.invalidate_devices.swap(false, Ordering::AcqRel));
        let scene = Scene::default();
        assert!(renderer.render(&scene, TEST_CLEAR_COLOR).is_err());
        renderer.mark_drawable();
        renderer.draw(&scene, WindowBackgroundAppearance::Opaque)?;

        renderer.target = offscreen;
        session.recover_renderer(&mut renderer);
        assert!(!session.invalidate_devices.load(Ordering::Acquire));
        renderer.render(&scene, TEST_CLEAR_COLOR)?;
        assert_eq!((renderer.width, renderer.height), (4, 4));
        Ok(())
    }

    #[test]
    fn edges_that_were_never_committed_are_still_detached() -> Result<()> {
        // SAFETY: visuals without content need no rendering device, and all belong to `device`.
        unsafe {
            let device: IDCompositionDevice = DCompositionCreateDevice(None)?;
            let (root, frame, other) = (
                device.CreateVisual()?,
                device.CreateVisual()?,
                device.CreateVisual()?,
            );
            root.AddVisual(&frame, false, None::<&IDCompositionVisual>)?;
            let mut edges = FrameEdges::default();
            let strips = EdgeStrips::new(&device, None::<&IUnknown>, [4, 4])?;
            let group = strips.group.clone();
            edges.attach(strips, &root, &frame)?;
            // A visual can only be added where it has no parent yet.
            let add = || other.AddVisual(&group, false, None::<&IDCompositionVisual>);
            assert!(add().is_err() && edges.needs_commit);
            // As after a failed commit, which `needs_commit` repeats.
            edges.detach(&root)?;
            assert!(edges.strips.is_none() && edges.needs_commit);
            add()?;
            edges.commit(&device)?;
            assert!(!edges.needs_commit);
        }
        Ok(())
    }

    #[test]
    fn edges_repeat_what_both_frames_show() -> Result<()> {
        // SAFETY: visuals without content need no rendering device.
        let device: IDCompositionDevice = unsafe { DCompositionCreateDevice(None)? };
        let mut edges = FrameEdges {
            strips: Some(EdgeStrips::new(&device, None::<&IUnknown>, [400, 300])?),
            needs_commit: false,
        };
        let mut expect = |frame, placed, commits| -> Result<()> {
            edges.follow(frame)?;
            let size = edges.strips.as_ref().map(|strips| strips.size);
            assert_eq!((size, edges.needs_commit), (Some(placed), commits));
            edges.commit(&device)
        };
        // The compositor can still show the frame before.
        expect([700, 300], [400, 300], false)?;
        expect([700, 300], [700, 300], true)?;
        // Growing and shrinking take one commit for many sizes.
        for width in (712..=828).step_by(12) {
            expect([width, 300], [700, 300], false)?;
        }
        expect([840, 300], [700, 300], false)?;
        expect([852, 290], [840, 226], true)?;
        for height in (228..290).rev().step_by(2) {
            expect([852, height], [840, 226], false)?;
        }
        expect([852, 40], [840, 1], true)?;
        Ok(())
    }

    fn scaled_bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: Point {
                x: x.into(),
                y: y.into(),
            },
            size: Size {
                width: width.into(),
                height: height.into(),
            },
        }
    }

    fn solid_quad(x: f32, y: f32, width: f32, height: f32, color: gpui::Hsla) -> Quad {
        let bounds = scaled_bounds(x, y, width, height);
        Quad {
            order: 0,
            border_style: BorderStyle::Solid,
            corner_curve: Default::default(),
            bounds,
            content_mask: ContentMask { bounds },
            background: color.into(),
            border_color: color,
            corner_radii: Corners::default(),
            border_widths: Edges::default(),
        }
    }

    fn test_shadow(x: f32, y: f32) -> Shadow {
        let bounds = scaled_bounds(x, y, 16.0, 16.0);
        Shadow {
            order: 0,
            blur_radius: 2.0.into(),
            bounds,
            corner_radii: Corners::default(),
            content_mask: ContentMask { bounds },
            color: gpui::black().opacity(0.5),
            shape_bounds: bounds,
            shape_corner_radii: Corners::default(),
            inset: false.into(),
            corner_curve: Default::default(),
            pad: 0,
        }
    }

    fn triangle_path(offset_x: f32, mask: ContentMask<gpui::Pixels>) -> Result<PaintedPath> {
        let mut builder = PathBuilder::fill();
        builder.move_to(gpui::point(gpui::px(offset_x), gpui::px(0.0)));
        builder.line_to(gpui::point(gpui::px(offset_x + 24.0), gpui::px(0.0)));
        builder.line_to(gpui::point(gpui::px(offset_x + 12.0), gpui::px(24.0)));
        builder.close();
        Ok(PaintedPath::new(
            builder.build()?,
            1.0,
            mask,
            gpui::blue().into(),
        ))
    }

    #[test]
    fn instance_buffers_shrink_after_sustained_low_usage() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let path_mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                size: gpui::size(gpui::px(64.0), gpui::px(64.0)),
            },
        };

        let mut spike_scene = Scene::default();
        for i in 0..4_000u32 {
            let mut quad = solid_quad(
                (i % 32) as f32,
                ((i / 32) % 32) as f32,
                16.0,
                16.0,
                gpui::red(),
            );
            quad.order = i;
            spike_scene.insert_primitive(quad);
        }
        for i in 0..64u32 {
            let mut shadow = test_shadow((i % 32) as f32, 0.0);
            shadow.order = i;
            spike_scene.insert_primitive(shadow);
        }
        for i in 0..120u32 {
            spike_scene.insert_primitive(triangle_path((i % 32) as f32, path_mask)?);
        }
        spike_scene.finish();

        renderer.render(&spike_scene, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 4_096);
        assert_eq!(renderer.pipelines.shadow_pipeline.instances.capacity, 64);
        assert!(renderer.pipelines.path_tile_pipeline.instances.capacity > 64);
        assert!(renderer.pipelines.path_curves.capacity > 256);
        assert!(renderer.pipelines.path_paints.capacity > 64);

        let mut small_scene = Scene::default();
        small_scene.insert_primitive(solid_quad(0.0, 0.0, 64.0, 64.0, gpui::blue()));
        small_scene.finish();

        let mut single_path_scene = Scene::default();
        single_path_scene.insert_primitive(triangle_path(8.0, path_mask)?);
        single_path_scene.finish();

        renderer.render(&small_scene, TEST_CLEAR_COLOR)?;
        let expected_image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        for _ in 0..29 {
            renderer.render(&small_scene, TEST_CLEAR_COLOR)?;
        }
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 4_096);

        let mut medium_scene = Scene::default();
        for i in 0..1_500u32 {
            let mut quad = solid_quad(0.0, 0.0, 16.0, 16.0, gpui::green());
            quad.order = i;
            medium_scene.insert_primitive(quad);
        }
        medium_scene.finish();
        renderer.render(&medium_scene, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 4_096);

        for _ in 0..(SHRINK_FRAMES - 1) {
            renderer.render(&small_scene, TEST_CLEAR_COLOR)?;
        }
        // Quads had their streak reset by `medium_scene`, while unused shadow and
        // path buffers crossed the low-usage window and already shrank back.
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 4_096);
        assert_eq!(renderer.pipelines.shadow_pipeline.instances.capacity, 4);
        assert_eq!(renderer.pipelines.path_tile_pipeline.instances.capacity, 64);
        assert_eq!(renderer.pipelines.path_curves.capacity, 256);
        assert_eq!(renderer.pipelines.path_paints.capacity, 64);

        renderer.render(&small_scene, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 64);
        let shrunk_image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(shrunk_image == expected_image);

        // Drawing paths again after the path buffers shrank rebinds slots 2..=3 cleanly.
        renderer.render(&single_path_scene, TEST_CLEAR_COLOR)?;
        let path_image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(path_image != expected_image);
        assert!(path_image.pixels().iter().any(|pixel| pixel[0] > 0));
        Ok(())
    }

    #[test]
    fn instance_buffer_shrinks_to_twice_peak_low_usage() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;

        let mut spike_scene = Scene::default();
        for i in 0..4_000u32 {
            let mut quad = solid_quad(0.0, 0.0, 16.0, 16.0, gpui::red());
            quad.order = i;
            spike_scene.insert_primitive(quad);
        }
        spike_scene.finish();
        renderer.render(&spike_scene, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 4_096);

        let mut small_scene = Scene::default();
        small_scene.insert_primitive(solid_quad(0.0, 0.0, 64.0, 64.0, gpui::blue()));
        small_scene.finish();

        let mut peak_low_scene = Scene::default();
        for i in 0..200u32 {
            let mut quad = solid_quad(0.0, 0.0, 16.0, 16.0, gpui::green());
            quad.order = i;
            peak_low_scene.insert_primitive(quad);
        }
        peak_low_scene.finish();

        for frame in 0..SHRINK_FRAMES {
            let scene = if frame == 10 {
                &peak_low_scene
            } else {
                &small_scene
            };
            renderer.render(scene, TEST_CLEAR_COLOR)?;
        }
        // Peak low usage was 200 quads, so target is next_power_of_two(200 * 2) = 512.
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 512);

        for _ in 0..SHRINK_FRAMES {
            renderer.render(&small_scene, TEST_CLEAR_COLOR)?;
        }
        assert_eq!(renderer.pipelines.quad_pipeline.instances.capacity, 64);
        Ok(())
    }

    #[test]
    fn shrinking_unused_path_buffers_unbinds_them_from_context() -> Result<()> {
        const MARKER: GUID = GUID::from_u128(0x9b5a61f3_8d21_44a2_91de_6c2e4b018f77);

        let mut renderer = test_renderer(64, 64)?;
        let path_mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                size: gpui::size(gpui::px(64.0), gpui::px(64.0)),
            },
        };
        let mut spike_scene = Scene::default();
        for i in 0..120u32 {
            spike_scene.insert_primitive(triangle_path((i % 32) as f32, path_mask)?);
        }
        spike_scene.finish();
        renderer.render(&spike_scene, TEST_CLEAR_COLOR)?;
        assert!(renderer.pipelines.path_curves.capacity > 256);

        // SAFETY: the call has no preconditions.
        let marker: IUnknown = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }?.cast()?;
        let reference_count = || {
            let reference = std::mem::ManuallyDrop::new(marker.clone());
            // SAFETY: this releases the reference that `clone` just added.
            unsafe { (Interface::vtable(&*reference).Release)(Interface::as_raw(&*reference)) }
        };
        let unmarked = reference_count();
        // SAFETY: the SRV is a live COM object belonging to this device.
        unsafe {
            renderer
                .pipelines
                .path_curves
                .view
                .as_ref()
                .expect("path_curves should have an SRV")
                .SetPrivateDataInterface(&MARKER, &marker)?;
        }
        assert!(reference_count() > unmarked);

        let empty_scene = Scene::default();
        for _ in 0..SHRINK_FRAMES {
            renderer.render(&empty_scene, TEST_CLEAR_COLOR)?;
        }
        assert_eq!(renderer.pipelines.path_curves.capacity, 256);

        // Verify slots 2..=3 were unbound on the immediate context so the old SRV is released.
        let context = &renderer
            .devices
            .as_ref()
            .expect("devices missing")
            .device_context;
        let mut vs_views = [None, None];
        let mut ps_views = [None, None];
        // SAFETY: the immediate context is live and both slices hold two output slots.
        unsafe {
            context.VSGetShaderResources(2, Some(&mut vs_views));
            context.PSGetShaderResources(2, Some(&mut ps_views));
        }
        assert!(vs_views.iter().all(Option::is_none));
        assert!(ps_views.iter().all(Option::is_none));

        renderer.flush();
        assert_eq!(reference_count(), unmarked);
        Ok(())
    }

    #[test]
    fn multiple_path_batches_draw_each_tile_range() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                size: gpui::size(gpui::px(64.0), gpui::px(64.0)),
            },
        };
        let mut scene = Scene::default();
        scene.insert_primitive(triangle_path(0.0, mask)?);
        scene.insert_primitive(solid_quad(0.0, 12.0, 64.0, 12.0, gpui::red()));
        scene.insert_primitive(triangle_path(36.0, mask)?);
        scene.finish();
        assert_eq!(
            scene
                .batches()
                .filter(|b| matches!(b, PrimitiveBatch::Paths(_)))
                .count(),
            2
        );
        renderer.render(&scene, TEST_CLEAR_COLOR)?;
        let image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        let px = |x: usize, y: usize| image.pixels()[y * 64 + x];
        assert!(px(12, 4)[0] > 200 && px(12, 4)[2] < 20);
        assert!(px(32, 18)[2] > 200 && px(32, 18)[0] < 20);
        assert!(px(48, 4)[0] > 200 && px(48, 4)[2] < 20);
        Ok(())
    }

    #[test]
    fn a_failed_restore_leaves_the_buffers_to_the_recovery() -> Result<()> {
        let window = crate::directx_devices::minimized_window_tests::TestWindow::new()?;
        let mut renderer = window.renderer(&DirectXDevices::new()?)?;
        let target = gpui::size(DevicePixels(64), DevicePixels(64));
        renderer.try_resize(target)?;
        renderer.release_window_buffers()?;
        assert!(renderer.window_buffers_released);
        assert!(renderer.resources.is_none());

        // The window is shown again, so the recovery has to allocate its buffers.
        let saved_devices = renderer.devices.take();
        assert!(renderer.try_resize(target).is_err());
        assert!(!renderer.window_buffers_released);
        assert!(renderer.resources.is_none());

        renderer.devices = saved_devices;
        renderer.try_resize(target)?;
        assert!(!renderer.window_buffers_released);
        assert!(renderer.resources.is_some());
        Ok(())
    }

    #[test]
    fn partial_redraw_compacts_instances_and_paths_and_matches_full_redraw() -> Result<()> {
        let mut renderer = test_renderer(256, 256)?;
        let path_mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                size: gpui::size(gpui::px(256.0), gpui::px(256.0)),
            },
        };
        let build_scene = |badge_color: gpui::Hsla| -> Result<Scene> {
            let mut scene = Scene::default();
            scene.insert_primitive(solid_quad(0.0, 0.0, 256.0, 256.0, gpui::black()));
            for i in 0..8 {
                let x = 32.0 + (i as f32) * 28.0;
                scene.insert_primitive(solid_quad(x, 120.0, 20.0, 20.0, gpui::green()));
                scene.insert_primitive(test_shadow(x, 160.0));
                scene.insert_primitive(triangle_path(x, path_mask)?);
            }
            scene.insert_primitive(solid_quad(4.0, 4.0, 16.0, 16.0, badge_color));
            scene.finish();
            Ok(scene)
        };

        let first = build_scene(gpui::red())?;
        renderer.render_changes(&first, TEST_CLEAR_COLOR, 1)?;
        assert!(
            renderer.redrawn.is_empty(),
            "initial full frame should present without partial dirty rects"
        );

        let second = build_scene(gpui::blue())?;
        renderer.render_changes(&second, TEST_CLEAR_COLOR, 1)?;
        assert_eq!(renderer.redrawn.len(), 1);
        let dirty = renderer.redrawn[0];
        assert!(
            dirty.right - dirty.left < 64 && dirty.bottom - dirty.top < 64,
            "expected compact dirty rect around the changed badge, got {dirty:?}"
        );
        assert!(
            renderer.instance_scratch.active,
            "partial redraw should activate instance compaction"
        );
        let partial = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;

        renderer.render_region(&second, TEST_CLEAR_COLOR, None)?;
        let full = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(
            partial == full,
            "partial culled frame must match full frame pixel-for-pixel"
        );
        Ok(())
    }

    #[test]
    fn sparse_partial_redraw_compacts_distant_regions_and_matches_full_redraw() -> Result<()> {
        let mut renderer = test_renderer(256, 256)?;
        let path_mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                size: gpui::size(gpui::px(256.0), gpui::px(256.0)),
            },
        };
        let build_scene = |offset: f32| -> Result<Scene> {
            let mut scene = Scene::default();
            scene.insert_primitive(solid_quad(0.0, 0.0, 256.0, 256.0, gpui::black()));
            scene.insert_primitive(solid_quad(8.0 + offset, 8.0, 16.0, 16.0, gpui::red()));
            scene.insert_primitive(triangle_path(8.0 + offset, path_mask)?);
            scene.insert_primitive(solid_quad(100.0, 100.0, 56.0, 56.0, gpui::green()));
            scene.insert_primitive(triangle_path(112.0, path_mask)?);
            scene.insert_primitive(solid_quad(220.0 - offset, 220.0, 16.0, 16.0, gpui::blue()));
            scene.finish();
            Ok(scene)
        };

        let first = build_scene(0.0)?;
        renderer.render_changes(&first, TEST_CLEAR_COLOR, 1)?;
        let second = build_scene(4.0)?;
        renderer.render_changes(&second, TEST_CLEAR_COLOR, 1)?;
        if renderer.supports_sparse_damage() {
            assert_eq!(renderer.redrawn.len(), 2);
        } else {
            assert_eq!(renderer.redrawn.len(), 1);
        }
        let partial = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;

        renderer.render_region(&second, TEST_CLEAR_COLOR, None)?;
        let full = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(
            partial == full,
            "sparse partial redraw must match full frame pixel-for-pixel"
        );
        Ok(())
    }

    #[test]
    fn window_keeps_unchanged_content_between_dirty_rectangles() -> Result<()> {
        let window = crate::directx_devices::minimized_window_tests::TestWindow::new()?;
        let mut renderer = window.renderer(&DirectXDevices::new()?)?;
        // Exercise the hardware draw path even when CI only has WARP. Its own solid
        // fill path clips each rectangle separately and doesn't need the mask.
        let devices = renderer.devices.as_mut().context("missing device")?;
        devices.is_software = false;
        let buffers = devices.buffer_count();
        let (width, height) = (1366, 705);
        renderer.try_resize(gpui::size(DevicePixels(width), DevicePixels(height)))?;

        let scene = |color| {
            let mut scene = Scene::default();
            let ink = gpui::rgb(0x243241).into();
            let panel = gpui::rgb(0xd9e8ef).into();
            let mut fill = |x: i32, y: i32, w: i32, h: i32, color| {
                scene.insert_primitive(solid_quad(x as f32, y as f32, w as f32, h as f32, color));
            };
            let split = width / 3;
            fill(0, 0, width, height, panel);
            fill(0, 0, split, height, gpui::white());
            fill(split, 0, width - split, 51, ink);
            for row in 0..height / 52 {
                let y = 26 + row * 52;
                fill(12, y, 37, 35, ink);
                for i in 0..29 {
                    fill(55 + i * 7, y + 4 + i % 4, 4, 8, ink);
                }
                fill(55, y + 20, 51 + row % 7 * 29, 5, panel);
                fill(split + 72, y, 398, 41, gpui::white());
                fill(split + 94, y + 17, 179, 6, ink);
            }
            // Only opposite corners change. The two panels span the gap, but their
            // contents are culled, so an incorrect depth mask erases the rows.
            fill(0, 0, 17, 13, color);
            fill(width - 19, height - 13, 19, 13, color);
            scene.finish();
            scene
        };

        let clear = [0.0; 4];
        let initial = scene(gpui::red());
        for _ in 0..buffers {
            renderer.render(&initial, clear)?;
            renderer.present()?;
        }
        let updated = scene(gpui::blue());
        renderer.render(&updated, clear)?;
        if renderer.supports_sparse_damage() {
            assert_eq!(renderer.redrawn.len(), 2);
        }
        let partial = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        renderer.render_region(&updated, clear, None)?;
        let full = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(
            partial == full,
            "redrawing the panels erased unchanged content"
        );
        Ok(())
    }

    #[test]
    fn window_renderer_presents_partial_dirty_rects_after_priming_swap_chain() -> Result<()> {
        let window = crate::directx_devices::minimized_window_tests::TestWindow::new()?;
        let mut renderer = window.renderer(&DirectXDevices::new()?)?;
        renderer.try_resize(gpui::size(DevicePixels(128), DevicePixels(128)))?;

        let build_scene = |color: gpui::Hsla| {
            let mut scene = Scene::default();
            scene.insert_primitive(solid_quad(0.0, 0.0, 128.0, 128.0, gpui::black()));
            scene.insert_primitive(solid_quad(8.0, 8.0, 16.0, 16.0, color));
            scene.finish();
            scene
        };

        let buffer_count = renderer
            .devices
            .as_ref()
            .expect("devices missing")
            .buffer_count();
        let initial = build_scene(gpui::red());
        for _ in 0..buffer_count {
            renderer.draw(&initial, WindowBackgroundAppearance::Opaque)?;
        }
        assert!(
            renderer
                .resources
                .as_ref()
                .expect("resources missing")
                .shows_frame
        );

        let updated = build_scene(gpui::blue());
        renderer.draw(&updated, WindowBackgroundAppearance::Opaque)?;
        assert_eq!(renderer.redrawn.len(), 1);
        let dirty = renderer.redrawn[0];
        assert!(
            dirty.left >= 0
                && dirty.top >= 0
                && dirty.right <= 128
                && dirty.bottom <= 128
                && (dirty.right - dirty.left) < 64
                && (dirty.bottom - dirty.top) < 64,
            "expected bounded partial Present1 dirty rect, got {dirty:?}"
        );
        Ok(())
    }

    #[test]
    fn release_idle_buffers_drops_depth_shrinks_instances_and_keeps_window_frame() -> Result<()> {
        let mut renderer = test_renderer(128, 128)?;
        let initial_quad_capacity = renderer.pipelines.quad_pipeline.instances.initial_capacity;
        let path_mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                size: gpui::size(gpui::px(128.0), gpui::px(128.0)),
            },
        };

        let mut spike = Scene::default();
        for i in 0..(initial_quad_capacity * 2) {
            let x = (i % 16) as f32 * 4.0;
            let y = ((i / 16) % 16) as f32 * 4.0;
            spike.insert_primitive(solid_quad(x, y, 4.0, 4.0, gpui::red()));
        }
        spike.insert_primitive(triangle_path(16.0, path_mask)?);
        spike.finish();

        renderer.render(&spike, TEST_CLEAR_COLOR)?;
        assert!(renderer.depth_format().is_some());
        assert!(renderer.pipelines.quad_pipeline.instances.capacity > initial_quad_capacity);

        // Stage two adjacent small images in the atlas so CPU staging capacity is allocated.
        let tile_size = gpui::size(DevicePixels(32), DevicePixels(32));
        for id in 0..2 {
            let key = gpui::AtlasKey::Image(gpui::RenderImageParams {
                image_id: gpui::ImageId(id),
                frame_index: 0,
            });
            renderer.atlas.get_or_insert_with(key, &mut || {
                Ok(Some((
                    tile_size,
                    std::borrow::Cow::Owned(vec![255u8; 32 * 32 * 4]),
                )))
            })?;
        }
        assert!(renderer.atlas.staging_buffer_bytes() > 0);

        renderer.release_idle_buffers()?;
        assert!(renderer.depth_format().is_none());
        assert!(renderer.holds_window_buffers());
        assert_eq!(
            renderer.pipelines.quad_pipeline.instances.capacity,
            initial_quad_capacity
        );
        assert_eq!(renderer.atlas.staging_buffer_bytes(), 0);
        assert_eq!(renderer.redrawn.capacity(), 0);

        // Second idle release must be an idempotent no-op.
        renderer.release_idle_buffers()?;
        assert!(renderer.depth_format().is_none());

        // Next draw lazily recreates the depth buffer and renders accurately.
        let mut next = Scene::default();
        next.insert_primitive(solid_quad(0.0, 0.0, 128.0, 128.0, gpui::blue()));
        next.finish();
        renderer.render(&next, TEST_CLEAR_COLOR)?;
        assert!(renderer.depth_format().is_some());
        let image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        assert!(image.pixels()[0][0] > 200 && image.pixels()[0][2] < 20);
        Ok(())
    }

    #[test]
    fn multi_batch_frame_deduplicates_state_binds_and_batch_param_maps() -> Result<()> {
        let mut renderer = test_renderer(256, 256)?;
        let atlas = renderer.sprite_atlas();
        let mono_tile = atlas
            .get_or_insert_with(
                gpui::AtlasKey::Svg(gpui::RenderSvgParams {
                    path: "mono-batch-test".into(),
                    size: gpui::size(DevicePixels(8), DevicePixels(8)),
                }),
                &mut || {
                    Ok(Some((
                        gpui::size(DevicePixels(8), DevicePixels(8)),
                        std::borrow::Cow::Owned(vec![255u8; 8 * 8]),
                    )))
                },
            )?
            .expect("mono tile");
        let poly_tile = atlas
            .get_or_insert_with(
                gpui::AtlasKey::Image(gpui::RenderImageParams {
                    image_id: gpui::ImageId(42),
                    frame_index: 0,
                }),
                &mut || {
                    Ok(Some((
                        gpui::size(DevicePixels(8), DevicePixels(8)),
                        std::borrow::Cow::Owned([0, 255, 0, 255].repeat(8 * 8)),
                    )))
                },
            )?
            .expect("poly tile");

        let spx = gpui::ScaledPixels::from;
        let mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(spx(0.0), spx(0.0)),
                size: gpui::size(spx(256.0), spx(256.0)),
            },
        };

        let mut scene = Scene::default();
        for layer in 0..10u32 {
            let y = (layer * 12) as f32;
            scene.insert_primitive(solid_quad(0.0, y, 96.0, 20.0, gpui::red()));
            scene.insert_primitive(gpui::Underline {
                order: layer * 4 + 1,
                wave_thickness: spx(4.0),
                bounds: Bounds {
                    origin: gpui::point(spx(20.0), spx(y + 12.0)),
                    size: gpui::size(spx(16.0), spx(4.0)),
                },
                content_mask: mask,
                color: gpui::blue(),
                thickness: spx(4.0),
                wavy: false.into(),
            });
            scene.insert_primitive(gpui::MonochromeSprite {
                order: layer * 4 + 2,
                animation: Default::default(),
                bounds: Bounds {
                    origin: gpui::point(spx(44.0), spx(y)),
                    size: gpui::size(spx(16.0), spx(16.0)),
                },
                content_mask: mask,
                color: gpui::blue(),
                tile: mono_tile,
                transformation: gpui::TransformationMatrix::unit(),
            });
            scene.insert_primitive(gpui::PolychromeSprite {
                order: layer * 4 + 3,
                pad: 0,
                grayscale: false.into(),
                opacity: 1.0,
                bounds: Bounds {
                    origin: gpui::point(spx(68.0), spx(y)),
                    size: gpui::size(spx(16.0), spx(16.0)),
                },
                content_mask: mask,
                corner_radii: gpui::Corners::default(),
                tile: poly_tile,
                corner_curve: Default::default(),
            });
        }
        scene.finish();

        renderer.render(&scene, TEST_CLEAR_COLOR)?;
        let stats = renderer.last_pass_stats;
        assert_eq!(stats.draw_calls, 40);
        assert_eq!(stats.blend_binds, 1);
        assert_eq!(stats.depth_binds, 1);
        assert!(
            stats.viewport_sets <= 20,
            "expected deduplicated viewport depth sets (<= 20 for 40 batches), got {}",
            stats.viewport_sets
        );
        if renderer
            .devices
            .as_ref()
            .is_some_and(|devices| devices.cbuffer_offsetting)
        {
            assert_eq!(
                stats.batch_param_maps, 1,
                "expected a single Map(WRITE_DISCARD) for all non-zero batch starts"
            );
        }

        let image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        let pixel = |x: usize, y: usize| image.pixels()[y * 256 + x];
        let q = pixel(8, 116);
        assert!(q[2] > 200 && q[0] < 20, "layer 9 red quad mismatch: {q:?}");
        let u = pixel(28, 122);
        assert!(
            u[0] > 200 && u[2] < 20,
            "layer 9 blue underline mismatch: {u:?}"
        );
        let m = pixel(52, 116);
        assert!(
            m[0] > 200 && m[2] < 20,
            "layer 9 blue mono sprite mismatch: {m:?}"
        );
        let p = pixel(76, 116);
        assert!(
            p[1] > 200 && p[2] < 20,
            "layer 9 green poly sprite mismatch: {p:?}"
        );

        renderer.release_idle_buffers()?;
        assert!(renderer.globals.batch_params_table.buffer.is_none());
        assert_eq!(renderer.globals.batch_params_table.values.capacity(), 0);
        renderer.render(&scene, TEST_CLEAR_COLOR)?;
        assert_eq!(
            renderer.read_render_target(WindowBackgroundAppearance::Opaque)?,
            image
        );
        Ok(())
    }

    #[test]
    fn batch_params_table_handles_more_than_max_slots_via_fallback() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let spx = gpui::ScaledPixels::from;
        let mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(spx(0.0), spx(0.0)),
                size: gpui::size(spx(64.0), spx(64.0)),
            },
        };
        let mut scene = Scene::default();
        let layers = (MAX_BATCH_PARAM_SLOTS + 9) as u32;
        for layer in 0..layers {
            let color = if layer + 1 == layers {
                gpui::green()
            } else {
                gpui::red()
            };
            scene.insert_primitive(solid_quad(0.0, 0.0, 32.0, 32.0, gpui::blue()));
            scene.insert_primitive(gpui::Underline {
                order: layer * 2 + 1,
                wave_thickness: spx(16.0),
                bounds: Bounds {
                    origin: gpui::point(spx(12.0), spx(12.0)),
                    size: gpui::size(spx(16.0), spx(16.0)),
                },
                content_mask: mask,
                color,
                thickness: spx(16.0),
                wavy: false.into(),
            });
        }
        scene.finish();

        renderer.render(&scene, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.last_pass_stats.draw_calls, (layers * 2) as usize);
        let image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        let px = image.pixels()[16 * 64 + 16];
        assert!(
            px[1] >= 120 && px[2] < 20 && px[0] < 20,
            "final overflow-fallback batch should render green, got {px:?}"
        );
        Ok(())
    }

    #[test]
    fn steady_frame_skips_global_and_batch_param_maps_and_binds_paths_lazily() -> Result<()> {
        let mut renderer = test_renderer(128, 128)?;
        let spx = gpui::ScaledPixels::from;
        let mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(spx(0.0), spx(0.0)),
                size: gpui::size(spx(128.0), spx(128.0)),
            },
        };
        let mut no_paths = Scene::default();
        for layer in 0..4u32 {
            no_paths.insert_primitive(solid_quad((layer * 8) as f32, 0.0, 32.0, 32.0, gpui::red()));
            no_paths.insert_primitive(gpui::Underline {
                order: layer * 2 + 1,
                wave_thickness: spx(4.0),
                bounds: Bounds {
                    origin: gpui::point(spx((layer * 8) as f32), spx(40.0)),
                    size: gpui::size(spx(16.0), spx(4.0)),
                },
                content_mask: mask,
                color: gpui::blue(),
                thickness: spx(4.0),
                wavy: false.into(),
            });
        }
        no_paths.finish();

        renderer.render(&no_paths, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.last_pass_stats.global_param_maps, 1);
        assert_eq!(renderer.last_pass_stats.path_binds, 0);
        if renderer
            .devices
            .as_ref()
            .is_some_and(|devices| devices.cbuffer_offsetting)
        {
            assert_eq!(renderer.last_pass_stats.batch_param_maps, 1);
        }

        let first_image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
        renderer.render(&no_paths, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.last_pass_stats.global_param_maps, 0);
        assert_eq!(renderer.last_pass_stats.path_binds, 0);
        if renderer
            .devices
            .as_ref()
            .is_some_and(|devices| devices.cbuffer_offsetting)
        {
            assert_eq!(renderer.last_pass_stats.batch_param_maps, 0);
        }
        assert_eq!(
            renderer.read_render_target(WindowBackgroundAppearance::Opaque)?,
            first_image
        );

        let path_mask = ContentMask {
            bounds: Bounds {
                origin: gpui::point(gpui::px(0.0), gpui::px(0.0)),
                size: gpui::size(gpui::px(128.0), gpui::px(128.0)),
            },
        };
        let mut with_path = Scene::default();
        with_path.insert_primitive(triangle_path(8.0, path_mask)?);
        with_path.finish();
        renderer.render(&with_path, TEST_CLEAR_COLOR)?;
        assert_eq!(renderer.last_pass_stats.path_binds, 1);
        Ok(())
    }
}
