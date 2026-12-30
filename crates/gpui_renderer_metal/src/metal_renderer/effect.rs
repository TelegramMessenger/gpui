//! Runs the compute and draw steps of [`gpui::BackdropEffect`]s over the frame.
//! [`MetalRenderer`] does it for the effects of a scene, and [`EffectRenderer`] for a caller's own texture.

use super::*;
use gpui::{
    BackdropEffect, EffectBinding, EffectBlend, EffectContents, EffectFormat, EffectImage,
    EffectPoolKey, EffectShader, EffectStep, EffectTarget, EffectTexture, EffectTexturePool,
    PlacedEffect, effect_groups, effect_scissor, effect_steps_read_frame_before_write,
};
use naga::back::msl;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBufferStatus, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLFunction, MTLFunctionType, MTLHazardTrackingMode, MTLOrigin,
    MTLRegion, MTLResource, MTLSamplerAddressMode, MTLSamplerDescriptor, MTLSamplerMinMagFilter,
    MTLSamplerMipFilter, MTLSamplerState, MTLScissorRect, MTLSize, MTLTextureSwizzle,
    MTLTextureType,
};
use std::{
    any::Any,
    borrow::Cow,
    collections::HashMap,
    rc::{Rc, Weak},
};

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type CommandBuffer = ProtocolObject<dyn MTLCommandBuffer>;
type RenderPipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type ComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

/// The largest buffer that Metal copies into the command buffer itself.
const INLINE_BYTES: usize = 4096;
/// The largest width and height of a texture.
const MAX_SIZE: u32 = 16384;
/// Metal has this many texture and buffer slots per stage that a binding number can name.
const MAX_BINDINGS: usize = 31;
/// And this many sampler slots.
const MAX_SAMPLERS: usize = 16;
/// How many frames of a scene renderer a temporary texture survives without being used.
const IDLE_FRAMES: u64 = 2;
/// How many [`EffectRenderer::encode`] calls a temporary texture survives without being used.
const IDLE_ENCODES: u64 = 64;
/// Metal requires constant and storage buffer offsets to be 256-byte aligned on macOS.
const EFFECT_BUFFER_ALIGNMENT: usize = 256;
/// Minimum capacity of a pooled effect upload buffer.
const MIN_EFFECT_UPLOAD_BUFFER_BYTES: usize = 16 * 1024;
/// Maximum retained idle upload buffer bytes across frames.
const MAX_EFFECT_UPLOAD_POOL_BYTES: usize = 16 * 1024 * 1024;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct EffectEncodeStats {
    pub(super) upload_buffer_allocations: usize,
    pub(super) mip_view_creations: usize,
    pub(super) compute_pipeline_binds: usize,
    pub(super) draw_pipeline_binds: usize,
    pub(super) sampler_binds: usize,
    pub(super) stage_buffer_binds: usize,
    pub(super) texture_binds: usize,
    pub(super) offscreen_render_encoders: usize,
}

/// GPU objects for backdrop effects, reused across frames.
#[derive(Default)]
pub(super) struct Effects {
    modules: HashMap<ShaderKey, Result<Module, String>>,
    draws: HashMap<DrawKey, Result<DrawStage, String>>,
    computes: HashMap<(ShaderKey, &'static str), Result<ComputeStage, String>>,
    sampler: Option<Retained<ProtocolObject<dyn MTLSamplerState>>>,
    render_pass_descriptor: Option<Retained<MTLRenderPassDescriptor>>,
    /// Intermediate textures and copies of frames, shared by all effects.
    pool: EffectTexturePool<PoolKey, PooledTexture>,
    images: HashMap<*const EffectImage, CachedImage>,
    /// Reusable shared buffers for bindings larger than [`INLINE_BYTES`].
    upload_buffers: UploadBufferPool,
    /// Everything the current run binds, for command buffers that don't retain their resources. `None` when the
    /// command buffers are known to retain them.
    used: Option<Vec<Box<dyn Any>>>,
    #[cfg(test)]
    stats: EffectEncodeStats,
}

/// Identifies the active static WGSL source (`half_source` when present, otherwise `source`)
/// by both address and length so distinct `half_source` variants and prefix slices never collide.
type ShaderKey = (*const u8, usize);

type DrawKey = (
    ShaderKey,
    &'static str,
    &'static str,
    EffectBlend,
    MTLPixelFormat,
);

struct DrawStage {
    pipeline: RenderPipeline,
    vertex_buffers: u32,
    fragment_buffers: u32,
}

struct ComputeStage {
    pipeline: ComputePipeline,
    workgroup_size: [u32; 3],
    workgroup_memory: Vec<usize>,
}

#[derive(Clone)]
struct EntryPointInfo {
    name: String,
    workgroup_size: [u32; 3],
    workgroup_memory: Vec<usize>,
    used_buffers: u32,
}

#[derive(Clone)]
struct PooledTexture {
    texture: Texture,
    /// Cached single-mip views when `mipmapLevelCount() > 1`.
    mip_views: Option<Rc<RefCell<Box<[Option<Texture>]>>>>,
}

impl PooledTexture {
    fn new(texture: Texture) -> Self {
        let mip_levels = texture.mipmapLevelCount();
        let mip_views = (mip_levels > 1)
            .then(|| Rc::new(RefCell::new(vec![None; mip_levels].into_boxed_slice())));
        Self { texture, mip_views }
    }

    fn with_mip_view<R>(
        &self,
        mip: u32,
        #[cfg(test)] stats: &mut EffectEncodeStats,
        f: impl FnOnce(&Texture) -> Result<R>,
    ) -> Result<R> {
        if let Some(views) = &self.mip_views {
            let mut views = views.borrow_mut();
            let slot = views.get_mut(mip as usize).context("no such mip level")?;
            if slot.is_none() {
                *slot = Some(mip_view(&self.texture, mip)?);
                #[cfg(test)]
                {
                    stats.mip_view_creations += 1;
                }
            }
            f(slot.as_ref().expect("mip view initialized"))
        } else {
            anyhow::ensure!(mip == 0, "no such mip level");
            f(&self.texture)
        }
    }
}

struct UploadBuffer {
    buffer: Buffer,
    contents: ptr::NonNull<u8>,
    capacity: usize,
    offset: usize,
    last_frame: u64,
    command_buffer_ptr: usize,
    in_flight: Option<objc2::rc::Weak<CommandBuffer>>,
}

impl UploadBuffer {
    #[inline]
    fn is_for(&self, command_buffer: &CommandBuffer, command_buffer_ptr: usize) -> bool {
        self.command_buffer_ptr == command_buffer_ptr
            && self
                .in_flight
                .as_ref()
                .and_then(objc2::rc::Weak::load)
                .is_some_and(|writer| ptr::eq(&*writer, command_buffer))
    }

    #[inline]
    fn fits(&self, byte_len: usize) -> bool {
        self.offset
            .checked_next_multiple_of(EFFECT_BUFFER_ALIGNMENT)
            .and_then(|start| start.checked_add(byte_len))
            .is_some_and(|end| end <= self.capacity)
    }

    fn is_reclaimable(&self) -> bool {
        self.in_flight
            .as_ref()
            .and_then(objc2::rc::Weak::load)
            .is_none_or(|writer| {
                matches!(
                    writer.status(),
                    MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error
                )
            })
    }
}

#[derive(Default)]
struct UploadBufferPool {
    buffers: Vec<UploadBuffer>,
    active_index: Option<usize>,
    frame: u64,
}

impl UploadBufferPool {
    #[inline]
    fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }

    fn begin_frame(&mut self, idle: u64) {
        self.frame = self.frame.saturating_add(1);
        self.active_index = None;
        if self.buffers.is_empty() {
            return;
        }
        for entry in &mut self.buffers {
            if entry.in_flight.is_some() && entry.is_reclaimable() {
                entry.in_flight = None;
                entry.command_buffer_ptr = 0;
                entry.offset = 0;
            }
        }
        let frame = self.frame;
        self.buffers.retain(|entry| {
            entry.in_flight.is_some() || frame.saturating_sub(entry.last_frame) <= idle
        });
        let mut idle_bytes: usize = self
            .buffers
            .iter()
            .filter(|entry| entry.in_flight.is_none())
            .map(|entry| entry.capacity)
            .sum();
        if idle_bytes > MAX_EFFECT_UPLOAD_POOL_BYTES {
            self.buffers.retain(|entry| {
                if entry.in_flight.is_none() && idle_bytes > MAX_EFFECT_UPLOAD_POOL_BYTES {
                    idle_bytes = idle_bytes.saturating_sub(entry.capacity);
                    false
                } else {
                    true
                }
            });
        }
    }

    fn clear(&mut self) {
        self.active_index = None;
        self.buffers.clear();
        self.buffers.shrink_to_fit();
    }

    fn upload(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        values: &[f32],
        #[cfg(test)] stats: &mut EffectEncodeStats,
    ) -> Result<(&ProtocolObject<dyn MTLBuffer>, usize)> {
        let byte_len = mem::size_of_val(values);
        let command_buffer_ptr = ptr::from_ref(command_buffer).cast::<()>() as usize;
        let index = if let Some(index) = self.active_index.filter(|&index| {
            self.buffers.get(index).is_some_and(|entry| {
                entry.is_for(command_buffer, command_buffer_ptr) && entry.fits(byte_len)
            })
        }) {
            index
        } else if let Some(index) = self.buffers.iter().position(|entry| {
            entry.is_for(command_buffer, command_buffer_ptr) && entry.fits(byte_len)
        }) {
            self.active_index = Some(index);
            index
        } else if let Some(index) = self
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.is_reclaimable() && entry.capacity >= byte_len)
            .min_by_key(|(_, entry)| entry.capacity)
            .map(|(index, _)| index)
        {
            let entry = &mut self.buffers[index];
            entry.offset = 0;
            entry.command_buffer_ptr = command_buffer_ptr;
            entry.in_flight = Some(objc2::rc::Weak::from_retained(&command_buffer.retain()));
            entry.last_frame = self.frame;
            self.active_index = Some(index);
            index
        } else {
            let max_length = device.maxBufferLength();
            anyhow::ensure!(
                byte_len <= max_length,
                "effect buffer of {byte_len} bytes exceeds device limit of {max_length} bytes"
            );
            let capacity = byte_len
                .checked_next_power_of_two()
                .unwrap_or(byte_len)
                .max(MIN_EFFECT_UPLOAD_BUFFER_BYTES)
                .min(max_length);
            let buffer = device
                .newBufferWithLength_options(capacity, MTLResourceOptions::StorageModeShared)
                .context("allocating effect buffer")?;
            let contents = buffer.contents().cast::<u8>();
            #[cfg(test)]
            {
                stats.upload_buffer_allocations += 1;
            }
            self.buffers.push(UploadBuffer {
                buffer,
                contents,
                capacity,
                offset: 0,
                last_frame: self.frame,
                command_buffer_ptr,
                in_flight: Some(objc2::rc::Weak::from_retained(&command_buffer.retain())),
            });
            let index = self.buffers.len() - 1;
            self.active_index = Some(index);
            index
        };
        let entry = &mut self.buffers[index];
        let offset = entry
            .offset
            .checked_next_multiple_of(EFFECT_BUFFER_ALIGNMENT)
            .context("effect upload buffer offset overflow")?;
        entry.offset = offset + byte_len;
        // SAFETY: `offset + byte_len <= entry.capacity` was verified above, and this slice is
        // uniquely reserved for the current `command_buffer` while earlier command buffers have finished.
        unsafe {
            ptr::copy_nonoverlapping(
                values.as_ptr().cast::<u8>(),
                entry.contents.as_ptr().add(offset),
                byte_len,
            );
        }
        Ok((&*entry.buffer, offset))
    }
}

#[derive(Default)]
struct ComputeEncoderState {
    pipeline: Option<*const ProtocolObject<dyn MTLComputePipelineState>>,
    bound_threadgroup_slots: usize,
    bound_samplers: u16,
    bound_textures: [usize; MAX_BINDINGS],
}

#[derive(Default)]
struct DrawEncoderState {
    pipeline: Option<*const ProtocolObject<dyn MTLRenderPipelineState>>,
    scissor: Option<[u32; 4]>,
    bound_samplers: u16,
    bound_textures: [usize; MAX_BINDINGS],
}

struct Module {
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    entry_points: HashMap<String, EntryPointInfo>,
}

fn shader_key(shader: &EffectShader) -> ShaderKey {
    let source = shader.half_source.unwrap_or(shader.source);
    (source.as_ptr(), source.len())
}

/// What a pooled texture has to match to be used again.
#[derive(Clone, Copy, PartialEq)]
enum PoolKey {
    /// An [`EffectTexture`].
    Intermediate(EffectTexture),
    /// A copy of a frame. Only the parts below effects are kept up to date.
    Snapshot([usize; 2], MTLPixelFormat),
}

impl From<EffectTexture> for PoolKey {
    fn from(texture: EffectTexture) -> Self {
        Self::Intermediate(texture)
    }
}

impl EffectPoolKey for PoolKey {
    fn byte_size(self) -> u64 {
        match self {
            Self::Intermediate(texture) => texture.byte_size(),
            Self::Snapshot([width, height], format) => {
                let texel = if format == MTLPixelFormat::RGBA16Float {
                    8
                } else {
                    4
                };
                width as u64 * height as u64 * texel
            }
        }
    }
}

struct CachedImage {
    owner: Weak<EffectImage>,
    texture: Texture,
    /// The command buffer that writes the image, until it is known to have completed.
    written_by: Option<Retained<CommandBuffer>>,
}

impl CachedImage {
    /// Whether work encoded into `command_buffer` can read the image.
    fn readable_in(&self, command_buffer: &CommandBuffer) -> bool {
        self.written_by.as_deref().is_none_or(|writer| {
            std::ptr::eq(writer, command_buffer)
                || matches!(
                    writer.status(),
                    MTLCommandBufferStatus::Committed
                        | MTLCommandBufferStatus::Scheduled
                        | MTLCommandBufferStatus::Completed
                )
        })
    }
}

/// An effect to run and where it may draw.
#[derive(Clone, Copy)]
pub(super) struct Job<'a> {
    effect: &'a BackdropEffect,
    clip: ContentMask<ScaledPixels>,
}

impl<'a> Job<'a> {
    pub(super) fn placed(placed: &'a PlacedEffect) -> Self {
        Self {
            effect: &placed.effect,
            clip: placed.clip,
        }
    }
}

/// The state of one effect while a group of effects runs.
struct Run<'a> {
    job: Job<'a>,
    textures: Vec<PooledTexture>,
    next: usize,
    /// The part of the frame that changed since it was last copied to the snapshot.
    stale: Option<Bounds<ScaledPixels>>,
}

impl Run<'_> {
    fn step(&self) -> Option<&EffectStep> {
        self.job.effect.steps.get(self.next)
    }
}

/// Draws [`BackdropEffect`]s over textures of the caller's own, in the caller's command buffers.
///
/// Keep one for as long as effects are drawn: it holds the compiled shaders, the [`EffectImage`]s that are still
/// alive and the intermediate textures.
///
/// # Example
///
/// ```ignore
/// let mut effects = EffectRenderer::new(&device);
/// // Draw the content that is below the effect into `frame` and end that encoder.
/// effects.encode(&effect, &frame, &command_buffer)?;
/// // Encode what belongs above the effect, then commit.
/// command_buffer.commit();
/// ```
pub struct EffectRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    effects: Effects,
}

impl EffectRenderer {
    /// Creates a renderer. Everything is allocated on the first [`Self::encode`].
    pub fn new(device: &ProtocolObject<dyn MTLDevice>) -> Self {
        Self {
            device: device.retain(),
            effects: Effects {
                used: Some(Vec::new()),
                ..Default::default()
            },
        }
    }

    /// Encodes `effect` into `command_buffer`, reading and drawing over `frame`. The effect is clipped only to its
    /// own bounds, which are in the pixels of `frame`. The result is the same as that of the effect in a scene.
    ///
    /// `frame` is a 2D texture with render target usage that isn't framebuffer-only, in `BGRA8Unorm`,
    /// `BGRA8Unorm_sRGB`, `RGBA8Unorm` or `RGBA16Float`. Private and shared storage both work. It is retained by
    /// the command buffer's completion handler, as is everything else the effect binds.
    ///
    /// The command buffer must not have an open encoder or have been committed. This function neither commits it
    /// nor waits. Command buffers that use one renderer have to be committed to one queue in the order they were
    /// encoded. The renderer works on the device of `frame`, and drops what it cached if that device changes.
    ///
    /// Shaders are trusted: a shader that reads past the end of a binding it declared is not caught.
    ///
    /// # Errors
    ///
    /// Returns an error for a `frame` or command buffer that doesn't meet the above, for an effect that names
    /// missing textures, mip levels or entry points, and for shaders that don't compile. An error found after
    /// encoding started leaves the command buffer usable, with part of the effect encoded.
    pub fn encode(
        &mut self,
        effect: &BackdropEffect,
        frame: &ProtocolObject<dyn MTLTexture>,
        command_buffer: &ProtocolObject<dyn MTLCommandBuffer>,
    ) -> Result<()> {
        objc2::rc::autoreleasepool(|_| self.encode_in_pool(effect, frame, command_buffer))
    }

    fn encode_in_pool(
        &mut self,
        effect: &BackdropEffect,
        frame: &ProtocolObject<dyn MTLTexture>,
        command_buffer: &CommandBuffer,
    ) -> Result<()> {
        let device = frame.device();
        anyhow::ensure!(
            std::ptr::eq(&*device, &*command_buffer.device()),
            "the frame and the command buffer belong to different devices"
        );
        anyhow::ensure!(
            matches!(
                command_buffer.status(),
                MTLCommandBufferStatus::NotEnqueued | MTLCommandBufferStatus::Enqueued
            ),
            "the command buffer was already committed"
        );
        anyhow::ensure!(
            frame.textureType() == MTLTextureType::Type2D && frame.sampleCount() == 1,
            "the frame must be a 2D texture without multisampling"
        );
        anyhow::ensure!(!frame.isFramebufferOnly(), "the frame is framebuffer-only");
        anyhow::ensure!(
            frame.storageMode() != MTLStorageMode::Memoryless,
            "the frame uses memoryless storage"
        );
        let usage = frame.usage();
        anyhow::ensure!(
            usage == MTLTextureUsage::Unknown || usage.contains(MTLTextureUsage::RenderTarget),
            "the frame lacks render target usage"
        );
        let format = frame.pixelFormat();
        anyhow::ensure!(
            matches!(
                format,
                MTLPixelFormat::BGRA8Unorm
                    | MTLPixelFormat::BGRA8Unorm_sRGB
                    | MTLPixelFormat::RGBA8Unorm
                    | MTLPixelFormat::RGBA16Float
            ),
            "unsupported frame format {format:?}"
        );
        if !std::ptr::eq(&*device, &*self.device) {
            self.device = device;
            self.effects = Effects {
                used: Some(Vec::new()),
                ..Default::default()
            };
        }

        let job = Job {
            effect,
            clip: ContentMask {
                bounds: effect.bounds,
            },
        };
        self.effects.begin_frame_keeping(IDLE_ENCODES);
        // Fail before anything is encoded if the effect can't run.
        let result = self
            .effects
            .prepare(
                &self.device,
                command_buffer,
                frame,
                &effect.textures,
                &effect.steps,
            )
            .and_then(|()| {
                self.effects
                    .run_checked(&self.device, command_buffer, frame, &[job])
            });

        // Also after an error: the caller may still commit what was encoded.
        let mut used = self.effects.used.replace(Vec::new()).unwrap_or_default();
        if !used.is_empty() {
            used.push(Box::new(frame.retain()));
            let used = std::cell::Cell::new(Some(used));
            let block = RcBlock::new(move |_: ptr::NonNull<CommandBuffer>| {
                drop(used.take());
            });
            // SAFETY: Metal copies the block and calls it once, after the command buffer completes. The block only
            // drops references.
            unsafe {
                command_buffer.addCompletedHandler(RcBlock::as_ptr(&block));
            }
        }
        result
    }

    /// The number and total size in bytes of the intermediate textures kept for later calls.
    #[cfg(test)]
    pub(super) fn pooled(&self) -> (usize, u64) {
        self.effects.pooled()
    }

    #[cfg(test)]
    pub(super) fn stats(&self) -> EffectEncodeStats {
        self.effects.stats
    }

    #[cfg(test)]
    pub(super) fn reset_stats(&mut self) {
        self.effects.stats = EffectEncodeStats::default();
    }
}

impl Effects {
    #[cfg(test)]
    pub(super) fn pooled(&self) -> (usize, u64) {
        (self.pool.len(), self.pool.bytes())
    }

    /// Starts a frame of a scene, dropping temporary textures that the last frames didn't use.
    pub(super) fn begin_frame(&mut self) {
        self.begin_frame_keeping(IDLE_FRAMES);
    }

    /// Drops pooled temporary textures and dead cached images when a window stays hidden.
    pub(super) fn release_temporaries(&mut self) {
        self.pool.clear();
        self.upload_buffers.clear();
        self.release_dead_images();
    }

    fn begin_frame_keeping(&mut self, idle: u64) {
        if self.pool.is_empty() && self.upload_buffers.is_empty() && self.images.is_empty() {
            return;
        }
        self.pool.begin_frame(idle);
        self.upload_buffers.begin_frame(idle);
        self.release_dead_images();
    }

    fn release_dead_images(&mut self) {
        if self.images.is_empty() {
            return;
        }
        self.images.retain(|_, image| {
            if image
                .written_by
                .as_ref()
                .is_some_and(|writer| writer.status() == MTLCommandBufferStatus::Completed)
            {
                image.written_by = None;
            }
            image.owner.strong_count() > 0
        });
    }

    fn keep<T: Clone + 'static>(&mut self, object: &T) {
        if let Some(used) = &mut self.used {
            used.push(Box::new(object.clone()));
        }
    }

    /// Runs effects in order. An effect that can't be prepared is logged and left out.
    pub(super) fn run(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        jobs: &[Job<'_>],
    ) -> Result<()> {
        if frame.isFramebufferOnly() || frame.storageMode() == MTLStorageMode::Memoryless {
            log::error!("the frame can't be read, so backdrop effects are not drawn");
            return Ok(());
        }
        let mut ready: Option<Vec<Job<'_>>> = None;
        for (index, job) in jobs.iter().enumerate() {
            let effect = job.effect;
            match self.prepare(
                device,
                command_buffer,
                frame,
                &effect.textures,
                &effect.steps,
            ) {
                Ok(()) => {
                    if let Some(ready) = &mut ready {
                        ready.push(*job);
                    }
                }
                Err(error) => {
                    log::error!("skipping a backdrop effect: {error:#}");
                    if ready.is_none() {
                        ready = Some(jobs[..index].to_vec());
                    }
                }
            }
        }
        let ready = ready.as_deref().unwrap_or(jobs);
        self.run_checked(device, command_buffer, frame, ready)
    }

    /// Runs effects that [`Self::prepare`] accepted.
    fn run_checked(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        jobs: &[Job<'_>],
    ) -> Result<()> {
        let valid_jobs: Cow<'_, [Job<'_>]> = if jobs
            .iter()
            .all(|job| !has_invalid_bounds(job.effect.bounds))
        {
            Cow::Borrowed(jobs)
        } else {
            Cow::Owned(
                jobs.iter()
                    .copied()
                    .filter(|job| !has_invalid_bounds(job.effect.bounds))
                    .collect(),
            )
        };
        if valid_jobs.is_empty() {
            return Ok(());
        }
        self.pool.begin_run();
        let mut result = Ok(());
        // Two effects can share a pixel at an edge even if their bounds don't meet.
        let pixels = |job: &Job<'_>| {
            let bounds = job.effect.bounds;
            Bounds::from_corners(
                gpui::point(bounds.left().floor(), bounds.top().floor()),
                gpui::point(bounds.right().ceil(), bounds.bottom().ceil()),
            )
        };
        for group in effect_groups(&valid_jobs, |job, other| {
            pixels(job).intersects(&pixels(other)) || job.effect.shares_kept_image(other.effect)
        }) {
            result = self.run_group(device, command_buffer, frame, group);
            // Metal keeps the order of accesses to a texture, so the next group can use them again.
            self.pool.release_in_use();
            if result.is_err() {
                break;
            }
        }
        self.pool.end_run();
        result
    }

    /// Runs effects that don't overlap. Steps of the same kind share an encoder.
    fn run_group(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        group: &[Job<'_>],
    ) -> Result<()> {
        let mut readers = group
            .iter()
            .flat_map(|job| &job.effect.steps)
            .filter(|step| step.reads_frame())
            .peekable();
        // Offscreen passes can read the frame between render encoders. A draw reading
        // its own attachment still needs a copy, shared by the whole group.
        let reads_frame = readers.peek().is_some();
        let direct = reads_frame
            && readers.all(|step| step.target() != EffectTarget::Frame)
            && can_sample_frame(frame);
        let snapshot = (reads_frame && !direct)
            .then(|| {
                let size = [frame.width(), frame.height()];
                let format = frame.pixelFormat();
                self.acquire(PoolKey::Snapshot(size, format), || {
                    Ok(PooledTexture::new(new_texture(
                        device,
                        size,
                        1,
                        format,
                        MTLTextureUsage::ShaderRead,
                        MTLStorageMode::Private,
                    )?))
                })
            })
            .transpose()?;
        let snapshot_texture = snapshot.as_ref().map(|pooled| &*pooled.texture);
        let input = snapshot_texture.or(direct.then_some(frame));
        let mut runs = Vec::with_capacity(group.len());
        for job in group {
            runs.push(Run {
                job: *job,
                textures: self.allocate(device, &job.effect.textures, &job.effect.steps)?,
                next: 0,
                stale: snapshot.as_ref().map(|_| job.effect.bounds),
            });
        }
        while runs.iter().any(|run| run.step().is_some()) {
            if let Some(snapshot) = snapshot_texture {
                copy_stale_areas(command_buffer, frame, snapshot, &mut runs)?;
            }
            self.run_computes(device, command_buffer, input, &mut runs)?;
            self.run_offscreen_draws(device, command_buffer, input, &mut runs)?;
            self.run_frame_draws(device, command_buffer, frame, snapshot_texture, &mut runs)?;
        }
        Ok(())
    }

    fn acquire(
        &mut self,
        key: PoolKey,
        create: impl FnOnce() -> Result<PooledTexture>,
    ) -> Result<PooledTexture> {
        let texture = self.pool.acquire(key, || {}, create)?;
        self.keep(&texture.texture);
        Ok(texture)
    }

    fn allocate(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        descriptions: &[EffectTexture],
        steps: &[EffectStep],
    ) -> Result<Vec<PooledTexture>> {
        let create = |description| -> Result<PooledTexture> {
            Ok(PooledTexture::new(new_effect_texture(
                device,
                &description,
            )?))
        };
        let textures = self
            .pool
            .allocate_slots(descriptions, steps, || {}, create)?;
        if self.used.is_some() {
            for texture in &textures {
                self.keep(&texture.texture);
            }
        }
        Ok(textures)
    }

    /// Builds the pipelines and images that `steps` need.
    ///
    /// Every step and nested image is validated and compiled before any image uploads or encodes
    /// GPU work, so a failing effect leaves the command buffer untouched.
    fn prepare(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        textures: &[EffectTexture],
        steps: &[EffectStep],
    ) -> Result<()> {
        let has_images = self.prepare_pipelines(
            device,
            command_buffer,
            frame.pixelFormat(),
            textures,
            steps,
            None,
        )?;
        if has_images {
            self.prepare_images(device, command_buffer, steps)?;
        }
        Ok(())
    }

    /// Validates `steps` and builds their shaders and pipelines without encoding any GPU work.
    /// Returns whether any step references an [`EffectBinding::Image`].
    fn prepare_pipelines(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame_format: MTLPixelFormat,
        textures: &[EffectTexture],
        steps: &[EffectStep],
        image_format: Option<EffectFormat>,
    ) -> Result<bool> {
        validate(textures, steps, image_format)?;
        if self.sampler.is_none() {
            let descriptor = MTLSamplerDescriptor::new();
            descriptor.setMinFilter(MTLSamplerMinMagFilter::Linear);
            descriptor.setMagFilter(MTLSamplerMinMagFilter::Linear);
            descriptor.setMipFilter(MTLSamplerMipFilter::Linear);
            descriptor.setSAddressMode(MTLSamplerAddressMode::ClampToEdge);
            descriptor.setTAddressMode(MTLSamplerAddressMode::ClampToEdge);
            self.sampler = device.newSamplerStateWithDescriptor(&descriptor);
        }
        let mut has_images = false;
        for step in steps {
            match step {
                EffectStep::Compute { shader, entry, .. } => {
                    self.ensure_compute_pipeline(device, shader, entry)?;
                }
                EffectStep::Draw {
                    shader,
                    vertex,
                    fragment,
                    blend,
                    target,
                    ..
                } => {
                    let format = match target {
                        EffectTarget::Frame => Some(frame_format),
                        EffectTarget::Texture { index, .. } => textures
                            .get(*index)
                            .map(|texture| pixel_format(texture.format)),
                        EffectTarget::Kept => step
                            .kept_image()
                            .map(|image| pixel_format(image.texture.format)),
                        EffectTarget::Image => image_format.map(pixel_format),
                    };
                    if let Some(format) = format {
                        self.ensure_draw_pipeline(
                            device, shader, vertex, fragment, *blend, format,
                        )?;
                    }
                }
                EffectStep::Program { .. } => {
                    anyhow::bail!("this renderer doesn't draw generated shaders")
                }
            }
            for binding in step.bindings() {
                if let EffectBinding::Image(image) = binding {
                    has_images = true;
                    self.prepare_image_pipelines(device, command_buffer, frame_format, image)?;
                }
            }
        }
        Ok(has_images)
    }

    fn prepare_image_pipelines(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame_format: MTLPixelFormat,
        image: &Rc<EffectImage>,
    ) -> Result<()> {
        if self
            .images
            .get(&Rc::as_ptr(image))
            .is_some_and(|cached| cached.readable_in(command_buffer))
        {
            return Ok(());
        }
        let description = &image.texture;
        description.validate(MAX_SIZE)?;
        match &image.contents {
            EffectContents::Pixels(pixels) => {
                let [width, height] = description.size;
                let bytes_per_row = width as usize * description.format.bytes_per_texel() as usize;
                anyhow::ensure!(
                    width > 0 && pixels.len() == bytes_per_row * height as usize,
                    "an effect image has {} bytes, but its size is {width}x{height}",
                    pixels.len()
                );
            }
            EffectContents::Kept => {
                anyhow::ensure!(
                    description.mip_levels == 1,
                    "a kept image has one mip level"
                );
            }
            EffectContents::Steps { textures, steps } => {
                anyhow::ensure!(
                    steps.iter().all(|step| !step.reads_frame()
                        && !matches!(step.target(), EffectTarget::Frame | EffectTarget::Kept)),
                    "an effect image can't use the frame"
                );
                anyhow::ensure!(
                    steps.iter().all(|step| !matches!(
                        step.target(),
                        EffectTarget::Image if description.mip_levels != 1
                    )),
                    "steps can only write an effect image with one mip level"
                );
                self.prepare_pipelines(
                    device,
                    command_buffer,
                    frame_format,
                    textures,
                    steps,
                    Some(description.format),
                )?;
            }
        }
        Ok(())
    }

    fn prepare_images(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        steps: &[EffectStep],
    ) -> Result<()> {
        for step in steps {
            for binding in step.bindings() {
                if let EffectBinding::Image(image) = binding {
                    self.prepare_image(device, command_buffer, image)?;
                }
            }
        }
        Ok(())
    }

    fn prepare_image(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        image: &Rc<EffectImage>,
    ) -> Result<()> {
        let key = Rc::as_ptr(image);
        if self
            .images
            .get(&key)
            .is_some_and(|cached| cached.readable_in(command_buffer))
        {
            return Ok(());
        }
        let description = &image.texture;
        let written_by =
            matches!(image.contents, EffectContents::Steps { .. }).then(|| command_buffer.retain());
        let texture = match &image.contents {
            EffectContents::Pixels(pixels) => {
                let [width, height] = description.size;
                let bytes_per_row = width as usize * description.format.bytes_per_texel() as usize;
                anyhow::ensure!(
                    width > 0 && pixels.len() == bytes_per_row * height as usize,
                    "an effect image has {} bytes, but its size is {width}x{height}",
                    pixels.len()
                );
                let storage = if device.supportsFamily(MTLGPUFamily::Apple1) {
                    MTLStorageMode::Shared
                } else {
                    MTLStorageMode::Managed
                };
                let texture = new_texture(
                    device,
                    [width as usize, height as usize],
                    1,
                    pixel_format(description.format),
                    MTLTextureUsage::ShaderRead,
                    storage,
                )?;
                let region = MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: width as usize,
                        height: height as usize,
                        depth: 1,
                    },
                };
                // SAFETY: The length of `pixels` was checked against the region and the row length.
                unsafe {
                    texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                        region,
                        0,
                        ptr::NonNull::from(pixels.as_slice()).cast(),
                        bytes_per_row,
                    );
                }
                texture
            }
            EffectContents::Kept => new_effect_texture(device, description)?,
            EffectContents::Steps { textures, steps } => {
                self.prepare_images(device, command_buffer, steps)?;
                let texture = new_effect_texture(device, description)?;
                let scope = self.pool.push_scope();
                let result = self.allocate(device, textures, steps).and_then(|textures| {
                    steps.iter().try_for_each(|step| {
                        self.run_image_step(device, command_buffer, step, &textures, &texture)
                    })
                });
                self.pool.pop_scope(scope);
                result?;
                texture
            }
        };
        self.images.insert(
            key,
            CachedImage {
                owner: Rc::downgrade(image),
                texture,
                written_by,
            },
        );
        Ok(())
    }

    fn run_image_step(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        step: &EffectStep,
        textures: &[PooledTexture],
        image: &Texture,
    ) -> Result<()> {
        match step {
            EffectStep::Compute { .. } => {
                let encoder = command_buffer
                    .computeCommandEncoder()
                    .context("creating compute encoder")?;
                let mut state = ComputeEncoderState::default();
                let result = self.encode_compute(
                    device,
                    command_buffer,
                    &encoder,
                    step,
                    None,
                    textures,
                    Some(image),
                    &mut state,
                );
                encoder.endEncoding();
                result
            }
            EffectStep::Draw { .. } | EffectStep::Program { .. } => {
                self.draw_offscreen(device, command_buffer, step, None, textures, Some(image))
            }
        }
    }

    fn run_computes(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        snapshot: Option<&ProtocolObject<dyn MTLTexture>>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.step().is_some_and(|step| {
                matches!(step, EffectStep::Compute { .. })
                    && !(step.reads_frame() && run.stale.is_some())
            })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let encoder = command_buffer
            .computeCommandEncoder()
            .context("creating compute encoder")?;
        let mut state = ComputeEncoderState::default();
        let mut result = Ok(());
        'runs: for run in runs {
            while is_ready(run) {
                let Some(step) = run.step() else { break };
                result = self.encode_compute(
                    device,
                    command_buffer,
                    &encoder,
                    step,
                    snapshot,
                    &run.textures,
                    None,
                    &mut state,
                );
                if result.is_err() {
                    break 'runs;
                }
                run.next += 1;
            }
        }
        encoder.endEncoding();
        result
    }

    #[expect(clippy::too_many_arguments)]
    fn encode_compute(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        encoder: &ProtocolObject<dyn MTLComputeCommandEncoder>,
        step: &EffectStep,
        snapshot: Option<&ProtocolObject<dyn MTLTexture>>,
        textures: &[PooledTexture],
        image: Option<&Texture>,
        state: &mut ComputeEncoderState,
    ) -> Result<()> {
        let EffectStep::Compute {
            shader,
            entry,
            bindings,
            target,
            workgroups,
        } = step
        else {
            anyhow::bail!("not a compute step");
        };
        let key = (shader_key(shader), *entry);
        let stage = self
            .computes
            .entry(key)
            .or_insert_with(|| {
                compile_function(
                    &mut self.modules,
                    device,
                    shader,
                    entry,
                    MTLFunctionType::Kernel,
                )
                .and_then(|(function, info)| {
                    let state = device
                        .newComputePipelineStateWithFunction_error(&function)
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                    validate_compute_stage(
                        device,
                        &state,
                        info.workgroup_size,
                        &info.workgroup_memory,
                    )?;
                    Ok(ComputeStage {
                        pipeline: state,
                        workgroup_size: info.workgroup_size,
                        workgroup_memory: info.workgroup_memory,
                    })
                })
                .map_err(|error| format!("{}: {entry}: {error:#}", shader.label))
            })
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let pipeline_ptr: *const ProtocolObject<dyn MTLComputePipelineState> = &*stage.pipeline;
        if state.pipeline != Some(pipeline_ptr) {
            if let Some(used) = &mut self.used {
                used.push(Box::new(stage.pipeline.clone()));
            }
            encoder.setComputePipelineState(&stage.pipeline);
            #[cfg(test)]
            {
                self.stats.compute_pipeline_binds += 1;
            }
            for slot in stage.workgroup_memory.len()..state.bound_threadgroup_slots {
                // SAFETY: Clearing trailing threadgroup slots from an earlier compute step on this
                // shared encoder frees their budget before dispatching a pipeline with fewer slots.
                unsafe {
                    encoder.setThreadgroupMemoryLength_atIndex(0, slot);
                }
            }
            for (slot, &length) in stage.workgroup_memory.iter().enumerate() {
                // SAFETY: `validate_compute_stage` checked that `slot < MAX_BINDINGS`, `length` is a
                // 16-byte-aligned multiple matching Naga's emitted `threadgroup` argument, and the
                // combined dynamic and static threadgroup memory fits `device.maxThreadgroupMemoryLength()`.
                unsafe {
                    encoder.setThreadgroupMemoryLength_atIndex(length, slot);
                }
            }
            state.bound_threadgroup_slots = stage.workgroup_memory.len();
            state.pipeline = Some(pipeline_ptr);
        }
        let workgroup_size = stage.workgroup_size;
        let mut resources = EffectResources {
            device,
            command_buffer,
            target: *target,
            snapshot,
            textures,
            image,
            images: &self.images,
            sampler: self.sampler.as_ref(),
            upload_buffers: &mut self.upload_buffers,
            used: &mut self.used,
            bound_samplers: &mut state.bound_samplers,
            bound_textures: &mut state.bound_textures,
            #[cfg(test)]
            stats: &mut self.stats,
        };
        for (slot, binding) in bindings.iter().enumerate() {
            bind_compute_resource(&mut resources, encoder, slot, binding)?;
        }
        encoder.dispatchThreadgroups_threadsPerThreadgroup(
            MTLSize {
                width: workgroups[0] as usize,
                height: workgroups[1] as usize,
                depth: 1,
            },
            MTLSize {
                width: workgroup_size[0] as usize,
                height: workgroup_size[1] as usize,
                depth: workgroup_size[2] as usize,
            },
        );
        Ok(())
    }

    fn run_offscreen_draws(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        snapshot: Option<&ProtocolObject<dyn MTLTexture>>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let mut active: Option<(
            Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>,
            *const ProtocolObject<dyn MTLTexture>,
            u32,
            DrawEncoderState,
        )> = None;
        let mut result = Ok(());
        'runs: for run in runs {
            while let Some(step) = run.step()
                && matches!(step, EffectStep::Draw { .. })
                && step.target() != EffectTarget::Frame
                && !(step.reads_frame() && run.stale.is_some())
            {
                let EffectStep::Draw { target, area, .. } = step else {
                    unreachable!()
                };
                let resolved = match target {
                    EffectTarget::Texture { index, mip } => run
                        .textures
                        .get(*index)
                        .context("no such effect texture")
                        .map(|pooled| (&pooled.texture, *mip, false)),
                    EffectTarget::Kept => step
                        .kept_image()
                        .and_then(|image| self.images.get(&Rc::as_ptr(image)))
                        .context("no kept image to draw to")
                        .map(|cached| (&cached.texture, 0, true)),
                    EffectTarget::Image => Err(anyhow::anyhow!("no image to draw to")),
                    EffectTarget::Frame => Err(anyhow::anyhow!("not an offscreen draw")),
                };
                let (texture, mip, retain_target) = match resolved {
                    Ok(value) => value,
                    Err(error) => {
                        result = Err(error);
                        break 'runs;
                    }
                };
                let size = [
                    (texture.width() >> mip).max(1) as u32,
                    (texture.height() >> mip).max(1) as u32,
                ];
                let scissor = match area {
                    Some(area) => checked_effect_scissor(*area, None, size[0], size[1]),
                    None => Some([0, 0, size[0], size[1]]),
                };
                let Some(scissor) = scissor else {
                    run.next += 1;
                    continue;
                };
                let target_ptr: *const ProtocolObject<dyn MTLTexture> = &**texture;
                let format = texture.pixelFormat();
                let can_reuse = active.as_ref().is_some_and(|(_, open_ptr, open_mip, _)| {
                    *open_ptr == target_ptr
                        && *open_mip == mip
                        && area.is_some()
                        && !step_reads_texture(
                            step,
                            target_ptr,
                            snapshot,
                            &run.textures,
                            &self.images,
                        )
                });
                if !can_reuse {
                    if let Some((previous, _, _, _)) = active.take() {
                        previous.endEncoding();
                    }
                    let owned_target = retain_target.then(|| texture.clone());
                    let encoder = match effect_render_encoder(
                        &mut self.render_pass_descriptor,
                        command_buffer,
                        texture,
                        mip,
                        area.is_none(),
                    ) {
                        Ok(encoder) => encoder,
                        Err(error) => {
                            result = Err(error);
                            break 'runs;
                        }
                    };
                    #[cfg(test)]
                    {
                        self.stats.offscreen_render_encoders += 1;
                    }
                    // Intermediate textures are already retained by `allocate`. Kept targets are
                    // render attachments that `step.resources()` does not bind, so retain them here
                    // for unretained command buffers.
                    if let Some(target_texture) = &owned_target {
                        self.keep(target_texture);
                    }
                    active = Some((encoder, target_ptr, mip, DrawEncoderState::default()));
                }
                let (encoder, _, _, state) = active.as_mut().expect("active offscreen encoder");
                result = self.encode_draw(
                    device,
                    command_buffer,
                    encoder,
                    step,
                    format,
                    scissor,
                    snapshot,
                    &run.textures,
                    None,
                    state,
                );
                if result.is_err() {
                    break 'runs;
                }
                run.next += 1;
            }
        }
        if let Some((encoder, _, _, _)) = active {
            encoder.endEncoding();
        }
        result
    }

    fn draw_offscreen(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        step: &EffectStep,
        snapshot: Option<&ProtocolObject<dyn MTLTexture>>,
        textures: &[PooledTexture],
        image: Option<&Texture>,
    ) -> Result<()> {
        let EffectStep::Draw { target, area, .. } = step else {
            anyhow::bail!("not a draw");
        };
        let (texture, mip, retain_target) = match target {
            EffectTarget::Texture { index, mip } => (
                &textures
                    .get(*index)
                    .context("no such effect texture")?
                    .texture,
                *mip,
                false,
            ),
            EffectTarget::Kept => (
                &step
                    .kept_image()
                    .and_then(|image| self.images.get(&Rc::as_ptr(image)))
                    .context("no kept image to draw to")?
                    .texture,
                0,
                true,
            ),
            EffectTarget::Image => (image.context("no image to draw to")?, 0, true),
            EffectTarget::Frame => anyhow::bail!("not an offscreen draw"),
        };
        let size = [
            (texture.width() >> mip).max(1) as u32,
            (texture.height() >> mip).max(1) as u32,
        ];
        let scissor = match area {
            Some(area) => checked_effect_scissor(*area, None, size[0], size[1]),
            None => Some([0, 0, size[0], size[1]]),
        };
        let Some(scissor) = scissor else {
            return Ok(());
        };
        let owned_target = retain_target.then(|| texture.clone());
        let format = texture.pixelFormat();
        let encoder = effect_render_encoder(
            &mut self.render_pass_descriptor,
            command_buffer,
            texture,
            mip,
            area.is_none(),
        )?;
        #[cfg(test)]
        {
            self.stats.offscreen_render_encoders += 1;
        }
        // Intermediate textures are already retained by `allocate`. Kept and image targets are
        // render attachments that `step.resources()` does not bind, so retain them here for
        // unretained command buffers.
        if let Some(target_texture) = &owned_target {
            self.keep(target_texture);
        }
        let mut state = DrawEncoderState::default();
        let result = self.encode_draw(
            device,
            command_buffer,
            &encoder,
            step,
            format,
            scissor,
            snapshot,
            textures,
            image,
            &mut state,
        );
        encoder.endEncoding();
        result
    }

    fn run_frame_draws(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        frame: &ProtocolObject<dyn MTLTexture>,
        snapshot: Option<&ProtocolObject<dyn MTLTexture>>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.step().is_some_and(|step| {
                step.target() == EffectTarget::Frame && !(step.reads_frame() && run.stale.is_some())
            })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let mut encoder = None;
        let mut state = DrawEncoderState::default();
        let mut result = Ok(());
        'runs: for run in runs {
            while is_ready(run) {
                let Some(step) = run.step() else { break };
                let EffectStep::Draw {
                    area: Some(area), ..
                } = step
                else {
                    result = Err(anyhow::anyhow!(
                        "only draws with an area can target the frame"
                    ));
                    break 'runs;
                };
                let area = *area;
                let scissor = checked_effect_scissor(
                    area,
                    Some(&run.job.clip),
                    frame.width() as u32,
                    frame.height() as u32,
                );
                if let Some(scissor) = scissor {
                    let encoder = match &mut encoder {
                        Some(encoder) => encoder,
                        None => match effect_render_encoder(
                            &mut self.render_pass_descriptor,
                            command_buffer,
                            frame,
                            0,
                            false,
                        ) {
                            Ok(created) => encoder.insert(created),
                            Err(error) => {
                                result = Err(error);
                                break 'runs;
                            }
                        },
                    };
                    result = self.encode_draw(
                        device,
                        command_buffer,
                        encoder,
                        step,
                        frame.pixelFormat(),
                        scissor,
                        snapshot,
                        &run.textures,
                        None,
                        &mut state,
                    );
                    if result.is_err() {
                        break 'runs;
                    }
                    if snapshot.is_some() {
                        run.stale = Some(run.stale.map_or(area, |stale| stale.union(&area)));
                    }
                }
                run.next += 1;
            }
        }
        if let Some(encoder) = encoder {
            encoder.endEncoding();
        }
        result
    }

    #[expect(clippy::too_many_arguments)]
    fn encode_draw(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        command_buffer: &CommandBuffer,
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        step: &EffectStep,
        format: MTLPixelFormat,
        scissor: [u32; 4],
        snapshot: Option<&ProtocolObject<dyn MTLTexture>>,
        textures: &[PooledTexture],
        image: Option<&Texture>,
        state: &mut DrawEncoderState,
    ) -> Result<()> {
        let EffectStep::Draw {
            shader,
            vertex,
            fragment,
            target,
            blend,
            vertices,
            ..
        } = step
        else {
            anyhow::bail!("not a draw");
        };
        let key = (shader_key(shader), *vertex, *fragment, *blend, format);
        let stage = self
            .draws
            .entry(key)
            .or_insert_with(|| {
                Self::new_draw_pipeline(
                    &mut self.modules,
                    device,
                    shader,
                    vertex,
                    fragment,
                    *blend,
                    format,
                )
                .map_err(|error| format!("{}: {fragment}: {error:#}", shader.label))
            })
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let pipeline_ptr: *const ProtocolObject<dyn MTLRenderPipelineState> = &*stage.pipeline;
        if state.pipeline != Some(pipeline_ptr) {
            if let Some(used) = &mut self.used {
                used.push(Box::new(stage.pipeline.clone()));
            }
            encoder.setRenderPipelineState(&stage.pipeline);
            #[cfg(test)]
            {
                self.stats.draw_pipeline_binds += 1;
            }
            state.pipeline = Some(pipeline_ptr);
        }
        if state.scissor != Some(scissor) {
            let [x, y, width, height] = scissor;
            encoder.setScissorRect(MTLScissorRect {
                x: x as usize,
                y: y as usize,
                width: width as usize,
                height: height as usize,
            });
            state.scissor = Some(scissor);
        }
        let vertex_buffers = stage.vertex_buffers;
        let fragment_buffers = stage.fragment_buffers;
        let mut resources = EffectResources {
            device,
            command_buffer,
            target: *target,
            snapshot,
            textures,
            image,
            images: &self.images,
            sampler: self.sampler.as_ref(),
            upload_buffers: &mut self.upload_buffers,
            used: &mut self.used,
            bound_samplers: &mut state.bound_samplers,
            bound_textures: &mut state.bound_textures,
            #[cfg(test)]
            stats: &mut self.stats,
        };
        for (slot, binding) in step.resources().iter().enumerate() {
            bind_draw_resource(
                &mut resources,
                encoder,
                slot,
                binding,
                vertex_buffers,
                fragment_buffers,
            )?;
        }
        // SAFETY: The vertex shaders take no vertex buffers.
        unsafe {
            encoder.drawPrimitives_vertexStart_vertexCount(
                MTLPrimitiveType::TriangleStrip,
                vertices.start as usize,
                vertices.len(),
            );
        }
        Ok(())
    }

    fn ensure_compute_pipeline(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        shader: &EffectShader,
        entry: &'static str,
    ) -> Result<(ShaderKey, &'static str)> {
        let key = (shader_key(shader), entry);
        if let Some(cached) = self.computes.get(&key) {
            cached
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            return Ok(key);
        }
        let pipeline = compile_function(
            &mut self.modules,
            device,
            shader,
            entry,
            MTLFunctionType::Kernel,
        )
        .and_then(|(function, info)| {
            let state = device
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            validate_compute_stage(device, &state, info.workgroup_size, &info.workgroup_memory)?;
            Ok(ComputeStage {
                pipeline: state,
                workgroup_size: info.workgroup_size,
                workgroup_memory: info.workgroup_memory,
            })
        })
        .map_err(|error| format!("{}: {entry}: {error:#}", shader.label));
        let ok = pipeline
            .as_ref()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("{error}"));
        self.computes.insert(key, pipeline);
        ok?;
        Ok(key)
    }

    fn ensure_draw_pipeline(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        shader: &EffectShader,
        vertex: &'static str,
        fragment: &'static str,
        blend: EffectBlend,
        format: MTLPixelFormat,
    ) -> Result<DrawKey> {
        let key = (shader_key(shader), vertex, fragment, blend, format);
        if let Some(cached) = self.draws.get(&key) {
            cached
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            return Ok(key);
        }
        let pipeline = Self::new_draw_pipeline(
            &mut self.modules,
            device,
            shader,
            vertex,
            fragment,
            blend,
            format,
        )
        .map_err(|error| format!("{}: {fragment}: {error:#}", shader.label));
        let ok = pipeline
            .as_ref()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("{error}"));
        self.draws.insert(key, pipeline);
        ok?;
        Ok(key)
    }

    fn new_draw_pipeline(
        modules: &mut HashMap<ShaderKey, Result<Module, String>>,
        device: &ProtocolObject<dyn MTLDevice>,
        shader: &EffectShader,
        vertex: &str,
        fragment: &str,
        blend: EffectBlend,
        format: MTLPixelFormat,
    ) -> Result<DrawStage> {
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setLabel(Some(&NSString::from_str(fragment)));
        let (vertex_function, vertex_info) =
            compile_function(modules, device, shader, vertex, MTLFunctionType::Vertex)?;
        let (fragment_function, fragment_info) =
            compile_function(modules, device, shader, fragment, MTLFunctionType::Fragment)?;
        descriptor.setVertexFunction(Some(&vertex_function));
        descriptor.setFragmentFunction(Some(&fragment_function));
        // SAFETY: Index zero is within the color attachment array.
        let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setPixelFormat(format);
        if blend == EffectBlend::SourceOver {
            attachment.setBlendingEnabled(true);
            attachment.setSourceRGBBlendFactor(MTLBlendFactor::One);
            attachment.setSourceAlphaBlendFactor(MTLBlendFactor::One);
            attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        }
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(DrawStage {
            pipeline,
            vertex_buffers: vertex_info.used_buffers,
            fragment_buffers: fragment_info.used_buffers,
        })
    }
}

fn compile_function(
    modules: &mut HashMap<ShaderKey, Result<Module, String>>,
    device: &ProtocolObject<dyn MTLDevice>,
    shader: &EffectShader,
    entry: &str,
    kind: MTLFunctionType,
) -> Result<(
    Retained<ProtocolObject<dyn objc2_metal::MTLFunction>>,
    EntryPointInfo,
)> {
    let module = modules
        .entry(shader_key(shader))
        .or_insert_with(|| {
            compile(device, shader).map_err(|error| format!("{}: {error:#}", shader.label))
        })
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let info = module
        .entry_points
        .get(entry)
        .with_context(|| format!("no entry point {entry}"))?;
    let function = module
        .library
        .newFunctionWithName(&NSString::from_str(&info.name))
        .with_context(|| format!("no function {}", info.name))?;
    anyhow::ensure!(
        function.functionType() == kind,
        "{entry} is an entry point of another stage"
    );
    Ok((function, info.clone()))
}

fn step_reads_texture(
    step: &EffectStep,
    target_ptr: *const ProtocolObject<dyn MTLTexture>,
    snapshot: Option<&ProtocolObject<dyn MTLTexture>>,
    textures: &[PooledTexture],
    images: &HashMap<*const EffectImage, CachedImage>,
) -> bool {
    step.resources().iter().any(|binding| match binding {
        EffectBinding::Frame | EffectBinding::FramePixel => {
            snapshot.is_some_and(|tex| ptr::eq(tex, target_ptr))
        }
        EffectBinding::Texture(index) | EffectBinding::TextureMip(index, _) => textures
            .get(*index)
            .is_some_and(|pooled| ptr::eq(&*pooled.texture, target_ptr)),
        EffectBinding::Image(image) => images
            .get(&Rc::as_ptr(image))
            .is_some_and(|cached| ptr::eq(&*cached.texture, target_ptr)),
        EffectBinding::Target
        | EffectBinding::LinearSampler
        | EffectBinding::Uniform(_)
        | EffectBinding::Storage(_) => false,
    })
}

fn keep_if_needed<T: Clone + 'static>(used: &mut Option<Vec<Box<dyn Any>>>, object: &T) {
    if let Some(used) = used {
        used.push(Box::new(object.clone()));
    }
}

struct EffectResources<'a> {
    device: &'a ProtocolObject<dyn MTLDevice>,
    command_buffer: &'a CommandBuffer,
    target: EffectTarget,
    snapshot: Option<&'a ProtocolObject<dyn MTLTexture>>,
    textures: &'a [PooledTexture],
    image: Option<&'a Texture>,
    images: &'a HashMap<*const EffectImage, CachedImage>,
    sampler: Option<&'a Retained<ProtocolObject<dyn MTLSamplerState>>>,
    upload_buffers: &'a mut UploadBufferPool,
    used: &'a mut Option<Vec<Box<dyn Any>>>,
    bound_samplers: &'a mut u16,
    bound_textures: &'a mut [usize; MAX_BINDINGS],
    #[cfg(test)]
    stats: &'a mut EffectEncodeStats,
}

fn with_effect_texture(
    resources: &mut EffectResources<'_>,
    slot: usize,
    binding: &EffectBinding,
    bind: impl FnOnce(&ProtocolObject<dyn MTLTexture>),
) -> Result<()> {
    let EffectResources {
        target,
        snapshot,
        textures,
        image,
        images,
        used,
        bound_textures,
        #[cfg(test)]
        stats,
        device: _,
        command_buffer: _,
        sampler: _,
        upload_buffers: _,
        bound_samplers: _,
    } = resources;
    let mut did_bind = false;
    let bind_if_changed = |tex: &ProtocolObject<dyn MTLTexture>,
                           retain_for_used: Option<&Texture>| {
        let tex_ptr = ptr::from_ref(tex).cast::<()>() as usize;
        if let Some(bound_slot) = bound_textures.get_mut(slot) {
            if *bound_slot == tex_ptr {
                return;
            }
            *bound_slot = tex_ptr;
        }
        if used.is_some() {
            match retain_for_used {
                Some(owned) => keep_if_needed(used, owned),
                None => keep_if_needed(used, &tex.retain()),
            }
        }
        bind(tex);
        did_bind = true;
    };
    let texture = |index: usize| textures.get(index).context("no such effect texture");
    match binding {
        EffectBinding::Frame | EffectBinding::FramePixel => {
            let tex = snapshot.context("the frame isn't available")?;
            bind_if_changed(tex, None);
        }
        EffectBinding::Texture(index) => {
            let tex = &texture(*index)?.texture;
            bind_if_changed(tex, Some(tex));
        }
        EffectBinding::TextureMip(index, mip) => {
            texture(*index)?.with_mip_view(
                *mip,
                #[cfg(test)]
                stats,
                |view| {
                    bind_if_changed(view, Some(view));
                    Ok(())
                },
            )?;
        }
        EffectBinding::Image(image) => {
            let tex = &images
                .get(&Rc::as_ptr(image))
                .context("effect image wasn't prepared")?
                .texture;
            bind_if_changed(tex, Some(tex));
        }
        EffectBinding::Target => match *target {
            EffectTarget::Texture { index, mip } => {
                texture(index)?.with_mip_view(
                    mip,
                    #[cfg(test)]
                    stats,
                    |view| {
                        bind_if_changed(view, Some(view));
                        Ok(())
                    },
                )?;
            }
            EffectTarget::Image => {
                let tex = image.context("no image to draw to")?;
                bind_if_changed(tex, Some(tex));
            }
            EffectTarget::Frame | EffectTarget::Kept => {
                anyhow::bail!("only a compute step's target is a storage texture")
            }
        },
        EffectBinding::LinearSampler | EffectBinding::Uniform(_) | EffectBinding::Storage(_) => {
            unreachable!("not a texture binding")
        }
    }
    #[cfg(test)]
    if did_bind {
        stats.texture_binds += 1;
    }
    Ok(())
}

fn bind_compute_resource(
    resources: &mut EffectResources<'_>,
    encoder: &ProtocolObject<dyn MTLComputeCommandEncoder>,
    slot: usize,
    binding: &EffectBinding,
) -> Result<()> {
    match binding {
        EffectBinding::Frame
        | EffectBinding::FramePixel
        | EffectBinding::Texture(_)
        | EffectBinding::TextureMip(_, _)
        | EffectBinding::Image(_)
        | EffectBinding::Target => {
            with_effect_texture(resources, slot, binding, |texture| {
                // SAFETY: Naga assigned each resource the slot of its binding number, and the
                // shader's author declares the types that the step's bindings document.
                unsafe {
                    encoder.setTexture_atIndex(Some(texture), slot);
                }
            })?;
        }
        EffectBinding::LinearSampler => {
            let bit = 1u16 << slot;
            if (*resources.bound_samplers & bit) == 0 {
                let sampler = resources.sampler.context("creating effect sampler")?;
                keep_if_needed(resources.used, sampler);
                // SAFETY: Validated `slot < MAX_SAMPLERS` and matches Naga's sampler slot.
                unsafe {
                    encoder.setSamplerState_atIndex(Some(sampler), slot);
                }
                *resources.bound_samplers |= bit;
                #[cfg(test)]
                {
                    resources.stats.sampler_binds += 1;
                }
            }
        }
        EffectBinding::Uniform(values) | EffectBinding::Storage(values)
            if mem::size_of_val(&**values) <= INLINE_BYTES =>
        {
            // SAFETY: Metal copies the values before the call returns.
            unsafe {
                encoder.setBytes_length_atIndex(
                    ptr::NonNull::from(&**values).cast(),
                    mem::size_of_val(&**values),
                    slot,
                );
            }
            #[cfg(test)]
            {
                resources.stats.stage_buffer_binds += 1;
            }
        }
        EffectBinding::Uniform(values) | EffectBinding::Storage(values) => {
            let (buffer, offset) = resources.upload_buffers.upload(
                resources.device,
                resources.command_buffer,
                values,
                #[cfg(test)]
                resources.stats,
            )?;
            if resources.used.is_some() {
                keep_if_needed(resources.used, &buffer.retain());
            }
            // SAFETY: `offset` is 256-byte aligned and points to the copied values in the pooled buffer.
            unsafe {
                encoder.setBuffer_offset_atIndex(Some(buffer), offset, slot);
            }
            #[cfg(test)]
            {
                resources.stats.stage_buffer_binds += 1;
            }
        }
    }
    Ok(())
}

fn bind_draw_resource(
    resources: &mut EffectResources<'_>,
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    slot: usize,
    binding: &EffectBinding,
    vertex_buffers: u32,
    fragment_buffers: u32,
) -> Result<()> {
    match binding {
        EffectBinding::Frame
        | EffectBinding::FramePixel
        | EffectBinding::Texture(_)
        | EffectBinding::TextureMip(_, _)
        | EffectBinding::Image(_)
        | EffectBinding::Target => {
            with_effect_texture(resources, slot, binding, |texture| {
                // SAFETY: As for compute steps. Naga assigned each resource the slot of its binding number.
                unsafe {
                    encoder.setFragmentTexture_atIndex(Some(texture), slot);
                }
            })?;
        }
        EffectBinding::LinearSampler => {
            let bit = 1u16 << slot;
            if (*resources.bound_samplers & bit) == 0 {
                let sampler = resources.sampler.context("creating effect sampler")?;
                keep_if_needed(resources.used, sampler);
                // SAFETY: Validated `slot < MAX_SAMPLERS` and matches Naga's sampler slot.
                unsafe {
                    encoder.setFragmentSamplerState_atIndex(Some(sampler), slot);
                }
                *resources.bound_samplers |= bit;
                #[cfg(test)]
                {
                    resources.stats.sampler_binds += 1;
                }
            }
        }
        EffectBinding::Uniform(values) | EffectBinding::Storage(values)
            if mem::size_of_val(&**values) <= INLINE_BYTES =>
        {
            let bit = 1u32 << slot;
            let need_vertex = (vertex_buffers & bit) != 0;
            let need_fragment = (fragment_buffers & bit) != 0;
            let (bytes, length) = (
                ptr::NonNull::from(&**values).cast(),
                mem::size_of_val(&**values),
            );
            // SAFETY: Metal copies the values before each call returns; bitmasks match Naga's entry points.
            unsafe {
                if need_vertex {
                    encoder.setVertexBytes_length_atIndex(bytes, length, slot);
                    #[cfg(test)]
                    {
                        resources.stats.stage_buffer_binds += 1;
                    }
                }
                if need_fragment {
                    encoder.setFragmentBytes_length_atIndex(bytes, length, slot);
                    #[cfg(test)]
                    {
                        resources.stats.stage_buffer_binds += 1;
                    }
                }
            }
        }
        EffectBinding::Uniform(values) | EffectBinding::Storage(values) => {
            let bit = 1u32 << slot;
            let need_vertex = (vertex_buffers & bit) != 0;
            let need_fragment = (fragment_buffers & bit) != 0;
            if !need_vertex && !need_fragment {
                return Ok(());
            }
            let (buffer, offset) = resources.upload_buffers.upload(
                resources.device,
                resources.command_buffer,
                values,
                #[cfg(test)]
                resources.stats,
            )?;
            if resources.used.is_some() {
                keep_if_needed(resources.used, &buffer.retain());
            }
            // SAFETY: `offset` is 256-byte aligned and points to the copied values in the pooled buffer.
            unsafe {
                if need_vertex {
                    encoder.setVertexBuffer_offset_atIndex(Some(buffer), offset, slot);
                    #[cfg(test)]
                    {
                        resources.stats.stage_buffer_binds += 1;
                    }
                }
                if need_fragment {
                    encoder.setFragmentBuffer_offset_atIndex(Some(buffer), offset, slot);
                    #[cfg(test)]
                    {
                        resources.stats.stage_buffer_binds += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validates compute threadgroup dimensions and workgroup memory against the device and pipeline
/// before encoding so Metal never aborts on dispatch.
fn validate_compute_stage(
    device: &ProtocolObject<dyn MTLDevice>,
    pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
    workgroup_size: [u32; 3],
    workgroup_memory: &[usize],
) -> Result<()> {
    let max_threads = device.maxThreadsPerThreadgroup();
    let total_threads = u64::from(workgroup_size[0])
        .checked_mul(u64::from(workgroup_size[1]))
        .and_then(|threads| threads.checked_mul(u64::from(workgroup_size[2])))
        .context("compute workgroup size overflows")?;
    let max_total_threads = pipeline.maxTotalThreadsPerThreadgroup();
    anyhow::ensure!(
        workgroup_size[0] as usize <= max_threads.width
            && workgroup_size[1] as usize <= max_threads.height
            && workgroup_size[2] as usize <= max_threads.depth
            && total_threads > 0
            && total_threads <= max_total_threads as u64,
        "compute workgroup size {workgroup_size:?} exceeds threadgroup limit ({max_total_threads})",
    );
    anyhow::ensure!(
        workgroup_memory.len() <= MAX_BINDINGS,
        "compute shader uses {} workgroup memory slots, exceeding {MAX_BINDINGS}",
        workgroup_memory.len(),
    );
    let max_memory = device.maxThreadgroupMemoryLength();
    let total_memory = workgroup_memory
        .iter()
        .try_fold(pipeline.staticThreadgroupMemoryLength(), |acc, &bytes| {
            acc.checked_add(bytes)
        })
        .context("compute workgroup memory size overflows")?;
    anyhow::ensure!(
        total_memory <= max_memory,
        "compute shader needs {total_memory} bytes of workgroup memory, exceeding {max_memory}",
    );
    Ok(())
}

/// Translates WGSL to Metal's language and compiles it.
fn compile(device: &ProtocolObject<dyn MTLDevice>, shader: &EffectShader) -> Result<Module> {
    let source = shader.half_source.unwrap_or(shader.source);
    let (source, names) = translate(source)?;
    let library = device
        .newLibraryWithSource_options_error(&NSString::from_str(&source), None)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(Module {
        library,
        entry_points: names,
    })
}

fn translate(source: &str) -> Result<(String, HashMap<String, EntryPointInfo>)> {
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|error| anyhow::anyhow!("{}", error.emit_to_string(source)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::SHADER_FLOAT16,
    )
    .validate(&module)
    .map_err(|error| anyhow::anyhow!("{}", error.emit_to_string(source)))?;
    let resources = msl::EntryPointResources {
        resources: module
            .global_variables
            .iter()
            .filter_map(|(_, variable)| Some((variable.binding?, variable.ty)))
            .map(|(binding, ty)| {
                let slot = binding.binding as msl::Slot;
                let mut target = msl::BindTarget::default();
                match module.types[ty].inner {
                    naga::TypeInner::Image { .. } => target.texture = Some(slot),
                    naga::TypeInner::Sampler { .. } => {
                        target.sampler = Some(msl::BindSamplerTarget::Resource(slot))
                    }
                    _ => target.buffer = Some(slot),
                }
                (binding, target)
            })
            .collect(),
        immediates_buffer: None,
        // Nothing passes the sizes, so a shader that asks for them has to fail here instead of reading garbage.
        sizes_buffer: None,
    };
    let options = msl::Options {
        lang_version: (3, 0),
        per_entry_point_map: module
            .entry_points
            .iter()
            .map(|entry| (entry.name.clone(), resources.clone()))
            .collect(),
        fake_missing_bindings: false,
        zero_initialize_workgroup_memory: false,
        force_loop_bounding: false,
        emit_int_div_checks: false,
        ..Default::default()
    };
    let (source, translation) =
        msl::write_string(&module, &info, &options, &msl::PipelineOptions::default())?;
    let names = module
        .entry_points
        .iter()
        .zip(translation.entry_point_names)
        .enumerate()
        .map(|(entry_index, (entry, name))| {
            let entry_info = info.get_entry_point(entry_index);
            let mut used_buffers = 0u32;
            for (handle, var) in module.global_variables.iter() {
                if let Some(binding) = var.binding
                    && !entry_info[handle].is_empty()
                    && !matches!(
                        module.types[var.ty].inner,
                        naga::TypeInner::Image { .. } | naga::TypeInner::Sampler { .. }
                    )
                    && binding.binding < 32
                {
                    used_buffers |= 1u32 << binding.binding;
                }
            }
            let workgroup_memory = if entry.stage == naga::ShaderStage::Compute {
                module
                    .global_variables
                    .iter()
                    .filter(|&(handle, var)| {
                        var.space == naga::AddressSpace::WorkGroup && !entry_info[handle].is_empty()
                    })
                    .map(|(_, var)| {
                        let size = module.types[var.ty].inner.size(module.to_ctx());
                        usize::try_from(size)
                            .ok()
                            .and_then(|bytes| bytes.max(1).checked_next_multiple_of(16))
                            .context("compute workgroup memory size overflows")
                    })
                    .collect::<Result<Vec<usize>>>()?
            } else {
                Vec::new()
            };
            Ok((
                entry.name.clone(),
                EntryPointInfo {
                    name: name.map_err(|error| anyhow::anyhow!("{error}"))?,
                    workgroup_size: entry.workgroup_size,
                    workgroup_memory,
                    used_buffers,
                },
            ))
        })
        .collect::<Result<_>>()?;
    Ok((source, names))
}

fn has_invalid_bounds(bounds: Bounds<ScaledPixels>) -> bool {
    !bounds.origin.x.0.is_finite()
        || !bounds.origin.y.0.is_finite()
        || bounds.size.width.0.is_nan()
        || bounds.size.height.0.is_nan()
        || bounds.right().0.is_nan()
        || bounds.bottom().0.is_nan()
}

fn checked_effect_scissor(
    bounds: Bounds<ScaledPixels>,
    clip: Option<&ContentMask<ScaledPixels>>,
    width: u32,
    height: u32,
) -> Option<[u32; 4]> {
    if has_invalid_bounds(bounds) || clip.is_some_and(|clip| has_invalid_bounds(clip.bounds)) {
        return None;
    }
    effect_scissor(bounds, clip, width, height)
}

/// Sampling must expose the same channels and single mip as a copy of level zero.
fn can_sample_frame(frame: &ProtocolObject<dyn MTLTexture>) -> bool {
    let channels = frame.swizzle();
    frame.usage().contains(MTLTextureUsage::ShaderRead)
        && frame.mipmapLevelCount() == 1
        && frame.hazardTrackingMode() != MTLHazardTrackingMode::Untracked
        && channels.red == MTLTextureSwizzle::Red
        && channels.green == MTLTextureSwizzle::Green
        && channels.blue == MTLTextureSwizzle::Blue
        && channels.alpha == MTLTextureSwizzle::Alpha
}

fn copy_stale_areas(
    command_buffer: &CommandBuffer,
    frame: &ProtocolObject<dyn MTLTexture>,
    snapshot: &ProtocolObject<dyn MTLTexture>,
    runs: &mut [Run<'_>],
) -> Result<()> {
    let needs_copy = |run: &Run<'_>| {
        run.stale.is_some()
            && effect_steps_read_frame_before_write(&run.job.effect.steps[run.next..])
    };
    if !runs.iter().any(needs_copy) {
        return Ok(());
    }
    let encoder = command_buffer
        .blitCommandEncoder()
        .context("creating blit command encoder")?;
    for run in runs.iter_mut().filter(|run| needs_copy(run)) {
        let Some(area) = run.stale.take() else {
            continue;
        };
        let Some([x, y, width, height]) =
            checked_effect_scissor(area, None, frame.width() as u32, frame.height() as u32)
        else {
            continue;
        };
        let origin = MTLOrigin {
            x: x as usize,
            y: y as usize,
            z: 0,
        };
        // SAFETY: The area lies within both textures, which have the same size and format.
        unsafe {
            encoder.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                frame,
                0,
                0,
                origin,
                MTLSize {
                    width: width as usize,
                    height: height as usize,
                    depth: 1,
                },
                snapshot,
                0,
                0,
                origin,
            );
        }
    }
    encoder.endEncoding();
    Ok(())
}

/// Rejects what Metal would abort the process for, such as a missing mip level.
fn validate(
    textures: &[EffectTexture],
    steps: &[EffectStep],
    image_format: Option<EffectFormat>,
) -> Result<()> {
    for texture in textures {
        texture.validate(MAX_SIZE)?;
    }
    let level = |index: usize, mip: u32| {
        let texture = textures.get(index).context("no such effect texture")?;
        anyhow::ensure!(mip < texture.mip_levels, "no such mip level");
        anyhow::Ok(texture.format)
    };
    for step in steps {
        let bindings = step.bindings();
        anyhow::ensure!(bindings.len() <= MAX_BINDINGS, "too many bindings");
        for (slot, binding) in bindings.iter().enumerate() {
            anyhow::ensure!(
                slot < MAX_SAMPLERS || !matches!(binding, EffectBinding::LinearSampler),
                "a sampler can't be bound at {slot}"
            );
            match binding {
                EffectBinding::Texture(index) => {
                    level(*index, 0)?;
                }
                EffectBinding::TextureMip(index, mip) => {
                    level(*index, *mip)?;
                }
                EffectBinding::Uniform(values) | EffectBinding::Storage(values) => {
                    anyhow::ensure!(!values.is_empty(), "an empty buffer can't be bound")
                }
                EffectBinding::Target => anyhow::ensure!(
                    matches!(step, EffectStep::Compute { .. }),
                    "only a compute step's target is a storage texture"
                ),
                EffectBinding::Frame
                | EffectBinding::FramePixel
                | EffectBinding::Image(_)
                | EffectBinding::LinearSampler => {}
            }
        }
        let format = match step.target() {
            EffectTarget::Texture { index, mip } => Some(level(index, mip)?),
            EffectTarget::Image => {
                Some(image_format.context("only an effect image's steps can write an image")?)
            }
            EffectTarget::Kept => {
                let image = step
                    .kept_image()
                    .context("a kept draw's last binding is a kept image")?;
                Some(image.texture.format)
            }
            EffectTarget::Frame => None,
        };
        anyhow::ensure!(
            format != Some(EffectFormat::R8Unorm),
            "an R8Unorm texture can't be written by a step"
        );
        match step {
            EffectStep::Compute {
                target, workgroups, ..
            } => {
                anyhow::ensure!(
                    !matches!(target, EffectTarget::Frame | EffectTarget::Kept),
                    "a compute step can't write the frame or keep an image"
                );
                anyhow::ensure!(!workgroups.contains(&0), "a compute step needs workgroups");
            }
            EffectStep::Draw {
                target,
                area,
                vertices,
                ..
            } => {
                anyhow::ensure!(
                    *target != EffectTarget::Frame || area.is_some(),
                    "a draw to the frame needs an area"
                );
                anyhow::ensure!(!vertices.is_empty(), "a draw needs vertices");
            }
            EffectStep::Program { .. } => {
                anyhow::bail!("this renderer doesn't draw generated shaders")
            }
        }
    }
    Ok(())
}

fn effect_render_encoder(
    descriptor_slot: &mut Option<Retained<MTLRenderPassDescriptor>>,
    command_buffer: &CommandBuffer,
    target: &ProtocolObject<dyn MTLTexture>,
    mip: u32,
    clear: bool,
) -> Result<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>> {
    let descriptor = descriptor_slot.get_or_insert_with(MTLRenderPassDescriptor::new);
    // SAFETY: Index zero is within the color attachment array.
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setTexture(Some(target));
    attachment.setLevel(mip as usize);
    attachment.setStoreAction(MTLStoreAction::Store);
    attachment.setLoadAction(if clear {
        MTLLoadAction::Clear
    } else {
        MTLLoadAction::Load
    });
    if clear {
        attachment.setClearColor(MTLClearColor {
            red: 0.,
            green: 0.,
            blue: 0.,
            alpha: 0.,
        });
    }
    let encoder = command_buffer
        .renderCommandEncoderWithDescriptor(descriptor)
        .context("creating effect render encoder")?;
    attachment.setTexture(None);
    Ok(encoder)
}

fn mip_view(texture: &Texture, mip: u32) -> Result<Texture> {
    if texture.mipmapLevelCount() == 1 && mip == 0 {
        return Ok(texture.clone());
    }
    // SAFETY: The view keeps the texture's format and type, and Metal checks the level.
    unsafe {
        texture.newTextureViewWithPixelFormat_textureType_levels_slices(
            texture.pixelFormat(),
            texture.textureType(),
            NSRange::new(mip as usize, 1),
            NSRange::new(0, 1),
        )
    }
    .context("creating a view of a mip level")
}

fn pixel_format(format: EffectFormat) -> MTLPixelFormat {
    match format {
        EffectFormat::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
        EffectFormat::Rgba16Float => MTLPixelFormat::RGBA16Float,
        EffectFormat::R32Float => MTLPixelFormat::R32Float,
        EffectFormat::R8Unorm => MTLPixelFormat::R8Unorm,
    }
}

fn new_effect_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    description: &EffectTexture,
) -> Result<Texture> {
    let mut usage = MTLTextureUsage::ShaderRead | MTLTextureUsage::PixelFormatView;
    if description.format != EffectFormat::R8Unorm {
        usage |= MTLTextureUsage::ShaderWrite | MTLTextureUsage::RenderTarget;
    }
    new_texture(
        device,
        description.size.map(|side| side as usize),
        description.mip_levels as usize,
        pixel_format(description.format),
        usage,
        MTLStorageMode::Private,
    )
}

fn new_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    [width, height]: [usize; 2],
    mip_levels: usize,
    format: MTLPixelFormat,
    usage: MTLTextureUsage,
    storage: MTLStorageMode,
) -> Result<Texture> {
    let limit = MAX_SIZE as usize;
    anyhow::ensure!(
        (1..=limit).contains(&width) && (1..=limit).contains(&height) && mip_levels > 0,
        "invalid effect texture size {width}x{height}"
    );
    let descriptor = MTLTextureDescriptor::new();
    // SAFETY: The dimensions are positive and within the device's limits.
    unsafe {
        descriptor.setWidth(width);
        descriptor.setHeight(height);
        descriptor.setMipmapLevelCount(mip_levels);
    }
    descriptor.setPixelFormat(format);
    descriptor.setUsage(usage);
    descriptor.setStorageMode(storage);
    device
        .newTextureWithDescriptor(&descriptor)
        .context("allocating effect texture")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::test_effects;

    const SIZE: [u32; 2] = [64, 64];
    const AREA: [f32; 4] = [8., 8., 40., 40.];

    const FILL_TEXTURE: EffectShader = EffectShader {
        label: "test_fill_texture",
        source: "
            @group(0) @binding(0) var target_texture: texture_storage_2d<rgba8unorm, write>;

            @compute @workgroup_size(8, 8)
            fn fill(@builtin(global_invocation_id) id: vec3<u32>) {
                textureStore(target_texture, id.xy, vec4<f32>(1.0, 0.0, 0.0, 1.0));
            }
        ",
        half_source: None,
    };

    const SAMPLE_TEXTURE: EffectShader = EffectShader {
        label: "test_sample_texture",
        source: "
            @group(0) @binding(0) var source: texture_2d<f32>;

            @vertex
            fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
                return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
            }

            @fragment
            fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                return textureLoad(source, vec2<i32>(position.xy), 0);
            }
        ",
        half_source: None,
    };

    fn frame_texture(renderer: &MetalRenderer, storage: MTLStorageMode) -> Result<Texture> {
        new_texture(
            &renderer.device,
            [64, 64],
            1,
            MTLPixelFormat::BGRA8Unorm,
            MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget,
            storage,
        )
    }

    fn quad(x: f32, y: f32, width: f32, height: f32, color: gpui::Hsla) -> gpui::Quad {
        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(x), ScaledPixels(y)),
            size: gpui::size(ScaledPixels(width), ScaledPixels(height)),
        };
        gpui::Quad {
            bounds,
            content_mask: ContentMask { bounds },
            background: color.into(),
            ..Default::default()
        }
    }

    fn background() -> Scene {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        scene.insert_primitive(quad(16., 4., 16., 56., gpui::blue()));
        scene
    }

    fn effect_primitive(effect: BackdropEffect) -> gpui::PaintCustom {
        let clip = ContentMask {
            bounds: effect.bounds,
        };
        gpui::PaintCustom::backdrop_effect(Rc::new(effect), clip)
    }

    /// Draws `scene` into `frame`, then calls `after` in the same command buffer, and reads the pixels.
    fn draw(
        renderer: &mut MetalRenderer,
        scene: &mut Scene,
        frame: &Texture,
        after: impl FnOnce(&CommandBuffer) -> Result<()>,
    ) -> Result<Vec<u8>> {
        scene.finish();
        let command_buffer = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        renderer.encode_scene(
            scene,
            frame,
            gpui::size(DevicePixels(64), DevicePixels(64)),
            &command_buffer,
        )?;
        after(&command_buffer)?;
        read(renderer, &command_buffer, frame)
    }

    /// Commits `command_buffer` with a copy of `frame` at its end, and returns the pixels.
    fn read(
        renderer: &MetalRenderer,
        command_buffer: &CommandBuffer,
        frame: &Texture,
    ) -> Result<Vec<u8>> {
        // SAFETY: The buffer holds 64 rows of 64 BGRA pixels.
        let buffer = renderer
            .device
            .newBufferWithLength_options(64 * 64 * 4, MTLResourceOptions::StorageModeShared)
            .context("read buffer")?;
        let blit = command_buffer.blitCommandEncoder().context("blit")?;
        // SAFETY: The region is the whole texture and fits the buffer.
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage(
                frame,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: 64, height: 64, depth: 1 },
                &buffer,
                0,
                64 * 4,
                64 * 64 * 4,
            );
        }
        blit.endEncoding();
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        anyhow::ensure!(
            command_buffer.status() == MTLCommandBufferStatus::Completed,
            "{:?}",
            command_buffer.error()
        );
        // SAFETY: The GPU is done with the buffer, which has this length.
        Ok(unsafe {
            std::slice::from_raw_parts(buffer.contents().as_ptr().cast::<u8>(), 64 * 64 * 4)
        }
        .to_vec())
    }

    fn bgra(pixels: &[u8], x: usize, y: usize) -> &[u8] {
        &pixels[(y * 64 + x) * 4..][..4]
    }

    fn effects() -> [fn() -> BackdropEffect; 3] {
        [
            || test_effects::inversion(AREA, SIZE),
            || test_effects::channel_rotation(AREA, SIZE),
            || test_effects::image_over(test_effects::green_image(), AREA, SIZE),
        ]
    }

    #[test]
    fn an_effect_encoded_over_a_texture_equals_the_effect_in_a_scene() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let mut storages = vec![MTLStorageMode::Private];
        if renderer.is_apple_gpu {
            storages.push(MTLStorageMode::Shared);
        }
        for storage in storages {
            let mut encoder = EffectRenderer::new(&renderer.device);
            for effect in effects() {
                let frame = frame_texture(&renderer, storage)?;
                let mut scene = background();
                scene.insert_primitive(effect_primitive(effect()));
                let in_scene = draw(&mut renderer, &mut scene, &frame, |_| Ok(()))?;

                let frame = frame_texture(&renderer, storage)?;
                let over_texture = draw(&mut renderer, &mut background(), &frame, |commands| {
                    encoder.encode(&effect(), &frame, commands)
                })?;
                let plain = draw(&mut renderer, &mut background(), &frame, |_| Ok(()))?;
                assert!(in_scene != plain, "the effect drew nothing");
                assert!(in_scene == over_texture, "{storage:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_command_buffer_that_retains_nothing_can_run_an_effect() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let clear = draw(&mut renderer, &mut background(), &frame, |_| Ok(()))?;
        let command_buffer = renderer
            .command_queue
            .commandBufferWithUnretainedReferences()
            .context("command buffer")?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let image = test_effects::green_image();
        encoder.encode(
            &test_effects::image_over(image, AREA, SIZE),
            &frame,
            &command_buffer,
        )?;
        drop(encoder);
        let pixels = read(&renderer, &command_buffer, &frame)?;
        assert!(pixels != clear);
        assert_eq!(bgra(&pixels, 12, 12), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn an_image_whose_command_buffer_was_dropped_is_written_again() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let image = test_effects::green_image();
        let effect = test_effects::image_over(image, AREA, SIZE);
        let dropped = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        encoder.encode(&effect, &frame, &dropped)?;
        let pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&effect, &frame, commands)
        })?;
        assert_eq!(bgra(&pixels, 12, 12), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn snapshots_are_only_pooled_for_frame_readers() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);

        let image_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(
                &test_effects::image_over(test_effects::green_image(), AREA, SIZE),
                &frame,
                commands,
            )
        })?;
        assert_eq!(encoder.pooled().1, 0);
        assert_eq!(bgra(&image_pixels, 12, 12), [0, 255, 0, 255]);

        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(AREA[0]), ScaledPixels(AREA[1])),
            size: gpui::size(ScaledPixels(AREA[2]), ScaledPixels(AREA[3])),
        };
        let compute_draw = BackdropEffect {
            bounds,
            textures: vec![EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![
                EffectStep::Compute {
                    shader: FILL_TEXTURE,
                    entry: "fill",
                    bindings: vec![EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Draw {
                    shader: SAMPLE_TEXTURE,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds),
                },
            ],
        };
        let compute_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&compute_draw, &frame, commands)
        })?;
        assert_eq!(encoder.pooled().1, (64 * 64 * 4) as u64);
        assert_eq!(bgra(&compute_pixels, 12, 12), [0, 0, 255, 255]);

        let frame_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&test_effects::inversion(AREA, SIZE), &frame, commands)
        })?;
        assert!(encoder.pooled().1 >= (64 * 64 * 4 * 2) as u64);
        assert_ne!(frame_pixels, compute_pixels);
        Ok(())
    }

    #[test]
    fn offscreen_reads_see_the_latest_frame_with_and_without_a_snapshot() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let mut effect = test_effects::channel_rotation(AREA, SIZE);
        effect
            .steps
            .extend(test_effects::channel_rotation(AREA, SIZE).steps);
        let readable = frame_texture(&renderer, MTLStorageMode::Private)?;
        let direct = draw(&mut renderer, &mut background(), &readable, |commands| {
            encoder.encode(&effect, &readable, commands)
        })?;
        // Two channel rotations turn red into green. Only the intermediate is pooled.
        assert_eq!(bgra(&direct, 12, 12), [0, 255, 0, 255]);
        assert_eq!(encoder.pooled().0, 1);

        let target = new_texture(
            &renderer.device,
            [64, 64],
            1,
            MTLPixelFormat::BGRA8Unorm,
            MTLTextureUsage::RenderTarget,
            MTLStorageMode::Private,
        )?;
        let copied = draw(&mut renderer, &mut background(), &target, |commands| {
            encoder.encode(&effect, &target, commands)
        })?;
        assert_eq!(encoder.pooled().0, 2);
        assert_eq!(direct, copied);
        Ok(())
    }

    #[test]
    fn a_disjoint_compute_effect_reads_the_kept_image_an_earlier_effect_wrote() -> Result<()> {
        const READ_KEPT_COMPUTE: EffectShader = EffectShader {
            label: "read_kept_compute",
            half_source: None,
            source: "
                @group(0) @binding(0) var kept: texture_2d<f32>;
                @group(0) @binding(1) var out: texture_storage_2d<rgba8unorm, write>;
                @compute @workgroup_size(8, 8)
                fn copy(@builtin(global_invocation_id) id: vec3u) {
                    textureStore(out, vec2i(id.xy), textureLoad(kept, vec2i(8, 32), 0));
                }
            ",
        };
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let kept = test_effects::kept_image(SIZE);
        let area = |x: f32| Bounds {
            origin: gpui::point(ScaledPixels(x), ScaledPixels(0.)),
            size: gpui::size(ScaledPixels(16.), ScaledPixels(64.)),
        };
        let mut writer = test_effects::keep(kept.clone());
        writer.bounds = area(0.);
        if let Some(EffectStep::Draw {
            area: step_area, ..
        }) = writer.steps.first_mut()
        {
            *step_area = Some(area(0.));
        }
        let reader = BackdropEffect {
            bounds: area(48.),
            textures: vec![EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![
                EffectStep::Compute {
                    shader: READ_KEPT_COMPUTE,
                    entry: "copy",
                    bindings: vec![EffectBinding::Image(kept), EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Draw {
                    shader: SAMPLE_TEXTURE,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(area(48.)),
                },
            ],
        };
        let mut scene = background();
        scene.insert_primitive(effect_primitive(writer));
        scene.insert_primitive(effect_primitive(reader));
        let pixels = draw(&mut renderer, &mut scene, &frame, |_| Ok(()))?;
        // Red background inverted to cyan (BGRA = [255, 255, 0, 255]).
        assert_eq!(bgra(&pixels, 56, 32), [255, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn compute_steps_use_their_declared_workgroup_size() -> Result<()> {
        const FILL_16X16: EffectShader = EffectShader {
            label: "fill_16x16",
            half_source: None,
            source: "
                @group(0) @binding(0) var out: texture_storage_2d<rgba8unorm, write>;
                @compute @workgroup_size(16, 16)
                fn fill(@builtin(global_invocation_id) id: vec3<u32>) {
                    textureStore(out, vec2<i32>(id.xy), vec4<f32>(0.0, 1.0, 0.0, 1.0));
                }
            ",
        };
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
            size: gpui::size(ScaledPixels(64.), ScaledPixels(64.)),
        };
        let effect = BackdropEffect {
            bounds,
            textures: vec![EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![
                EffectStep::Compute {
                    shader: FILL_16X16,
                    entry: "fill",
                    bindings: vec![EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [4, 4],
                },
                EffectStep::Draw {
                    shader: SAMPLE_TEXTURE,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds),
                },
            ],
        };
        let mut scene = Scene::default();
        scene.insert_primitive(effect_primitive(effect));
        let pixels = draw(&mut renderer, &mut scene, &frame, |_| Ok(()))?;
        assert_eq!(bgra(&pixels, 48, 48), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn effects_sharing_a_rounded_edge_pixel_run_in_separate_groups() -> Result<()> {
        const FULL_INVERT: EffectShader = EffectShader {
            label: "full_invert",
            half_source: None,
            source: "
                @group(0) @binding(0) var frame: texture_2d<f32>;
                @vertex fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                    let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
                    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
                }
                @fragment fn to_blue(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                    return textureLoad(frame, vec2<i32>(position.xy), 0).gbra;
                }
                @fragment fn invert(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                    let color = textureLoad(frame, vec2<i32>(position.xy), 0);
                    return vec4<f32>(1.0 - color.rgb, color.a);
                }
            ",
        };
        let rect = |x: f32, width: f32| Bounds {
            origin: gpui::point(ScaledPixels(x), ScaledPixels(0.)),
            size: gpui::size(ScaledPixels(width), ScaledPixels(64.)),
        };
        let step_effect = |bounds, fragment| BackdropEffect {
            bounds,
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader: FULL_INVERT,
                vertex: "vertex",
                fragment,
                bindings: vec![EffectBinding::Frame],
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 0..4,
                area: Some(bounds),
            }],
        };
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        scene.insert_primitive(effect_primitive(step_effect(rect(0., 10.4), "to_blue")));
        scene.insert_primitive(effect_primitive(step_effect(rect(10.6, 10.), "invert")));
        let pixels = draw(&mut renderer, &mut scene, &frame, |_| Ok(()))?;
        // Pixel x=10 is scissored into both ([0, 11] and [10, 21]):
        // red -> blue (to_blue) -> yellow (invert), BGRA = [0, 255, 255, 255].
        assert_eq!(bgra(&pixels, 10, 32), [0, 255, 255, 255]);
        Ok(())
    }

    #[test]
    fn temporaries_are_reused_and_bounded() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let effect = |side: u32| {
            let mut effect = test_effects::channel_rotation(AREA, SIZE);
            effect.textures.push(EffectTexture {
                size: [side, side],
                format: EffectFormat::Rgba16Float,
                mip_levels: 1,
            });
            effect
        };
        let encode = |encoder: &mut EffectRenderer, side: u32| -> Result<()> {
            let command_buffer = renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")?;
            encoder.encode(&effect(side), &frame, &command_buffer)?;
            command_buffer.commit();
            Ok(())
        };
        for _ in 0..3 {
            for side in [32, 48, 64] {
                encode(&mut encoder, side)?;
            }
        }
        // The rotation's texture and one of each of the three sizes.
        assert_eq!(encoder.pooled().0, 4);

        // Each of these textures is 8 to 32 MiB; the current and previous encode's textures stay protected.
        for side in 0..40 {
            let dim = 1024 + side * 25;
            encode(&mut encoder, dim)?;
            let prev = if side > 0 { 1024 + (side - 1) * 25 } else { 0 };
            let recent_bytes =
                (u64::from(dim) * u64::from(dim) + u64::from(prev) * u64::from(prev)) * 8
                    + 64 * 64 * 4;
            assert!(
                encoder.pooled().1 <= gpui::EFFECT_POOL_BYTES.max(recent_bytes),
                "{:?}",
                encoder.pooled()
            );
        }
        for _ in 0..=IDLE_ENCODES {
            encode(&mut encoder, 32)?;
        }
        assert_eq!(encoder.pooled().0, 2);
        Ok(())
    }

    #[test]
    fn r8_unorm_is_read_only() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let texture = EffectTexture {
            size: SIZE,
            format: EffectFormat::R8Unorm,
            mip_levels: 1,
        };
        let pixels = Rc::new(EffectImage {
            texture,
            contents: EffectContents::Pixels(vec![128; 64 * 64]),
        });
        let mut effect = test_effects::channel_rotation(AREA, SIZE);
        effect.textures[0] = texture;
        let mut compute = effect.steps.remove(0);
        if let EffectStep::Compute { bindings, .. } = &mut compute {
            bindings[0] = EffectBinding::Image(pixels.clone());
        }
        let copy = test_effects::image_over(pixels, AREA, SIZE);
        let commands = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        for mut step in [compute, copy.steps[0].clone()] {
            let set_target = |step: &mut EffectStep, output| match step {
                EffectStep::Compute { target, .. }
                | EffectStep::Draw { target, .. }
                | EffectStep::Program { target, .. } => *target = output,
            };
            set_target(&mut step, EffectTarget::Texture { index: 0, mip: 0 });
            let write = BackdropEffect {
                bounds: effect.bounds,
                textures: vec![texture],
                steps: vec![step.clone()],
            };
            let error = encoder
                .encode(&write, &frame, &commands)
                .expect_err("R8Unorm texture write");
            assert!(error.to_string().contains("R8Unorm"), "{error:#}");

            set_target(&mut step, EffectTarget::Image);
            let image = Rc::new(EffectImage {
                texture,
                contents: EffectContents::Steps {
                    textures: Vec::new(),
                    steps: vec![step],
                },
            });
            let write = test_effects::image_over(image, AREA, SIZE);
            let error = encoder
                .encode(&write, &frame, &commands)
                .expect_err("R8Unorm image write");
            assert!(error.to_string().contains("R8Unorm"), "{error:#}");
        }

        effect.steps.extend(copy.steps);
        let result = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&effect, &frame, commands)
        })?;
        assert_eq!(bgra(&result, 20, 20), [0, 0, 128, 255]);
        let usage = new_effect_texture(&renderer.device, &texture)?.usage();
        assert!(!usage.intersects(MTLTextureUsage::ShaderWrite | MTLTextureUsage::RenderTarget));
        Ok(())
    }

    #[test]
    fn invalid_input_is_an_error() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let command_buffer = || {
            renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")
        };
        let effect = test_effects::inversion(AREA, SIZE);

        let committed = command_buffer()?;
        committed.commit();
        assert!(encoder.encode(&effect, &frame, &committed).is_err());

        let read_only = new_texture(
            &renderer.device,
            [64, 64],
            1,
            MTLPixelFormat::BGRA8Unorm,
            MTLTextureUsage::ShaderRead,
            MTLStorageMode::Private,
        )?;
        assert!(
            encoder
                .encode(&effect, &read_only, &*command_buffer()?)
                .is_err()
        );

        let broken: [fn(&mut BackdropEffect); 3] = [
            |effect| effect.textures[0].mip_levels = 8,
            |effect| effect.textures.clear(),
            |effect| {
                if let Some(EffectStep::Compute { entry, .. }) = effect.steps.first_mut() {
                    *entry = "missing";
                }
            },
        ];
        for break_it in broken {
            let mut effect = test_effects::channel_rotation(AREA, SIZE);
            break_it(&mut effect);
            assert!(
                encoder
                    .encode(&effect, &frame, &*command_buffer()?)
                    .is_err()
            );
        }

        // These would reach Metal as bindings that it rejects by aborting.
        let mut drawn_to_image = test_effects::inversion(AREA, SIZE);
        let mut computed_to_image = test_effects::channel_rotation(AREA, SIZE);
        for effect in [&mut drawn_to_image, &mut computed_to_image] {
            match effect.steps.first_mut() {
                Some(EffectStep::Compute { target, .. } | EffectStep::Draw { target, .. }) => {
                    *target = EffectTarget::Image
                }
                Some(EffectStep::Program { .. }) | None => anyhow::bail!("an effect without steps"),
            }
        }
        let mut many_samplers = test_effects::inversion(AREA, SIZE);
        if let Some(EffectStep::Draw { bindings, .. }) = many_samplers.steps.first_mut() {
            bindings.resize(17, EffectBinding::LinearSampler);
        }
        for (effect, reason) in [
            (drawn_to_image, "write an image"),
            (computed_to_image, "write an image"),
            (many_samplers, "sampler can't be bound at 16"),
        ] {
            let error = encoder
                .encode(&effect, &frame, &*command_buffer()?)
                .expect_err(reason);
            assert!(format!("{error:#}").contains(reason), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn an_effect_and_a_backdrop_blur_share_a_scene() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut scene = background();
        scene.insert_primitive(effect_primitive(test_effects::inversion(AREA, SIZE)));
        renderer.paint_backdrop(
            &mut scene,
            gpui::CustomPass {
                bounds: quad(0., 0., 64., 64., gpui::red()).bounds,
                content_mask: quad(0., 0., 64., 64., gpui::red()).content_mask,
                source: "#include <metal_stdlib>
                    using namespace metal;
                    struct Out { float4 position [[position]]; };
                    vertex Out test_vertex(uint id [[vertex_id]]) {
                        float2 corner = float2((id << 1) & 2, id & 2);
                        return {float4(corner * 2 - 1, 0, 1)};
                    }
                    fragment float4 test_fragment(Out in [[stage_in]]) { return float4(0); }",
                vertex: "test_vertex",
                fragment: "test_fragment",
                uniforms: &[0.],
                vertices: &[],
                vertex_count: 3,
            },
            BackdropBlur {
                sigma: 2.,
                linear: false,
            },
            None,
        )?;
        scene.insert_primitive(quad(40., 40., 8., 8., gpui::rgb(0x00ff00).into()));
        let pixels = draw(&mut renderer, &mut scene, &frame, |_| Ok(()))?;
        // Cyan where the effect inverted red, and the quad above both passes.
        assert_eq!(bgra(&pixels, 12, 12), [255, 255, 0, 255]);
        assert_eq!(bgra(&pixels, 44, 44), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn a_damaged_frame_with_an_effect_is_drawn_in_full() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let size = gpui::size(DevicePixels(64), DevicePixels(64));
        let scene = |color: gpui::Hsla| {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0., 0., 64., 64., color));
            scene.insert_primitive(effect_primitive(test_effects::inversion(AREA, SIZE)));
            scene.finish();
            scene
        };
        renderer
            .render_scene_damaged(&scene(gpui::red()), size, None)?
            .waitUntilCompleted();
        let damage = Bounds {
            origin: gpui::point(DevicePixels(0), DevicePixels(0)),
            size: gpui::size(DevicePixels(12), DevicePixels(12)),
        };
        renderer
            .render_scene_damaged(&scene(gpui::blue()), size, Some(damage))?
            .waitUntilCompleted();
        let damaged = renderer.read_headless_image()?;
        let full = renderer.render_scene_to_image(&scene(gpui::blue()), size)?;
        assert!(damaged == full);
        Ok(())
    }

    #[test]
    fn eight_small_effects_in_separate_command_buffers_stay_pooled() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let effect = |side: u32| {
            let mut effect = test_effects::channel_rotation(AREA, SIZE);
            effect.textures.push(EffectTexture {
                size: [side, side],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            });
            effect
        };
        let encode = |encoder: &mut EffectRenderer, side: u32| -> Result<()> {
            let cb = renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")?;
            encoder.encode(&effect(side), &frame, &cb)?;
            cb.commit();
            Ok(())
        };
        let sizes = [32, 40, 48, 56, 64, 72, 80, 88];
        for side in sizes {
            encode(&mut encoder, side)?;
        }
        // The rotation's texture plus all eight sizes stay pooled across separate command buffers.
        assert_eq!(encoder.pooled().0, 9);
        let mut ptrs_before: Vec<usize> = encoder
            .effects
            .pool
            .iter()
            .map(|p| Retained::as_ptr(&p.texture.texture) as *const () as usize)
            .collect();
        ptrs_before.sort_unstable();

        for _ in 0..3 {
            for side in sizes {
                encode(&mut encoder, side)?;
            }
        }
        assert_eq!(encoder.pooled().0, 9);
        let mut ptrs_after: Vec<usize> = encoder
            .effects
            .pool
            .iter()
            .map(|p| Retained::as_ptr(&p.texture.texture) as *const () as usize)
            .collect();
        ptrs_after.sort_unstable();
        assert_eq!(ptrs_before, ptrs_after);
        Ok(())
    }

    #[test]
    fn large_effects_over_pool_budget_do_not_evict_each_other() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let effect = |side: u32| {
            let mut effect = test_effects::channel_rotation(AREA, SIZE);
            effect.textures.push(EffectTexture {
                size: [side, side],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            });
            effect
        };
        let encode = |encoder: &mut EffectRenderer, side: u32| -> Result<()> {
            let cb = renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")?;
            encoder.encode(&effect(side), &frame, &cb)?;
            cb.commit();
            Ok(())
        };
        // Both together need more than EFFECT_POOL_BYTES, and an encode only protects the one before it.
        for sides in [vec![2400, 2500], vec![1800, 1900, 2000]] {
            let mut encoder = EffectRenderer::new(&renderer.device);
            let mut rounds = Vec::new();
            for _ in 0..5 {
                for &side in &sides {
                    encode(&mut encoder, side)?;
                }
                let pool = encoder.effects.pool.iter();
                let mut textures: Vec<_> = pool.map(|p| p.texture.texture.clone()).collect();
                textures.sort_unstable_by_key(Retained::as_ptr);
                rounds.push(textures);
            }
            // The rotation's texture and one of each size.
            assert_eq!(rounds[4].len(), 1 + sides.len());
            assert!(rounds[2..].iter().all(|textures| *textures == rounds[2]));
        }
        Ok(())
    }

    #[test]
    fn finished_textures_are_reused_within_an_effect() -> Result<()> {
        let mut effect = test_effects::inversion(AREA, SIZE);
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
        let aliases = gpui::effect_texture_aliases(&effect.textures, &effect.steps);
        assert_eq!(aliases.as_slice(), &[None, None, Some(0), Some(1)]);
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let cb = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        encoder.encode(&effect, &frame, &cb)?;
        cb.commit();
        // Slots 2 and 3 reuse slots 0 and 1, so only 2 intermediate textures are pooled.
        assert_eq!(encoder.pooled().0, 2);
        Ok(())
    }

    fn wait_until_released(weak: &objc2::rc::Weak<ProtocolObject<dyn MTLTexture>>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while objc2::rc::autoreleasepool(|_| weak.load().is_some()) {
            assert!(
                std::time::Instant::now() < deadline,
                "retained effect target texture was not released after command buffer completion"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn unretained_command_buffer_retains_kept_and_drawn_image_targets() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;

        let kept_command_buffer = renderer
            .command_queue
            .commandBufferWithUnretainedReferences()
            .context("command buffer")?;
        let kept_weak = objc2::rc::autoreleasepool(|_| -> Result<_> {
            let mut encoder = EffectRenderer::new(&renderer.device);
            let kept = test_effects::kept_image(SIZE);
            encoder.encode(
                &test_effects::keep(kept.clone()),
                &frame,
                &kept_command_buffer,
            )?;
            let weak =
                objc2::rc::Weak::from_retained(&encoder.effects.images[&Rc::as_ptr(&kept)].texture);
            drop(kept);
            drop(encoder);
            Ok(weak)
        })?;
        assert!(
            kept_weak.load().is_some(),
            "kept target texture was released before its unretained command buffer ran"
        );
        kept_command_buffer.commit();
        kept_command_buffer.waitUntilCompleted();
        assert_eq!(
            kept_command_buffer.status(),
            MTLCommandBufferStatus::Completed
        );
        wait_until_released(&kept_weak);

        // Dropping a kept image while the renderer stays alive (for example on a subsequent
        // frame) must also leave its texture alive until the earlier unretained command buffer
        // finishes.
        let live_command_buffer = renderer
            .command_queue
            .commandBufferWithUnretainedReferences()
            .context("command buffer")?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let live_kept_weak = objc2::rc::autoreleasepool(|_| -> Result<_> {
            let kept = test_effects::kept_image(SIZE);
            encoder.encode(
                &test_effects::keep(kept.clone()),
                &frame,
                &live_command_buffer,
            )?;
            let weak =
                objc2::rc::Weak::from_retained(&encoder.effects.images[&Rc::as_ptr(&kept)].texture);
            drop(kept);
            let next_cb = renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")?;
            encoder.encode(&test_effects::inversion(AREA, SIZE), &frame, &next_cb)?;
            Ok(weak)
        })?;
        assert!(
            live_kept_weak.load().is_some(),
            "evicted kept target texture was released before its unretained command buffer ran"
        );
        live_command_buffer.commit();
        live_command_buffer.waitUntilCompleted();
        assert_eq!(
            live_command_buffer.status(),
            MTLCommandBufferStatus::Completed
        );
        wait_until_released(&live_kept_weak);

        // An image drawn via `EffectTarget::Image` whose outer draw is clipped off-screen is still
        // written by an offscreen render pass on the unretained command buffer.
        let image_command_buffer = renderer
            .command_queue
            .commandBufferWithUnretainedReferences()
            .context("command buffer")?;
        let image_weak = objc2::rc::autoreleasepool(|_| -> Result<_> {
            let mut encoder = EffectRenderer::new(&renderer.device);
            let image = test_effects::green_image();
            let offscreen = test_effects::image_over(image.clone(), [128., 128., 16., 16.], SIZE);
            encoder.encode(&offscreen, &frame, &image_command_buffer)?;
            let weak = objc2::rc::Weak::from_retained(
                &encoder.effects.images[&Rc::as_ptr(&image)].texture,
            );
            drop(image);
            drop(encoder);
            Ok(weak)
        })?;
        assert!(
            image_weak.load().is_some(),
            "drawn EffectImage texture was released before its unretained command buffer ran"
        );
        image_command_buffer.commit();
        image_command_buffer.waitUntilCompleted();
        assert_eq!(
            image_command_buffer.status(),
            MTLCommandBufferStatus::Completed
        );
        wait_until_released(&image_weak);

        // A frame draw clipped completely outside the frame must not open a render pass on
        // `frame` without retaining it.
        let clipped_command_buffer = renderer
            .command_queue
            .commandBufferWithUnretainedReferences()
            .context("command buffer")?;
        objc2::rc::autoreleasepool(|_| -> Result<()> {
            let mut encoder = EffectRenderer::new(&renderer.device);
            let local_frame = frame_texture(&renderer, MTLStorageMode::Private)?;
            let pixels = Rc::new(EffectImage {
                texture: EffectTexture {
                    size: [4, 4],
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
                contents: EffectContents::Pixels(vec![255; 4 * 4 * 4]),
            });
            let clipped = test_effects::image_over(pixels, [128., 128., 16., 16.], SIZE);
            encoder.encode(&clipped, &local_frame, &clipped_command_buffer)?;
            drop(encoder);
            drop(local_frame);
            Ok(())
        })?;
        clipped_command_buffer.commit();
        clipped_command_buffer.waitUntilCompleted();
        assert_eq!(
            clipped_command_buffer.status(),
            MTLCommandBufferStatus::Completed
        );
        Ok(())
    }

    #[test]
    fn failing_effect_does_not_encode_or_cache_images_before_validation_completes() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let command_buffer = || {
            renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")
        };

        // 1. An `EffectImage` whose second step draws to `EffectTarget::Image` with a missing
        // entry point must fail before allocating or encoding step 0.
        let mut encoder = EffectRenderer::new(&renderer.device);
        let broken_image = Rc::new(EffectImage {
            texture: EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Steps {
                textures: vec![EffectTexture {
                    size: SIZE,
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                }],
                steps: vec![
                    EffectStep::Compute {
                        shader: FILL_TEXTURE,
                        entry: "fill",
                        bindings: vec![EffectBinding::Target],
                        target: EffectTarget::Texture { index: 0, mip: 0 },
                        workgroups: [8, 8],
                    },
                    EffectStep::Draw {
                        shader: SAMPLE_TEXTURE,
                        vertex: "vertex",
                        fragment: "missing",
                        bindings: vec![EffectBinding::Texture(0)],
                        target: EffectTarget::Image,
                        blend: EffectBlend::Replace,
                        vertices: 0..4,
                        area: None,
                    },
                ],
            },
        });
        let effect = test_effects::image_over(broken_image, AREA, SIZE);
        assert!(
            encoder
                .encode(&effect, &frame, &*command_buffer()?)
                .is_err()
        );
        assert_eq!(
            encoder.pooled().0,
            0,
            "broken image draw must not allocate temporary textures"
        );
        assert!(encoder.effects.images.is_empty());

        // 2. An outer effect whose second step has a missing entry point must fail before running
        // or caching step 0's `EffectContents::Steps` image.
        let mut encoder = EffectRenderer::new(&renderer.device);
        let image = test_effects::green_image();
        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(AREA[0]), ScaledPixels(AREA[1])),
            size: gpui::size(ScaledPixels(AREA[2]), ScaledPixels(AREA[3])),
        };
        let mut bad_second_step = test_effects::image_over(image.clone(), AREA, SIZE);
        bad_second_step.steps.push(EffectStep::Draw {
            shader: SAMPLE_TEXTURE,
            vertex: "vertex",
            fragment: "missing",
            bindings: vec![EffectBinding::Image(image)],
            target: EffectTarget::Frame,
            blend: EffectBlend::Replace,
            vertices: 0..4,
            area: Some(bounds),
        });
        assert!(
            encoder
                .encode(&bad_second_step, &frame, &*command_buffer()?)
                .is_err()
        );
        assert!(
            encoder.effects.images.is_empty(),
            "step 0 image must not be encoded or cached when a later step fails to prepare"
        );
        assert_eq!(encoder.pooled().0, 0);

        // 3. A nested `EffectImage` whose later step fails must not run or cache its earlier
        // nested `EffectContents::Steps` dependency either.
        let mut encoder = EffectRenderer::new(&renderer.device);
        let inner = test_effects::green_image();
        let outer_image = Rc::new(EffectImage {
            texture: EffectTexture {
                size: [4, 4],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Steps {
                textures: Vec::new(),
                steps: vec![
                    EffectStep::Draw {
                        shader: SAMPLE_TEXTURE,
                        vertex: "vertex",
                        fragment: "fragment",
                        bindings: vec![EffectBinding::Image(inner)],
                        target: EffectTarget::Image,
                        blend: EffectBlend::Replace,
                        vertices: 0..4,
                        area: None,
                    },
                    EffectStep::Draw {
                        shader: SAMPLE_TEXTURE,
                        vertex: "vertex",
                        fragment: "missing",
                        bindings: Vec::new(),
                        target: EffectTarget::Image,
                        blend: EffectBlend::Replace,
                        vertices: 0..4,
                        area: None,
                    },
                ],
            },
        });
        assert!(
            encoder
                .encode(
                    &test_effects::image_over(outer_image, AREA, SIZE),
                    &frame,
                    &*command_buffer()?,
                )
                .is_err()
        );
        assert!(encoder.effects.images.is_empty());

        // 4. A draw step binding `EffectBinding::Target` must be rejected during validation for
        // both frame and texture targets, before running earlier step images.
        for (target, textures) in [
            (EffectTarget::Frame, Vec::new()),
            (
                EffectTarget::Texture { index: 0, mip: 0 },
                vec![EffectTexture {
                    size: SIZE,
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                }],
            ),
        ] {
            let mut encoder = EffectRenderer::new(&renderer.device);
            let image = test_effects::green_image();
            let mut draw_binds_target = test_effects::image_over(image, AREA, SIZE);
            draw_binds_target.textures = textures;
            draw_binds_target.steps.push(EffectStep::Draw {
                shader: SAMPLE_TEXTURE,
                vertex: "vertex",
                fragment: "fragment",
                bindings: vec![EffectBinding::Target],
                target,
                blend: EffectBlend::Replace,
                vertices: 0..4,
                area: Some(bounds),
            });
            let error = encoder
                .encode(&draw_binds_target, &frame, &*command_buffer()?)
                .expect_err("draw step binding EffectBinding::Target");
            assert!(
                format!("{error:#}").contains("compute step"),
                "unexpected error: {error:#}"
            );
            assert!(
                encoder.effects.images.is_empty(),
                "step 0 image must not be encoded when a later draw binds EffectBinding::Target"
            );
        }
        Ok(())
    }

    #[test]
    fn clipped_offscreen_and_frame_draws_preserve_existing_pixels() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let plain = draw(&mut renderer, &mut background(), &frame, |_| Ok(()))?;

        let offscreen_frame_draw =
            test_effects::image_over(test_effects::green_image(), [128., 128., 16., 16.], SIZE);
        let after_clipped_frame = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&offscreen_frame_draw, &frame, commands)
        })?;
        assert_eq!(after_clipped_frame, plain);

        // An offscreen draw whose `area` is clipped outside its target must leave the target's
        // pixels intact (not clear them).
        let kept = test_effects::kept_image(SIZE);
        let mut clipped_kept_draw = test_effects::keep(kept.clone());
        if let Some(EffectStep::Draw { area, .. }) = clipped_kept_draw.steps.first_mut() {
            *area = Some(Bounds {
                origin: gpui::point(ScaledPixels(128.), ScaledPixels(128.)),
                size: gpui::size(ScaledPixels(16.), ScaledPixels(16.)),
            });
        }
        let pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&test_effects::keep(kept.clone()), &frame, commands)?;
            encoder.encode(&clipped_kept_draw, &frame, commands)?;
            encoder.encode(
                &test_effects::image_over(kept, AREA, SIZE),
                &frame,
                commands,
            )
        })?;
        assert_eq!(bgra(&pixels, 12, 12), [255, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn compute_steps_with_workgroup_memory_run_and_reset_shared_encoder_slots() -> Result<()> {
        // Two workgroup arrays (16 KiB + 16 KiB = 32 KiB) followed in the same shared compute
        // encoder by a single 24 KiB workgroup array: slot 1 must be cleared to 0 so Metal does
        // not sum 24 KiB + 16 KiB > 32 KiB on the second dispatch.
        const TWO_SLOTS_16K_EACH: EffectShader = EffectShader {
            label: "two_workgroup_slots",
            source: "
                @group(0) @binding(0) var out: texture_storage_2d<rgba8unorm, write>;
                var<workgroup> first: array<vec4<f32>, 1024>;
                var<workgroup> second: array<vec4<f32>, 1024>;

                @compute @workgroup_size(8, 8)
                fn fill(
                    @builtin(global_invocation_id) id: vec3<u32>,
                    @builtin(local_invocation_index) li: u32,
                ) {
                    first[li] = vec4<f32>(0.0, 1.0, 0.0, 0.0);
                    second[li] = vec4<f32>(0.0, 0.0, 1.0, 1.0);
                    workgroupBarrier();
                    let color = first[(li + 1u) % 64u] + second[(li + 7u) % 64u];
                    textureStore(out, vec2<i32>(id.xy), color);
                }
            ",
            half_source: None,
        };
        const ONE_SLOT_24K: EffectShader = EffectShader {
            label: "one_workgroup_slot_24k",
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var out: texture_storage_2d<rgba8unorm, write>;
                var<workgroup> scratch: array<vec4<f32>, 1536>;

                @compute @workgroup_size(8, 8)
                fn copy(
                    @builtin(global_invocation_id) id: vec3<u32>,
                    @builtin(local_invocation_index) li: u32,
                ) {
                    scratch[li] = textureLoad(src, vec2<i32>(id.xy), 0);
                    workgroupBarrier();
                    textureStore(out, vec2<i32>(id.xy), scratch[li]);
                }
            ",
            half_source: None,
        };

        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let bounds = Bounds {
            origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
            size: gpui::size(ScaledPixels(64.), ScaledPixels(64.)),
        };
        let effect = BackdropEffect {
            bounds,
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
                    shader: TWO_SLOTS_16K_EACH,
                    entry: "fill",
                    bindings: vec![EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Compute {
                    shader: ONE_SLOT_24K,
                    entry: "copy",
                    bindings: vec![EffectBinding::Texture(0), EffectBinding::Target],
                    target: EffectTarget::Texture { index: 1, mip: 0 },
                    workgroups: [8, 8],
                },
                EffectStep::Draw {
                    shader: SAMPLE_TEXTURE,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(1)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(bounds),
                },
            ],
        };
        let mut encoder = EffectRenderer::new(&renderer.device);
        let pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&effect, &frame, commands)
        })?;
        // RGBA (0, 1, 1, 1) -> BGRA [255, 255, 0, 255].
        assert_eq!(bgra(&pixels, 20, 20), [255, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn compute_steps_reject_excessive_workgroup_memory_and_limits() -> Result<()> {
        const TOO_MUCH_WORKGROUP_MEMORY: EffectShader = EffectShader {
            label: "too_much_workgroup_memory",
            source: "
                @group(0) @binding(0) var out: texture_storage_2d<rgba8unorm, write>;
                var<workgroup> big: array<vec4<f32>, 4096>;

                @compute @workgroup_size(8, 8)
                fn fill(
                    @builtin(global_invocation_id) id: vec3<u32>,
                    @builtin(local_invocation_index) li: u32,
                ) {
                    big[li] = vec4<f32>(1.0, 0.0, 0.0, 1.0);
                    workgroupBarrier();
                    textureStore(out, vec2<i32>(id.xy), big[li]);
                }
            ",
            half_source: None,
        };
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let effect = BackdropEffect {
            bounds: Bounds {
                origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
                size: gpui::size(ScaledPixels(64.), ScaledPixels(64.)),
            },
            textures: vec![EffectTexture {
                size: SIZE,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![EffectStep::Compute {
                shader: TOO_MUCH_WORKGROUP_MEMORY,
                entry: "fill",
                bindings: vec![EffectBinding::Target],
                target: EffectTarget::Texture { index: 0, mip: 0 },
                workgroups: [1, 1],
            }],
        };
        let commands = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        let error = encoder
            .encode(&effect, &frame, &commands)
            .expect_err("workgroup memory exceeding device limit must fail");
        assert!(error.to_string().contains("workgroup memory"), "{error:#}");

        // Directly verify threadgroup dimension, slot count, and memory overflow guards.
        let key =
            encoder
                .effects
                .ensure_compute_pipeline(&renderer.device, &FILL_TEXTURE, "fill")?;
        let stage = encoder.effects.computes[&key]
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let max_tg = renderer.device.maxThreadsPerThreadgroup();
        assert!(validate_compute_stage(&renderer.device, &stage.pipeline, [0, 1, 1], &[]).is_err());
        assert!(
            validate_compute_stage(
                &renderer.device,
                &stage.pipeline,
                [max_tg.width as u32 + 1, 1, 1],
                &[],
            )
            .is_err()
        );
        assert!(
            validate_compute_stage(
                &renderer.device,
                &stage.pipeline,
                [1, 1, max_tg.depth as u32 + 1],
                &[],
            )
            .is_err()
        );
        assert!(
            validate_compute_stage(
                &renderer.device,
                &stage.pipeline,
                [8, 8, 1],
                &[16; MAX_BINDINGS + 1],
            )
            .is_err()
        );
        assert!(
            validate_compute_stage(
                &renderer.device,
                &stage.pipeline,
                [8, 8, 1],
                &[usize::MAX, 16],
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn memoryless_frame_is_rejected() -> Result<()> {
        let renderer = MetalRenderer::new_headless(Default::default())?;
        let memoryless = new_texture(
            &renderer.device,
            [64, 64],
            1,
            MTLPixelFormat::BGRA8Unorm,
            MTLTextureUsage::RenderTarget,
            MTLStorageMode::Memoryless,
        )?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let effect = test_effects::image_over(test_effects::green_image(), AREA, SIZE);
        let commands = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        let error = encoder
            .encode(&effect, &memoryless, &commands)
            .expect_err("memoryless frame must be rejected before encoding");
        assert!(error.to_string().contains("memoryless"), "{error:#}");

        let job = Job {
            effect: &effect,
            clip: ContentMask {
                bounds: effect.bounds,
            },
        };
        encoder
            .effects
            .run(&renderer.device, &commands, &memoryless, &[job])?;
        Ok(())
    }

    #[test]
    fn shader_cache_distinguishes_half_source_and_prefix_slices() -> Result<()> {
        const RED_AND_EXTRA_WGSL: &str = "
            @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
                let c = vec2<f32>(f32(i & 1u), f32(i >> 1u));
                return vec4<f32>(c * 2.0 - 1.0, 0.0, 1.0);
            }
            @fragment fn fragment() -> @location(0) vec4<f32> {
                return vec4<f32>(1.0, 0.0, 0.0, 1.0);
            }
            @fragment fn green_fragment() -> @location(0) vec4<f32> {
                return vec4<f32>(0.0, 1.0, 0.0, 1.0);
            }
        ";
        const BLUE_WGSL: &str = "
            @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
                let c = vec2<f32>(f32(i & 1u), f32(i >> 1u));
                return vec4<f32>(c * 2.0 - 1.0, 0.0, 1.0);
            }
            @fragment fn fragment() -> @location(0) vec4<f32> {
                return vec4<f32>(0.0, 0.0, 1.0, 1.0);
            }
        ";
        // Prefix slice shares the exact `as_ptr()` with `RED_AND_EXTRA_WGSL` but omits `green_fragment`.
        let prefix_end = RED_AND_EXTRA_WGSL
            .find("@fragment fn green_fragment")
            .context("prefix split")?;
        let prefix_source = &RED_AND_EXTRA_WGSL[..prefix_end];
        assert_eq!(prefix_source.as_ptr(), RED_AND_EXTRA_WGSL.as_ptr());

        let shader_red = EffectShader {
            label: "shared_red",
            source: prefix_source,
            half_source: None,
        };
        let shader_blue = EffectShader {
            label: "shared_blue",
            source: prefix_source,
            half_source: Some(BLUE_WGSL),
        };
        let shader_green = EffectShader {
            label: "shared_green",
            source: RED_AND_EXTRA_WGSL,
            half_source: None,
        };

        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let mk_effect = |shader: EffectShader, fragment: &'static str| BackdropEffect {
            bounds: Bounds {
                origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
                size: gpui::size(ScaledPixels(64.), ScaledPixels(64.)),
            },
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader,
                vertex: "vertex",
                fragment,
                bindings: Vec::new(),
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 0..4,
                area: Some(Bounds {
                    origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
                    size: gpui::size(ScaledPixels(64.), ScaledPixels(64.)),
                }),
            }],
        };

        // Compile red first, then blue (same `source`, different `half_source`), then green
        // (same `as_ptr()`, longer slice with `green_fragment`).
        let blue_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&mk_effect(shader_red, "fragment"), &frame, commands)?;
            encoder.encode(&mk_effect(shader_blue, "fragment"), &frame, commands)
        })?;
        assert_eq!(bgra(&blue_pixels, 10, 10), [255, 0, 0, 255]);

        let green_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&mk_effect(shader_green, "green_fragment"), &frame, commands)
        })?;
        assert_eq!(bgra(&green_pixels, 10, 10), [0, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn non_finite_bounds_and_clips_do_not_draw_unclipped_or_read_stale_snapshot() -> Result<()> {
        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;
        let mut encoder = EffectRenderer::new(&renderer.device);
        let plain = draw(&mut renderer, &mut background(), &frame, |_| Ok(()))?;

        // `NaN` effect bounds in `EffectRenderer::encode` must leave the frame untouched.
        let mut nan_bounds_effect = test_effects::inversion(AREA, SIZE);
        nan_bounds_effect.bounds.origin.x = ScaledPixels(f32::NAN);
        let after_nan_bounds = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&nan_bounds_effect, &frame, commands)
        })?;
        assert_eq!(after_nan_bounds, plain);

        // `NaN` clip in a scene must not drop clipping and draw unclipped.
        let mut scene_nan_clip = background();
        scene_nan_clip.insert_primitive(gpui::PaintCustom::backdrop_effect(
            Rc::new(test_effects::inversion(AREA, SIZE)),
            ContentMask {
                bounds: Bounds {
                    origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
                    size: gpui::size(ScaledPixels(f32::NAN), ScaledPixels(64.)),
                },
            },
        ));
        let after_nan_clip = draw(&mut renderer, &mut scene_nan_clip, &frame, |_| Ok(()))?;
        assert_eq!(after_nan_clip, plain);

        // `NaN` effect bounds paired with a finite clip in a scene must not read an uncopied snapshot.
        let mut scene_nan_effect = background();
        scene_nan_effect.insert_primitive(gpui::PaintCustom::backdrop_effect(
            Rc::new(nan_bounds_effect),
            ContentMask {
                bounds: Bounds {
                    origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
                    size: gpui::size(ScaledPixels(64.), ScaledPixels(64.)),
                },
            },
        ));
        let after_scene_nan = draw(&mut renderer, &mut scene_nan_effect, &frame, |_| Ok(()))?;
        assert_eq!(after_scene_nan, plain);

        // `NaN` step area in an offscreen draw must leave the kept target untouched.
        let kept = test_effects::kept_image(SIZE);
        let mut nan_kept_draw = test_effects::keep(kept.clone());
        if let Some(EffectStep::Draw { area, .. }) = nan_kept_draw.steps.first_mut() {
            *area = Some(Bounds {
                origin: gpui::point(ScaledPixels(f32::NAN), ScaledPixels(0.)),
                size: gpui::size(ScaledPixels(64.), ScaledPixels(64.)),
            });
        }
        let kept_pixels = draw(&mut renderer, &mut background(), &frame, |commands| {
            encoder.encode(&test_effects::keep(kept.clone()), &frame, commands)?;
            encoder.encode(&nan_kept_draw, &frame, commands)?;
            encoder.encode(
                &test_effects::image_over(kept, AREA, SIZE),
                &frame,
                commands,
            )
        })?;
        assert_eq!(bgra(&kept_pixels, 12, 12), [255, 255, 0, 255]);
        Ok(())
    }

    #[test]
    fn effect_upload_buffers_mip_views_and_encoder_state_are_reused() -> Result<()> {
        const FILL_MIP_SHADER: EffectShader = EffectShader {
            label: "mip_storage_fill_test",
            half_source: None,
            source: "
                @group(0) @binding(0) var target_tex: texture_storage_2d<rgba8unorm, write>;
                @group(0) @binding(1) var<storage, read> table: array<vec4<f32>, 1028>;

                @compute @workgroup_size(4, 4)
                fn fill_mip(@builtin(global_invocation_id) id: vec3<u32>) {
                    let color = table[1024u];
                    textureStore(target_tex, vec2<i32>(id.xy), color);
                }
            ",
        };
        const DRAW_MIP_SHADER: EffectShader = EffectShader {
            label: "mip_storage_draw_test",
            half_source: None,
            source: "
                @group(0) @binding(0) var mip_source: texture_2d<f32>;
                @group(0) @binding(1) var linear_sampler: sampler;
                @group(0) @binding(2) var<uniform> tint: vec4<f32>;

                fn read_tint() -> vec4<f32> {
                    return tint;
                }

                @vertex
                fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                    let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
                    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
                }

                @fragment
                fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                    let sampled = textureSample(mip_source, linear_sampler, vec2<f32>(0.5, 0.5));
                    return sampled * read_tint();
                }
            ",
        };

        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;

        let make_group_scene = |color: [f32; 4], tint: [f32; 4]| {
            let mut large_table = vec![0.0f32; 4 * 1028];
            large_table[4 * 1024..4 * 1025].copy_from_slice(&color);
            let mut scene = Scene::default();
            for index in 0..4 {
                let x = (index * 16) as f32;
                let area = Bounds {
                    origin: gpui::point(ScaledPixels(x), ScaledPixels(0.)),
                    size: gpui::size(ScaledPixels(12.), ScaledPixels(12.)),
                };
                let effect = BackdropEffect {
                    bounds: area,
                    textures: vec![EffectTexture {
                        size: [16, 16],
                        format: EffectFormat::Rgba8Unorm,
                        mip_levels: 3,
                    }],
                    steps: vec![
                        EffectStep::Compute {
                            shader: FILL_MIP_SHADER,
                            entry: "fill_mip",
                            bindings: vec![
                                EffectBinding::Target,
                                EffectBinding::Storage(large_table.clone().into()),
                            ],
                            target: EffectTarget::Texture { index: 0, mip: 1 },
                            workgroups: [2, 2],
                        },
                        EffectStep::Draw {
                            shader: DRAW_MIP_SHADER,
                            vertex: "vs_main",
                            fragment: "fs_main",
                            bindings: vec![
                                EffectBinding::TextureMip(0, 1),
                                EffectBinding::LinearSampler,
                                EffectBinding::Uniform(tint.into()),
                            ],
                            target: EffectTarget::Frame,
                            blend: EffectBlend::Replace,
                            vertices: 0..4,
                            area: Some(area),
                        },
                    ],
                };
                scene.insert_primitive(effect_primitive(effect));
            }
            scene
        };

        // Warm frame: allocates pooled textures, mip views, and upload buffer(s).
        let mut warm = make_group_scene([1.0, 0.0, 0.0, 1.0], [1.0, 1.0, 1.0, 1.0]);
        let warm_pixels = draw(&mut renderer, &mut warm, &frame, |_| Ok(()))?;
        for index in 0..4 {
            assert_eq!(bgra(&warm_pixels, index * 16 + 4, 4), [0, 0, 255, 255]);
        }
        assert!(renderer.effects.stats.upload_buffer_allocations >= 1);
        assert_eq!(renderer.effects.stats.mip_view_creations, 4);

        // Steady-state frame with updated values: reuses pooled upload buffers, mip views,
        // shared compute/draw pipelines, sampler slot, and fragment-only uniform stage bind.
        renderer.effects.stats = EffectEncodeStats::default();
        let mut steady = make_group_scene([0.0, 1.0, 0.5, 1.0], [1.0, 0.5, 1.0, 1.0]);
        let steady_pixels = draw(&mut renderer, &mut steady, &frame, |_| Ok(()))?;
        let stats = renderer.effects.stats;
        assert_eq!(stats.upload_buffer_allocations, 0);
        assert_eq!(stats.mip_view_creations, 0);
        assert_eq!(stats.compute_pipeline_binds, 1);
        assert_eq!(stats.draw_pipeline_binds, 1);
        assert_eq!(stats.sampler_binds, 1);
        // 4 compute storage binds + 4 fragment-only draw uniform binds (not 8 vertex+fragment) = 8.
        assert_eq!(stats.stage_buffer_binds, 8);
        for index in 0..4 {
            let px = bgra(&steady_pixels, index * 16 + 4, 4);
            assert!(px[0].abs_diff(128) <= 1, "blue={}", px[0]);
            assert!(px[1].abs_diff(128) <= 1, "green={}", px[1]);
            assert_eq!(px[2], 0);
            assert_eq!(px[3], 255);
        }

        // An uncommitted abandoned command buffer must not pin its upload buffer forever.
        let mut standalone = EffectRenderer::new(&renderer.device);
        let single_effect = BackdropEffect {
            bounds: Bounds {
                origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
                size: gpui::size(ScaledPixels(12.), ScaledPixels(12.)),
            },
            textures: vec![EffectTexture {
                size: [16, 16],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![EffectStep::Compute {
                shader: FILL_MIP_SHADER,
                entry: "fill_mip",
                bindings: vec![
                    EffectBinding::Target,
                    EffectBinding::Storage(vec![1.0f32; 4 * 1028].into()),
                ],
                target: EffectTarget::Texture { index: 0, mip: 0 },
                workgroups: [2, 2],
            }],
        };
        objc2::rc::autoreleasepool(|_| -> Result<()> {
            let abandoned = renderer
                .command_queue
                .commandBuffer()
                .context("command buffer")?;
            standalone.encode(&single_effect, &frame, &abandoned)?;
            Ok(())
        })?;
        assert_eq!(standalone.stats().upload_buffer_allocations, 1);
        standalone.reset_stats();
        let next_cb = renderer
            .command_queue
            .commandBuffer()
            .context("command buffer")?;
        standalone.encode(&single_effect, &frame, &next_cb)?;
        next_cb.commit();
        next_cb.waitUntilCompleted();
        assert_eq!(standalone.stats().upload_buffer_allocations, 0);
        Ok(())
    }

    #[test]
    fn effect_deduplicates_shared_texture_bindings_and_batches_offscreen_draws() -> Result<()> {
        const SOLID_TINT_SHADER: EffectShader = EffectShader {
            label: "solid_tint_offscreen_batch",
            half_source: None,
            source: "
                @group(0) @binding(0) var<uniform> color: vec4<f32>;

                @vertex
                fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                    let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
                    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
                }

                @fragment
                fn fs_main() -> @location(0) vec4<f32> {
                    return color;
                }
            ",
        };
        const TINT_IMAGE_SHADER: EffectShader = EffectShader {
            label: "shared_image_dedup_draw",
            half_source: None,
            source: "
                @group(0) @binding(0) var img: texture_2d<f32>;
                @group(0) @binding(1) var samp: sampler;
                @group(0) @binding(2) var<uniform> tint: vec4<f32>;

                @vertex
                fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                    let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
                    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
                }

                @fragment
                fn fs_main() -> @location(0) vec4<f32> {
                    return textureSample(img, samp, vec2<f32>(0.5, 0.5)) * tint;
                }
            ",
        };

        let mut renderer = MetalRenderer::new_headless(Default::default())?;
        let frame = frame_texture(&renderer, MTLStorageMode::Private)?;

        // 1. Multiple disjoint effects sharing the same `EffectImage` in one shared frame draw
        // encoder must bind that image texture and sampler only once.
        let shared_image = test_effects::green_image();
        let mut shared_scene = Scene::default();
        for index in 0..4 {
            let area = Bounds {
                origin: gpui::point(ScaledPixels((index * 16) as f32), ScaledPixels(0.)),
                size: gpui::size(ScaledPixels(12.), ScaledPixels(12.)),
            };
            let effect = BackdropEffect {
                bounds: area,
                textures: Vec::new(),
                steps: vec![EffectStep::Draw {
                    shader: TINT_IMAGE_SHADER,
                    vertex: "vs_main",
                    fragment: "fs_main",
                    bindings: vec![
                        EffectBinding::Image(shared_image.clone()),
                        EffectBinding::LinearSampler,
                        EffectBinding::Uniform([1.0, 1.0, 1.0, 1.0].into()),
                    ],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(area),
                }],
            };
            shared_scene.insert_primitive(effect_primitive(effect));
        }
        // First frame populates `green_image` (1 draw) plus the 4 shared frame draws (1 pipeline,
        // 1 texture, 1 sampler bind total across all 4).
        renderer.effects.stats = EffectEncodeStats::default();
        let pixels = draw(&mut renderer, &mut shared_scene, &frame, |_| Ok(()))?;
        assert_eq!(renderer.effects.stats.texture_binds, 1);
        assert_eq!(renderer.effects.stats.sampler_binds, 1);
        assert_eq!(renderer.effects.stats.draw_pipeline_binds, 2);
        for index in 0..4 {
            assert_eq!(bgra(&pixels, index * 16 + 4, 4), [0, 255, 0, 255]);
        }
        // Steady-state frame reuses cached `green_image`, so only 1 draw pipeline bind occurs.
        renderer.effects.stats = EffectEncodeStats::default();
        let pixels = draw(&mut renderer, &mut shared_scene, &frame, |_| Ok(()))?;
        assert_eq!(renderer.effects.stats.texture_binds, 1);
        assert_eq!(renderer.effects.stats.sampler_binds, 1);
        assert_eq!(renderer.effects.stats.draw_pipeline_binds, 1);
        for index in 0..4 {
            assert_eq!(bgra(&pixels, index * 16 + 4, 4), [0, 255, 0, 255]);
        }

        // 2. Consecutive non-clearing offscreen draws targeting the same `(texture, mip)` must
        // share a single offscreen render command encoder and preserve both drawn regions.
        let full = Bounds {
            origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
            size: gpui::size(ScaledPixels(32.), ScaledPixels(32.)),
        };
        let left_half = Bounds {
            origin: gpui::point(ScaledPixels(0.), ScaledPixels(0.)),
            size: gpui::size(ScaledPixels(16.), ScaledPixels(32.)),
        };
        let right_half = Bounds {
            origin: gpui::point(ScaledPixels(16.), ScaledPixels(0.)),
            size: gpui::size(ScaledPixels(16.), ScaledPixels(32.)),
        };
        let batched_offscreen = BackdropEffect {
            bounds: full,
            textures: vec![EffectTexture {
                size: [32, 32],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![
                EffectStep::Draw {
                    shader: SOLID_TINT_SHADER,
                    vertex: "vs_main",
                    fragment: "fs_main",
                    bindings: vec![EffectBinding::Uniform([1.0, 0.0, 0.0, 1.0].into())],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(left_half),
                },
                EffectStep::Draw {
                    shader: SOLID_TINT_SHADER,
                    vertex: "vs_main",
                    fragment: "fs_main",
                    bindings: vec![EffectBinding::Uniform([0.0, 0.0, 1.0, 1.0].into())],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(right_half),
                },
                EffectStep::Draw {
                    shader: SAMPLE_TEXTURE,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(full),
                },
            ],
        };
        let mut offscreen_scene = Scene::default();
        offscreen_scene.insert_primitive(effect_primitive(batched_offscreen));
        renderer.effects.stats = EffectEncodeStats::default();
        let pixels = draw(&mut renderer, &mut offscreen_scene, &frame, |_| Ok(()))?;
        assert_eq!(renderer.effects.stats.offscreen_render_encoders, 1);
        // Left half red (BGRA [0, 0, 255, 255]), right half blue (BGRA [255, 0, 0, 255]).
        assert_eq!(bgra(&pixels, 6, 16), [0, 0, 255, 255]);
        assert_eq!(bgra(&pixels, 24, 16), [255, 0, 0, 255]);

        // 3. A subsequent clearing draw (`area: None`) to the same target must start a new
        // offscreen render encoder rather than merging into the prior pass.
        let clearing_second = BackdropEffect {
            bounds: full,
            textures: vec![EffectTexture {
                size: [32, 32],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![
                EffectStep::Draw {
                    shader: SOLID_TINT_SHADER,
                    vertex: "vs_main",
                    fragment: "fs_main",
                    bindings: vec![EffectBinding::Uniform([1.0, 0.0, 0.0, 1.0].into())],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(left_half),
                },
                EffectStep::Draw {
                    shader: SOLID_TINT_SHADER,
                    vertex: "vs_main",
                    fragment: "fs_main",
                    bindings: vec![EffectBinding::Uniform([0.0, 1.0, 0.0, 1.0].into())],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: None,
                },
                EffectStep::Draw {
                    shader: SAMPLE_TEXTURE,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: Some(full),
                },
            ],
        };
        let mut clearing_scene = Scene::default();
        clearing_scene.insert_primitive(effect_primitive(clearing_second));
        renderer.effects.stats = EffectEncodeStats::default();
        let pixels = draw(&mut renderer, &mut clearing_scene, &frame, |_| Ok(()))?;
        assert_eq!(renderer.effects.stats.offscreen_render_encoders, 2);
        assert_eq!(bgra(&pixels, 6, 16), [0, 255, 0, 255]);
        assert_eq!(bgra(&pixels, 24, 16), [0, 255, 0, 255]);
        Ok(())
    }
}
