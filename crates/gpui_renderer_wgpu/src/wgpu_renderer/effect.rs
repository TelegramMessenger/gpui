//! Runs [`gpui::BackdropEffect`]s: copies the frame below each effect, then runs its compute and draw steps.

use super::*;
use gpui::{
    BackdropEffect, EffectBinding, EffectBlend, EffectContents, EffectFormat, EffectImage,
    EffectPrograms, EffectSource, EffectStep, EffectTarget, EffectTexture, EffectTexturePool,
    PlacedEffect, effect_groups, effect_scissor, effect_steps_read_frame_before_write,
};
use std::rc::Weak;

/// How many frames that draw only a part of the window a temporary texture survives without being used.
const IDLE_FRAMES: u64 = 2;

/// The [`EffectSource::key`] of a shader.
type ShaderKey = usize;
type LayoutEntries = SmallVec<[wgpu::BindGroupLayoutEntry; 8]>;
type ResourceList = SmallVec<[Resource; 8]>;
type DrawKey = (
    ShaderKey,
    &'static str,
    &'static str,
    EffectBlend,
    wgpu::TextureFormat,
    Option<wgpu::TextureFormat>,
    LayoutEntries,
);
type ComputeKey = (ShaderKey, &'static str, LayoutEntries);

#[derive(Clone, PartialEq, Eq, Hash)]
enum PipelineKey {
    Draw(DrawKey),
    Compute(ComputeKey),
}

/// A pipeline that a step runs, with all that it takes to build it on any thread.
struct WantedPipeline {
    source: EffectSource,
    key: PipelineKey,
}

#[derive(Clone)]
enum Pipeline {
    Draw(wgpu::RenderPipeline, wgpu::BindGroupLayout),
    Compute(wgpu::ComputePipeline, wgpu::BindGroupLayout),
}

/// The shaders of effects that one device compiled, for all renderers that use it.
#[derive(Default)]
pub(super) struct EffectPipelines {
    modules: FxHashMap<ShaderKey, Result<wgpu::ShaderModule, String>>,
    draws: FxHashMap<DrawKey, Result<Pipeline, String>>,
    computes: FxHashMap<ComputeKey, Result<Pipeline, String>>,
    /// What another thread builds.
    building: FxHashSet<PipelineKey>,
    /// The programs whose addresses the other fields use.
    programs: EffectPrograms,
}

struct Upload {
    buffer: wgpu::Buffer,
    data: Vec<u8>,
    flushed: usize,
}

// The same buffer range can have different contents on the next frame.
// Only handles and ranges, not the values written there, identify the group.
#[derive(Default)]
struct TextureViews {
    all: Option<wgpu::TextureView>,
    mips: SmallVec<[Option<wgpu::TextureView>; 8]>,
}

#[derive(Default)]
struct EffectDrawState {
    pipeline: Option<wgpu::RenderPipeline>,
    scissor: Option<[u32; 4]>,
}

/// GPU objects for backdrop effects, reused across frames.
pub(super) struct Effects {
    /// Whether the device can run compute shaders that write textures.
    supported: bool,
    vertex_storage: bool,
    /// Whether another thread can build a pipeline while this one draws. OpenGL has one context for both.
    builds_in_background: bool,
    warned_unsupported: bool,
    warned_unreadable: bool,
    pipelines: Arc<Mutex<EffectPipelines>>,
    sampler: Option<wgpu::Sampler>,
    views: FxHashMap<wgpu::Texture, TextureViews>,
    groups: FxHashMap<wgpu::BindGroupLayout, FxHashMap<ResourceList, (wgpu::BindGroup, u64)>>,
    resource_scratch: ResourceList,
    uploads: Vec<Upload>,
    page: usize,
    alignment: usize,
    /// A copy of the frame. Only the parts below effects are kept up to date.
    snapshot: Option<wgpu::Texture>,
    #[cfg(test)]
    pub(super) dispatches: usize,
    #[cfg(test)]
    pub(super) bind_group_creations: usize,
    #[cfg(test)]
    pub(super) compute_pipeline_sets: usize,
    #[cfg(test)]
    pub(super) draw_pipeline_sets: usize,
    pub(super) pool: EffectTexturePool<EffectTexture, wgpu::Texture>,
    images: FxHashMap<*const EffectImage, CachedImage>,
}

struct CachedImage {
    owner: Weak<EffectImage>,
    texture: wgpu::Texture,
}

/// The frame that effects read and draw to.
pub(super) struct Frame<'a> {
    pub texture: &'a wgpu::Texture,
    pub view: &'a wgpu::TextureView,
    /// The formats of `view` and of the depth texture of the scene.
    pub formats: SceneFormats,
    /// The frame's size. The texture can be larger, and then the frame is in its top left corner.
    pub size: Size<DevicePixels>,
    /// The parts of the frame to redraw, which don't overlap. `None` stands for all of it.
    pub parts: &'a [Option<Scissor>],
}

/// The formats of the pass that draws the scene, which the last draws of an effect join.
#[derive(Clone, Copy)]
pub(super) struct SceneFormats {
    pub color: wgpu::TextureFormat,
    pub depth: wgpu::TextureFormat,
}

/// [`gpui::cover_effects_in_parts`] with the regions that this renderer cuts with.
pub(super) fn cover_reads(
    scene: &Scene,
    regions: &[Bounds<DevicePixels>],
    size: Size<DevicePixels>,
) -> SmallVec<[Bounds<DevicePixels>; MAX_DAMAGE_REGIONS]> {
    let regions = regions.iter().map(|region| gpui::DamageRegion {
        left: region.left().0,
        top: region.top().0,
        right: region.right().0,
        bottom: region.bottom().0,
    });
    let size = [size.width.0 as u32, size.height.0 as u32];
    let covered = gpui::cover_effects_in_parts(scene, regions, size);
    covered.into_iter().map(Bounds::from).collect()
}

/// The pixels in `scissor` that the effect may draw, or in the whole frame.
pub(super) fn effect_scissor_in(
    placed: &PlacedEffect,
    size: Size<DevicePixels>,
    scissor: Option<Scissor>,
) -> Option<[u32; 4]> {
    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    let drawn = effect_scissor(placed.effect.bounds, Some(&placed.clip), width, height)?;
    clip_scissor(drawn, scissor)
}

/// The part of a rectangle, given as x, y, width and height, that is in `scissor`.
pub(super) fn clip_scissor(
    [x, y, width, height]: [u32; 4],
    scissor: Option<Scissor>,
) -> Option<[u32; 4]> {
    let Some((clip_x, clip_y, clip_width, clip_height)) = scissor else {
        return Some([x, y, width, height]);
    };
    let (left, top) = (x.max(clip_x), y.max(clip_y));
    let right = (x + width).min(clip_x + clip_width);
    let bottom = (y + height).min(clip_y + clip_height);
    (left < right && top < bottom).then(|| [left, top, right - left, bottom - top])
}

/// Whether steps can sample a frame that is drawn in `view_format`, instead of a copy of it.
/// They place the frame by the size of the texture, so it has to fill all of it.
pub(super) fn can_sample(
    frame: &wgpu::Texture,
    view_format: wgpu::TextureFormat,
    size: Size<DevicePixels>,
) -> bool {
    frame.size() == texture_extent(size)
        && frame.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
        && !view_format.has_srgb_suffix()
}

fn texture_extent(size: Size<DevicePixels>) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: size.width.0 as u32,
        height: size.height.0 as u32,
        depth_or_array_layers: 1,
    }
}

/// Whether `effect` reads a copy of the frame. A step can't sample the frame while it draws to it.
pub(super) fn reads_copy(effect: &BackdropEffect, can_sample: bool) -> bool {
    effect
        .steps
        .iter()
        .any(|step| (!can_sample || step.target() == EffectTarget::Frame) && step.reads_frame())
}

/// Where the draws to the frame start that end `steps` and need no pass of their own. None of them reads what
/// another one draws, so they can begin the pass that draws the rest of the scene. A pass of their own would store
/// and load the whole frame once more, which costs the most on a GPU that draws in tiles.
fn last_draws(steps: &[EffectStep]) -> usize {
    let mut start = steps.len();
    for (index, step) in steps.iter().enumerate().rev() {
        if step.target() != EffectTarget::Frame {
            break;
        }
        start = index;
        if step.reads_frame() {
            break;
        }
    }
    start
}

/// The state of one effect while a group of effects runs.
pub(super) struct Run<'a> {
    placed: &'a PlacedEffect,
    /// The snapshot that the steps read. Without it, they read the frame itself.
    copied: Option<wgpu::TextureView>,
    pipelines: SmallVec<[Pipeline; 8]>,
    textures: Vec<wgpu::Texture>,
    step_uploads: SmallVec<[Resource; 16]>,
    step_upload_ranges: SmallVec<[Range<usize>; 8]>,
    next: usize,
    /// See [`last_draws`].
    last_draws: usize,
    /// The part of the frame that changed since it was last copied to the snapshot.
    stale: Option<Bounds<ScaledPixels>>,
}

impl Run<'_> {
    fn step(&self) -> Option<&EffectStep> {
        self.placed.effect.steps.get(self.next)
    }

    fn sources<'a>(&'a self, frame: &'a wgpu::TextureView) -> Sources<'a> {
        let uploads = self
            .step_upload_ranges
            .get(self.next)
            .map(|range| &self.step_uploads[range.clone()]);
        Sources {
            pipeline: &self.pipelines[self.next],
            textures: &self.textures,
            frame_input: Some(self.copied.as_ref().unwrap_or(frame)),
            samples_frame: self.copied.is_none(),
            image: None,
            uploads,
        }
    }

    fn waits_for_copy(&self, step: &EffectStep) -> bool {
        step.reads_frame() && self.stale.is_some()
    }

    /// Whether only the draws are left that [`Effects::finish`] adds to the pass of the scene.
    fn is_prepared(&self) -> bool {
        self.next >= self.last_draws && !self.step().is_some_and(|step| self.waits_for_copy(step))
    }
}

/// What a step's bindings can refer to.
struct Sources<'a> {
    pipeline: &'a Pipeline,
    textures: &'a [wgpu::Texture],
    frame_input: Option<&'a wgpu::TextureView>,
    /// Whether `frame_input` is the frame itself, whose view must not be kept.
    samples_frame: bool,
    /// The image that the steps belong to.
    image: Option<&'a wgpu::Texture>,
    /// Pre-uploaded uniform/storage resources for this step, in `step.resources()` order.
    uploads: Option<&'a [Resource]>,
}

#[derive(Clone, Eq, PartialEq, Hash)]
enum Resource {
    Texture(wgpu::TextureView),
    Sampler(wgpu::Sampler),
    Buffer(wgpu::Buffer, u64, u64),
}

/// Splits effects that follow each other into groups in which no effect reads what another draws.
pub(super) fn groups<'a, 'b>(
    effects: &'a [&'b PlacedEffect],
) -> impl Iterator<Item = &'a [&'b PlacedEffect]> {
    // Two effects can share a pixel at an edge even if their bounds don't meet.
    let pixels = |placed: &PlacedEffect| {
        let bounds = placed.effect.bounds;
        Bounds::from_corners(
            gpui::point(bounds.left().floor(), bounds.top().floor()),
            gpui::point(bounds.right().ceil(), bounds.bottom().ceil()),
        )
    };
    effect_groups(effects, move |placed, other| {
        pixels(placed).intersects(&pixels(other)) || placed.effect.shares_kept_image(&other.effect)
    })
}

impl Effects {
    pub(super) fn new(
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        pipelines: Arc<Mutex<EffectPipelines>>,
    ) -> Self {
        let flags = adapter.get_downlevel_capabilities().flags;
        let limits = device.limits();
        Self {
            // The limits are checked too because a WebGL2-limited device has no compute even if the adapter does.
            supported: flags.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
                && limits.max_compute_workgroups_per_dimension > 0
                && limits.max_storage_textures_per_shader_stage > 0,
            vertex_storage: flags.contains(wgpu::DownlevelFlags::VERTEX_STORAGE),
            builds_in_background: adapter.get_info().backend != wgpu::Backend::Gl,
            warned_unsupported: false,
            warned_unreadable: false,
            pipelines,
            sampler: None,
            views: Default::default(),
            groups: Default::default(),
            resource_scratch: ResourceList::new(),
            uploads: Vec::new(),
            page: 0,
            alignment: limits
                .min_uniform_buffer_offset_alignment
                .max(limits.min_storage_buffer_offset_alignment) as usize,
            snapshot: None,
            #[cfg(test)]
            dispatches: 0,
            #[cfg(test)]
            bind_group_creations: 0,
            #[cfg(test)]
            compute_pipeline_sets: 0,
            #[cfg(test)]
            draw_pipeline_sets: 0,
            pool: EffectTexturePool::default(),
            images: Default::default(),
        }
    }

    /// Whether effects can be drawn over a frame with `usage`.
    pub(super) fn supports(&self, usage: wgpu::TextureUsages) -> bool {
        self.supported && usage.contains(wgpu::TextureUsages::COPY_SRC)
    }

    /// Whether effects can be drawn over `frame`. Says why not, once.
    pub(super) fn usable(&mut self, frame: &wgpu::Texture) -> bool {
        if !self.supported {
            if !std::mem::replace(&mut self.warned_unsupported, true) {
                log::warn!("the GPU has no compute shaders, so backdrop effects are not drawn");
            }
            return false;
        }
        if !self.supports(frame.usage()) {
            if !std::mem::replace(&mut self.warned_unreadable, true) {
                log::error!("the frame can't be read, so backdrop effects are not drawn");
            }
            return false;
        }
        true
    }

    pub(super) fn begin_frame(
        &mut self,
        device: &wgpu::Device,
        has_effects: bool,
        frame_to_read: Option<(&wgpu::Texture, Size<DevicePixels>)>,
    ) {
        let previous_frame = self.pool.frame();
        self.resource_scratch.clear();
        self.groups.retain(|_, inner| {
            inner.retain(|_, (_, used)| has_effects && *used == previous_frame);
            !inner.is_empty()
        });
        self.uploads.retain_mut(|upload| {
            let used = !upload.data.is_empty();
            upload.data.clear();
            upload.flushed = 0;
            has_effects && used
        });
        self.page = 0;
        let mut evicted = self.pool.begin_frame(IDLE_FRAMES);
        let evicted_images = self.evict_dropped_images();
        self.pipelines.lock().release_programs();
        if !has_effects {
            evicted |= self.pool.trim_unprotected();
        }
        if let Some((frame, size)) = frame_to_read {
            self.ensure_snapshot(device, frame, texture_extent(size));
        } else if self.snapshot.take().is_some() {
            self.clear_views();
        }
        if !has_effects || evicted || evicted_images {
            self.clear_views();
        }
    }

    fn evict_dropped_images(&mut self) -> bool {
        let images_count = self.images.len();
        self.images
            .retain(|_, image| image.owner.strong_count() > 0);
        images_count != self.images.len()
    }

    fn clear_views(&mut self) {
        self.resource_scratch.clear();
        self.groups.clear();
        self.views.clear();
    }

    /// How many groups of effects ran so far.
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn runs(&self) -> u64 {
        self.pool.run()
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn cached_image_count(&self) -> usize {
        self.images.len()
    }

    /// Drops the temporary textures that the current frame didn't use. Only a frame that draws
    /// everything shows which ones are needed, but an idle window may not draw another one.
    pub(super) fn release_unused(&mut self) {
        if self.pool.release_unused() {
            self.clear_views();
        }
    }

    /// Drops the textures that are only needed while a frame is drawn.
    pub(super) fn release_temporaries(&mut self) {
        self.clear_views();
        self.uploads.clear();
        self.uploads.shrink_to_fit();
        self.pool.clear();
        self.snapshot = None;
        self.evict_dropped_images();
        self.pipelines.lock().release_programs();
    }

    /// Forgets the images, whose steps may sit in an encoder that was never submitted.
    pub(super) fn discard_images(&mut self) {
        self.pool.clear();
        self.clear_views();
        self.images.clear();
    }

    /// Runs effects that don't overlap, up to their last draws. Steps of the same kind share a pass.
    pub(super) fn run<'a>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        frame: &Frame<'_>,
        group: &[&'a PlacedEffect],
        staging: &mut StagingPool,
    ) -> Result<Vec<Run<'a>>> {
        self.pool.begin_run();
        let snapshot = self.snapshot.clone();
        let copied = snapshot.as_ref().map(|texture| self.view(texture, None));
        let can_sample = can_sample(frame.texture, frame.formats.color, frame.size);
        let mut runs = Vec::with_capacity(group.len());
        for placed in group {
            let effect = &placed.effect;
            let prepared = self
                .prepare(
                    device,
                    queue,
                    encoder,
                    frame.formats,
                    &effect.textures,
                    None,
                    &effect.steps,
                )
                .and_then(|pipelines| {
                    let (textures, next) = match self.pool.filtered(placed) {
                        Some(hit) => hit,
                        None => (self.allocate(device, &effect.textures, &effect.steps)?, 0),
                    };
                    let copied = copied.clone().filter(|_| reads_copy(effect, can_sample));
                    Ok(Run {
                        placed,
                        stale: copied.as_ref().map(|_| effect.bounds),
                        copied,
                        pipelines,
                        textures,
                        step_uploads: SmallVec::new(),
                        step_upload_ranges: SmallVec::new(),
                        next,
                        last_draws: last_draws(&effect.steps),
                    })
                });
            match prepared {
                Ok(run) => runs.push(run),
                Err(error) => log::error!("skipping a backdrop effect: {error:#}"),
            }
        }
        // Pre-stage every uniform/storage buffer for the active steps of this group and copy
        // them directly on `encoder` before any compute or render pass reads them.
        for run in &mut runs {
            let steps = &run.placed.effect.steps;
            run.step_upload_ranges.reserve(steps.len());
            for (index, step) in steps.iter().enumerate() {
                let start = run.step_uploads.len();
                if index >= run.next {
                    for binding in step.resources() {
                        match binding {
                            EffectBinding::Uniform(values) => {
                                let size = size_of_val(&**values).max(1).next_multiple_of(16);
                                run.step_uploads.push(self.upload(device, values, size));
                            }
                            EffectBinding::Storage(values) => {
                                let size = size_of_val(&**values).max(4);
                                run.step_uploads.push(self.upload(device, values, size));
                            }
                            _ => {}
                        }
                    }
                }
                let end = run.step_uploads.len();
                run.step_upload_ranges.push(start..end);
            }
        }
        self.flush_uploads_to_encoder(device, queue, encoder, staging);
        while !runs.iter().all(Run::is_prepared) {
            if let Some(snapshot) = &snapshot {
                copy_stale_areas(encoder, frame.texture, snapshot, &mut runs, frame.parts);
            }
            let result = self
                .run_computes(device, encoder, frame.view, &mut runs)
                .and_then(|()| self.run_offscreen_draws(device, encoder, frame.view, &mut runs))
                .and_then(|()| self.run_frame_draws(device, encoder, frame, &mut runs));
            if let Err(error) = result {
                self.end_run(queue);
                return Err(error);
            }
        }
        Ok(runs)
    }

    /// Adds the last draws of effects that [`Self::run`] prepared to `pass`, which draws the scene above them.
    pub(super) fn finish(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'_>,
        frame: &Frame<'_>,
        mut runs: Vec<Run<'_>>,
    ) -> Result<()> {
        let mut draw_state = EffectDrawState::default();
        let mut result = Ok(());
        let mut progressed = true;
        while progressed && result.is_ok() {
            progressed = false;
            for run in &mut runs {
                if run.step().is_some() {
                    result = self.draw_to_frame(device, pass, frame, run, &mut draw_state);
                    if result.is_err() {
                        break;
                    }
                    progressed = true;
                }
            }
        }
        if result.is_ok() {
            for run in &runs {
                self.pool
                    .save_filter(run.placed, &run.textures, PartialEq::eq);
            }
        }
        self.end_run(queue);
        result
    }

    fn flush_uploads_to_queue(&mut self, queue: &wgpu::Queue) {
        // Once a page has nothing new, the pages before it have nothing new either.
        let filled = self.uploads.iter_mut().take(self.page + 1).rev();
        for upload in filled.take_while(|upload| upload.flushed < upload.data.len()) {
            queue.write_buffer(
                &upload.buffer,
                upload.flushed as u64,
                &upload.data[upload.flushed..],
            );
            upload.flushed = upload.data.len();
        }
    }

    fn flush_uploads_to_encoder(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        staging: &mut StagingPool,
    ) {
        let mut ranges: SmallVec<[(usize, usize, usize); 4]> = SmallVec::new();
        let mut total_bytes = 0u64;
        for index in (0..self.uploads.len().min(self.page + 1)).rev() {
            let upload = &self.uploads[index];
            if upload.flushed >= upload.data.len() {
                break;
            }
            let start = upload.flushed;
            let len = upload.data.len() - start;
            ranges.push((index, start, len));
            total_bytes = total_bytes.saturating_add(len as u64);
        }
        if total_bytes == 0 {
            return;
        }
        let mapped_len = total_bytes.next_multiple_of(wgpu::MAP_ALIGNMENT);
        if let Some(buffer) = staging.acquire(device, mapped_len)
            && let Ok(mut view) = buffer.get_mapped_range_mut(0..mapped_len)
        {
            let mut cursor = 0usize;
            for &(index, start, len) in &ranges {
                view.slice(cursor..cursor + len)
                    .copy_from_slice(&self.uploads[index].data[start..start + len]);
                cursor += len;
            }
            drop(view);
            buffer.unmap();
            let mut src_offset = 0u64;
            for (index, start, len) in ranges {
                let upload = &mut self.uploads[index];
                encoder.copy_buffer_to_buffer(
                    &buffer,
                    src_offset,
                    &upload.buffer,
                    start as u64,
                    len as u64,
                );
                upload.flushed = upload.data.len();
                src_offset += len as u64;
            }
            staging.finish_upload(buffer, encoder);
            return;
        }
        self.flush_uploads_to_queue(queue);
    }

    fn end_run(&mut self, queue: &wgpu::Queue) {
        self.resource_scratch.clear();
        // Flush any remaining queue writes (e.g. one-time image preparation or fallback).
        self.flush_uploads_to_queue(queue);
        if self.pool.end_run() {
            self.clear_views();
        }
    }

    fn ensure_snapshot(
        &mut self,
        device: &wgpu::Device,
        frame: &wgpu::Texture,
        size: wgpu::Extent3d,
    ) {
        // Copies may differ in sRGB-ness, and reads must not decode: the shaders work on the stored values.
        let format = frame.format().remove_srgb_suffix();
        if let Some(snapshot) = &self.snapshot
            && snapshot.size() == size
            && snapshot.format() == format
        {
            return;
        }
        self.clear_views();
        self.snapshot = None;
        let snapshot = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("effect_snapshot"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        self.snapshot = Some(snapshot);
    }

    fn allocate(
        &mut self,
        device: &wgpu::Device,
        descriptions: &[EffectTexture],
        steps: &[EffectStep],
    ) -> Result<Vec<wgpu::Texture>> {
        let limit = device.limits().max_texture_dimension_2d;
        for description in descriptions {
            description.validate(limit)?;
        }
        let Self {
            pool,
            views,
            groups,
            ..
        } = self;
        let on_evict = || {
            groups.clear();
            views.clear();
        };
        let create = |description: EffectTexture| {
            let usage = effect_texture_usage(description.format);
            Ok(new_texture(device, &description, usage))
        };
        pool.allocate_slots(descriptions, steps, on_evict, create)
    }

    /// Checks `steps` and builds the pipelines and images that they need, so that encoding them can't fail.
    #[expect(clippy::too_many_arguments)]
    fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        formats: SceneFormats,
        textures: &[EffectTexture],
        image: Option<EffectTexture>,
        steps: &[EffectStep],
    ) -> Result<SmallVec<[Pipeline; 8]>> {
        let mut pipelines = SmallVec::with_capacity(steps.len());
        let last_draws = last_draws(steps);
        let max_uniform = device.limits().max_uniform_buffer_binding_size;
        let max_storage = device.limits().max_storage_buffer_binding_size;
        for step in steps {
            for binding in step.bindings() {
                match binding {
                    EffectBinding::Image(image) => {
                        self.prepare_image(device, queue, encoder, formats, image)?;
                    }
                    EffectBinding::Uniform(values) => anyhow::ensure!(
                        size_of_val(&**values) as u64 <= max_uniform,
                        "an effect uniform is too large"
                    ),
                    EffectBinding::Storage(values) => anyhow::ensure!(
                        size_of_val(&**values) as u64 <= max_storage,
                        "an effect storage buffer is too large"
                    ),
                    _ => {}
                }
            }
        }
        let mut guard = self.pipelines.lock();
        for (index, step) in steps.iter().enumerate() {
            let depth = (index >= last_draws).then_some(formats.depth);
            let wanted = self.wanted(formats, textures, image, step, depth)?;
            if let Some(cached) = guard.get(&wanted.key) {
                pipelines.push(cached.clone().map_err(anyhow::Error::msg)?);
            } else {
                drop(guard);
                pipelines.push(wanted.pipeline(&self.pipelines, device)?);
                guard = self.pipelines.lock();
            }
        }
        Ok(pipelines)
    }

    /// Which pipeline a step runs.
    fn wanted(
        &self,
        formats: SceneFormats,
        textures: &[EffectTexture],
        image: Option<EffectTexture>,
        step: &EffectStep,
        joined_depth: Option<wgpu::TextureFormat>,
    ) -> Result<WantedPipeline> {
        let entries = self.layout(step, textures, image)?;
        let offscreen_format = match step.target() {
            EffectTarget::Frame => None,
            EffectTarget::Texture { index, mip } => {
                let description = textures.get(index).context("no such effect texture")?;
                anyhow::ensure!(mip < description.mip_levels, "no such mip level");
                Some(description.format)
            }
            EffectTarget::Image => Some(image.context("no image to draw to")?.format),
            EffectTarget::Kept => Some(
                step.kept_image()
                    .context("a kept draw's last binding is a kept image")?
                    .texture
                    .format,
            ),
        };
        let (source, _) = step.shader();
        let (vertex, fragment, blend, area) = match step {
            EffectStep::Compute { entry, .. } => {
                anyhow::ensure!(
                    !matches!(step.target(), EffectTarget::Frame | EffectTarget::Kept),
                    "a compute step can't write the frame or keep an image"
                );
                let key = PipelineKey::Compute((source.key(), entry, entries));
                return Ok(WantedPipeline { source, key });
            }
            EffectStep::Draw {
                vertex,
                fragment,
                blend,
                area,
                ..
            }
            | EffectStep::Program {
                vertex,
                fragment,
                blend,
                area,
                ..
            } => (vertex, fragment, blend, area),
        };
        let target_format = if let Some(format) = offscreen_format {
            anyhow::ensure!(
                effect_texture_usage(format).contains(wgpu::TextureUsages::RENDER_ATTACHMENT),
                "can't draw to a {format:?} effect texture"
            );
            texture_format(format)
        } else {
            anyhow::ensure!(area.is_some(), "a draw to the frame needs an area");
            formats.color
        };
        let key = PipelineKey::Draw((
            source.key(),
            vertex,
            fragment,
            *blend,
            target_format,
            joined_depth,
            entries,
        ));
        Ok(WantedPipeline { source, key })
    }

    /// Collects the pipelines of all steps, also of those that write the images.
    #[cfg(not(target_family = "wasm"))]
    fn collect_wanted(
        &self,
        device: &wgpu::Device,
        formats: SceneFormats,
        textures: &[EffectTexture],
        image: Option<EffectTexture>,
        steps: &[EffectStep],
        wanted: &mut Vec<WantedPipeline>,
    ) -> Result<()> {
        let limit = device.limits().max_texture_dimension_2d;
        for texture in textures {
            texture.validate(limit)?;
        }
        let last_draws = last_draws(steps);
        for (index, step) in steps.iter().enumerate() {
            for binding in step.bindings() {
                let EffectBinding::Image(image) = binding else {
                    continue;
                };
                image.texture.validate(limit)?;
                if let EffectContents::Steps { textures, steps } = &image.contents {
                    let image = Some(image.texture);
                    self.collect_wanted(device, formats, textures, image, steps, wanted)?;
                }
            }
            // The scene that is painted now decides on its depth format only when it is complete.
            let depths: &[_] = if index >= last_draws {
                &[Some(DEPTH16_FORMAT), Some(DEPTH32_FORMAT)]
            } else {
                &[None]
            };
            for depth in depths {
                wanted.push(self.wanted(formats, textures, image, step, *depth)?);
            }
        }
        Ok(())
    }

    /// Whether everything that `effect` runs is built, and how to build what nobody builds yet.
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn state(
        &self,
        device: &wgpu::Device,
        formats: SceneFormats,
        effect: &BackdropEffect,
    ) -> (gpui::EffectState, Option<gpui::EffectBuild>) {
        if !self.builds_in_background {
            return (gpui::EffectState::unsupported(), None);
        }
        let mut wanted = Vec::with_capacity(effect.steps.len());
        if let Err(error) = self.collect_wanted(
            device,
            formats,
            &effect.textures,
            None,
            &effect.steps,
            &mut wanted,
        ) {
            return (gpui::EffectState::Failed(format!("{error:#}").into()), None);
        }
        let mut pipelines = self.pipelines.lock();
        let mut missing = Vec::new();
        for wanted in wanted {
            match pipelines.get(&wanted.key) {
                Some(Ok(_)) => {}
                Some(Err(error)) => return (gpui::EffectState::Failed(error.into()), None),
                None => missing.push(wanted),
            }
        }
        if missing.is_empty() {
            return (gpui::EffectState::Ready, None);
        }
        missing.retain(|wanted| {
            pipelines.programs.watch(&wanted.source);
            pipelines.building.insert(wanted.key.clone())
        });
        if missing.is_empty() {
            return (gpui::EffectState::Building, None);
        }
        let shared = Arc::clone(&self.pipelines);
        let device = device.clone();
        let build = move || {
            for wanted in missing {
                // The next frame asks for the error.
                _ = wanted.pipeline(&shared, &device);
            }
        };
        (gpui::EffectState::Building, Some(Box::new(build)))
    }

    fn prepare_image(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        formats: SceneFormats,
        image: &Rc<EffectImage>,
    ) -> Result<()> {
        let key = Rc::as_ptr(image);
        if self.images.contains_key(&key) {
            return Ok(());
        }
        let description = image.texture;
        description.validate(device.limits().max_texture_dimension_2d)?;
        let texture = match &image.contents {
            EffectContents::Pixels(pixels) => {
                let [width, height] = description.size;
                let bytes_per_row = width * description.format.bytes_per_texel();
                anyhow::ensure!(
                    pixels.len() == bytes_per_row as usize * height as usize,
                    "an effect image has {} bytes, but its size is {width}x{height}",
                    pixels.len()
                );
                let description = EffectTexture {
                    mip_levels: 1,
                    ..description
                };
                let texture = new_texture(
                    device,
                    &description,
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                );
                queue.write_texture(
                    texture.as_image_copy(),
                    pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(height),
                    },
                    texture.size(),
                );
                texture
            }
            EffectContents::Kept => {
                anyhow::ensure!(
                    description.mip_levels == 1,
                    "a kept image has one mip level"
                );
                let usage = effect_texture_usage(description.format);
                new_texture(device, &description, usage)
            }
            EffectContents::Steps { textures, steps } => {
                anyhow::ensure!(
                    steps.iter().all(|step| !step.reads_frame()
                        && !matches!(step.target(), EffectTarget::Frame | EffectTarget::Kept)),
                    "an effect image can't use the frame"
                );
                let pipelines = self.prepare(
                    device,
                    queue,
                    encoder,
                    formats,
                    textures,
                    Some(description),
                    steps,
                )?;
                let usage = effect_texture_usage(description.format);
                let texture = new_texture(device, &description, usage);
                let scope = self.pool.push_scope();
                let result = self
                    .allocate(device, textures, steps)
                    .and_then(|allocated| {
                        for (step, pipeline) in steps.iter().zip(&pipelines) {
                            let sources = Sources {
                                pipeline,
                                textures: &allocated,
                                frame_input: None,
                                samples_frame: false,
                                image: Some(&texture),
                                uploads: None,
                            };
                            match step {
                                EffectStep::Compute { .. } => {
                                    let mut pass = encoder.begin_compute_pass(&Default::default());
                                    let mut last_pipeline = None;
                                    self.encode_compute(
                                        device,
                                        &mut pass,
                                        step,
                                        &sources,
                                        &mut last_pipeline,
                                    )?;
                                }
                                EffectStep::Draw { .. } | EffectStep::Program { .. } => {
                                    self.draw_offscreen(device, encoder, step, &sources)?;
                                }
                            }
                        }
                        self.flush_uploads_to_queue(queue);
                        Ok(())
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
            },
        );
        Ok(())
    }

    /// The bind group layout of a step. It is explicit because an automatic one leaves out the bindings that an entry
    /// point doesn't use, and then the step's resources don't match it.
    fn layout(
        &self,
        step: &EffectStep,
        textures: &[EffectTexture],
        image: Option<EffectTexture>,
    ) -> Result<LayoutEntries> {
        let compute = matches!(step, EffectStep::Compute { .. });
        let format_of = |index: usize| -> Result<EffectFormat> {
            Ok(textures
                .get(index)
                .context("no such effect texture")?
                .format)
        };
        let sampled = |format: EffectFormat| wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float {
                filterable: format != EffectFormat::R32Float,
            },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let buffer = |ty| wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        step.resources()
            .iter()
            .enumerate()
            .map(|(binding, resource)| {
                let ty = match resource {
                    // The frame's formats are all filterable.
                    EffectBinding::Frame | EffectBinding::FramePixel => {
                        sampled(EffectFormat::Rgba8Unorm)
                    }
                    EffectBinding::Texture(index) => sampled(format_of(*index)?),
                    EffectBinding::TextureMip(index, mip) => {
                        let description = textures.get(*index).context("no such effect texture")?;
                        anyhow::ensure!(*mip < description.mip_levels, "no such mip level");
                        sampled(description.format)
                    }
                    EffectBinding::Image(image) => sampled(image.texture.format),
                    EffectBinding::LinearSampler => {
                        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)
                    }
                    EffectBinding::Uniform(_) => buffer(wgpu::BufferBindingType::Uniform),
                    EffectBinding::Storage(_) => {
                        buffer(wgpu::BufferBindingType::Storage { read_only: true })
                    }
                    EffectBinding::Target => {
                        anyhow::ensure!(compute, "only compute steps can write a storage texture");
                        let format = match step.target() {
                            EffectTarget::Texture { index, .. } => format_of(index)?,
                            EffectTarget::Image => image.context("no image to write")?.format,
                            EffectTarget::Frame | EffectTarget::Kept => {
                                anyhow::bail!("only a compute step's target is a storage texture")
                            }
                        };
                        anyhow::ensure!(
                            format != EffectFormat::R8Unorm,
                            "an R8Unorm texture can't be written by a step"
                        );
                        wgpu::BindingType::StorageTexture {
                            access: wgpu::StorageTextureAccess::WriteOnly,
                            format: texture_format(format),
                            view_dimension: wgpu::TextureViewDimension::D2,
                        }
                    }
                };
                let visibility = if compute {
                    wgpu::ShaderStages::COMPUTE
                } else if matches!(ty, wgpu::BindingType::Buffer { ty, .. }
                    if ty == wgpu::BufferBindingType::Uniform || self.vertex_storage)
                {
                    wgpu::ShaderStages::VERTEX_FRAGMENT
                } else {
                    wgpu::ShaderStages::FRAGMENT
                };
                Ok(wgpu::BindGroupLayoutEntry {
                    binding: binding as u32,
                    visibility,
                    ty,
                    count: None,
                })
            })
            .collect()
    }

    fn run_computes(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::TextureView,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.step().is_some_and(|step| {
                matches!(step, EffectStep::Compute { .. }) && !run.waits_for_copy(step)
            })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("effect_compute"),
            timestamp_writes: None,
        });
        let mut last_pipeline: Option<wgpu::ComputePipeline> = None;
        let mut progressed = true;
        while progressed {
            progressed = false;
            for run in runs.iter_mut() {
                if !is_ready(run) {
                    continue;
                }
                let Some(step) = run.step() else { continue };
                let sources = run.sources(frame);
                self.encode_compute(device, &mut pass, step, &sources, &mut last_pipeline)?;
                run.next += 1;
                progressed = true;
            }
        }
        Ok(())
    }

    fn encode_compute(
        &mut self,
        device: &wgpu::Device,
        pass: &mut wgpu::ComputePass<'_>,
        step: &EffectStep,
        sources: &Sources<'_>,
        last_pipeline: &mut Option<wgpu::ComputePipeline>,
    ) -> Result<()> {
        let (EffectStep::Compute { workgroups, .. }, Pipeline::Compute(pipeline, layout)) =
            (step, sources.pipeline)
        else {
            anyhow::bail!("not a compute step");
        };
        if last_pipeline.as_ref() != Some(pipeline) {
            pass.set_pipeline(pipeline);
            *last_pipeline = Some(pipeline.clone());
            #[cfg(test)]
            {
                self.compute_pipeline_sets += 1;
            }
        }
        self.with_bind_group(device, step, layout, sources, |bind_group| {
            pass.set_bind_group(0, bind_group, &[]);
        })?;
        pass.dispatch_workgroups(workgroups[0], workgroups[1], 1);
        #[cfg(test)]
        {
            self.dispatches += 1;
        }
        Ok(())
    }

    fn run_offscreen_draws(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::TextureView,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        for run in runs {
            while let Some(step) = run.step()
                && !matches!(step, EffectStep::Compute { .. })
                && step.target() != EffectTarget::Frame
                && !run.waits_for_copy(step)
            {
                let sources = run.sources(frame);
                self.draw_offscreen(device, encoder, step, &sources)?;
                run.next += 1;
            }
        }
        Ok(())
    }

    fn draw_offscreen(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        step: &EffectStep,
        sources: &Sources<'_>,
    ) -> Result<()> {
        let (EffectStep::Draw { target, area, .. } | EffectStep::Program { target, area, .. }) =
            step
        else {
            anyhow::bail!("not a draw");
        };
        let (view, scissor) = {
            let texture = match target {
                EffectTarget::Kept => {
                    let image = step
                        .kept_image()
                        .and_then(|image| self.images.get(&Rc::as_ptr(image)))
                        .context("no kept image to draw to")?;
                    (&image.texture, 0)
                }
                EffectTarget::Texture { index, mip } => (
                    sources
                        .textures
                        .get(*index)
                        .context("no such effect texture")?,
                    *mip,
                ),
                EffectTarget::Image => (sources.image.context("no image to draw to")?, 0),
                EffectTarget::Frame => anyhow::bail!("not an offscreen draw"),
            };
            let width = (texture.0.width() >> texture.1).max(1);
            let height = (texture.0.height() >> texture.1).max(1);
            let scissor = match area {
                Some(area) => effect_scissor(*area, None, width, height),
                None => Some([0, 0, width, height]),
            };
            if area.is_some() && scissor.is_none() {
                return Ok(());
            }
            let view = Self::cached_view(&mut self.views, texture.0, Some(texture.1));
            (view, scissor)
        };
        let load = match area {
            Some(_) => wgpu::LoadOp::Load,
            None => wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        };
        let mut pass = effect_render_pass(encoder, &view, load);
        let mut draw_state = EffectDrawState::default();
        match scissor {
            Some(scissor) => {
                self.encode_draw(device, &mut pass, step, scissor, sources, &mut draw_state)
            }
            None => Ok(()),
        }
    }

    fn run_frame_draws(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        frame: &Frame<'_>,
        runs: &mut [Run<'_>],
    ) -> Result<()> {
        let is_ready = |run: &Run<'_>| {
            run.next < run.last_draws
                && run.step().is_some_and(|step| {
                    step.target() == EffectTarget::Frame && !run.waits_for_copy(step)
                })
        };
        if !runs.iter().any(is_ready) {
            return Ok(());
        }
        let mut pass = effect_render_pass(encoder, frame.view, wgpu::LoadOp::Load);
        let Size { width, height } = frame.size.map(|side| side.0 as f32);
        pass.set_viewport(0.0, 0.0, width, height, 0.0, 1.0);
        let mut draw_state = EffectDrawState::default();
        let mut progressed = true;
        while progressed {
            progressed = false;
            for run in runs.iter_mut() {
                if is_ready(run) {
                    self.draw_to_frame(device, &mut pass, frame, run, &mut draw_state)?;
                    progressed = true;
                }
            }
        }
        Ok(())
    }

    /// Draws the next step of `run` to the frame.
    fn draw_to_frame(
        &mut self,
        device: &wgpu::Device,
        pass: &mut wgpu::RenderPass<'_>,
        frame: &Frame<'_>,
        run: &mut Run<'_>,
        draw_state: &mut EffectDrawState,
    ) -> Result<()> {
        let Some(
            step @ (EffectStep::Draw {
                area: Some(area), ..
            }
            | EffectStep::Program {
                area: Some(area), ..
            }),
        ) = run.step()
        else {
            anyhow::bail!("only draws with an area can target the frame");
        };
        let area = *area;
        let drawn = effect_scissor(
            area,
            Some(&run.placed.clip),
            frame.size.width.0 as u32,
            frame.size.height.0 as u32,
        );
        let mut wrote = false;
        for &part in frame.parts {
            let Some(scissor) = drawn.and_then(|drawn| clip_scissor(drawn, part)) else {
                continue;
            };
            let sources = run.sources(frame.view);
            self.encode_draw(device, pass, step, scissor, &sources, draw_state)?;
            wrote = true;
        }
        if wrote && run.copied.is_some() {
            run.stale = Some(run.stale.map_or(area, |stale| stale.union(&area)));
        }
        run.next += 1;
        Ok(())
    }

    fn encode_draw(
        &mut self,
        device: &wgpu::Device,
        pass: &mut wgpu::RenderPass<'_>,
        step: &EffectStep,
        scissor @ [x, y, width, height]: [u32; 4],
        sources: &Sources<'_>,
        draw_state: &mut EffectDrawState,
    ) -> Result<()> {
        let (vertices, instances) = match step {
            EffectStep::Draw { vertices, .. } => (vertices, 0..1),
            EffectStep::Program {
                vertices,
                instances,
                ..
            } => (vertices, instances.clone()),
            EffectStep::Compute { .. } => anyhow::bail!("not a draw"),
        };
        let Pipeline::Draw(pipeline, layout) = sources.pipeline else {
            anyhow::bail!("not a draw");
        };
        if draw_state.pipeline.as_ref() != Some(pipeline) {
            pass.set_pipeline(pipeline);
            draw_state.pipeline = Some(pipeline.clone());
            #[cfg(test)]
            {
                self.draw_pipeline_sets += 1;
            }
        }
        if draw_state.scissor != Some(scissor) {
            pass.set_scissor_rect(x, y, width, height);
            draw_state.scissor = Some(scissor);
        }
        self.with_bind_group(device, step, layout, sources, |bind_group| {
            pass.set_bind_group(0, bind_group, &[]);
        })?;
        pass.draw(vertices.clone(), instances);
        Ok(())
    }

    fn with_bind_group(
        &mut self,
        device: &wgpu::Device,
        step: &EffectStep,
        layout: &wgpu::BindGroupLayout,
        sources: &Sources<'_>,
        bind: impl FnOnce(&wgpu::BindGroup),
    ) -> Result<()> {
        let mut resources = std::mem::take(&mut self.resource_scratch);
        resources.clear();
        let mut upload_cursor = 0usize;
        for binding in step.resources() {
            match self.resolve(device, binding, step.target(), sources, &mut upload_cursor) {
                Ok(resource) => resources.push(resource),
                Err(error) => {
                    resources.clear();
                    self.resource_scratch = resources;
                    return Err(error);
                }
            }
        }
        self.resource_scratch = resources;
        let frame = self.pool.frame();
        if let Some(inner) = self.groups.get_mut(layout)
            && let Some((group, used)) = inner.get_mut(&self.resource_scratch)
        {
            *used = frame;
            bind(group);
            return Ok(());
        }
        let entries: SmallVec<[wgpu::BindGroupEntry<'_>; 8]> = self
            .resource_scratch
            .iter()
            .enumerate()
            .map(|(binding, resource)| wgpu::BindGroupEntry {
                binding: binding as u32,
                resource: match resource {
                    Resource::Texture(view) => wgpu::BindingResource::TextureView(view),
                    Resource::Sampler(sampler) => wgpu::BindingResource::Sampler(sampler),
                    Resource::Buffer(buffer, offset, size) => {
                        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer,
                            offset: *offset,
                            size: NonZeroU64::new(*size),
                        })
                    }
                },
            })
            .collect();
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("effect_bind_group"),
            layout,
            entries: &entries,
        });
        #[cfg(test)]
        {
            self.bind_group_creations += 1;
        }
        bind(&group);
        if !(sources.samples_frame && step.reads_frame()) {
            let key = self.resource_scratch.clone();
            self.groups
                .entry(layout.clone())
                .or_default()
                .insert(key, (group, frame));
        }
        Ok(())
    }

    #[expect(
        clippy::mutable_key_type,
        reason = "wgpu::Texture hashes by immutable object identity"
    )]
    fn cached_view(
        views: &mut FxHashMap<wgpu::Texture, TextureViews>,
        texture: &wgpu::Texture,
        mip: Option<u32>,
    ) -> wgpu::TextureView {
        if let Some(cached) = views.get(texture) {
            let existing = match mip {
                None => cached.all.as_ref(),
                Some(mip) => cached.mips.get(mip as usize).and_then(Option::as_ref),
            };
            if let Some(view) = existing {
                return view.clone();
            }
        }
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            base_mip_level: mip.unwrap_or(0),
            mip_level_count: mip.map(|_| 1),
            ..Default::default()
        });
        let cached = views.entry(texture.clone()).or_default();
        match mip {
            None => cached.all = Some(view.clone()),
            Some(mip) => {
                let index = mip as usize;
                if cached.mips.len() <= index {
                    cached.mips.resize_with(index + 1, || None);
                }
                cached.mips[index] = Some(view.clone());
            }
        }
        view
    }

    fn view(&mut self, texture: &wgpu::Texture, mip: Option<u32>) -> wgpu::TextureView {
        Self::cached_view(&mut self.views, texture, mip)
    }

    fn upload(&mut self, device: &wgpu::Device, values: &[f32], size: usize) -> Resource {
        let mut offset = 0;
        if let Some(upload) = self.uploads.get(self.page) {
            offset = upload.data.len().next_multiple_of(self.alignment);
            if offset != 0 && (offset + size) as u64 > upload.buffer.size() {
                self.page += 1;
                offset = 0;
            }
        }
        if self
            .uploads
            .get(self.page)
            .is_none_or(|upload| upload.buffer.size() < size as u64)
        {
            if self.page < self.uploads.len() {
                self.groups.clear();
                self.uploads.truncate(self.page);
            }
            self.uploads.push(Upload {
                buffer: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("effect_buffer"),
                    size: (64 * 1024).max(size as u64),
                    usage: wgpu::BufferUsages::UNIFORM
                        | wgpu::BufferUsages::STORAGE
                        | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                data: Vec::new(),
                flushed: 0,
            });
        }
        let upload = &mut self.uploads[self.page];
        upload.data.resize(offset, 0);
        upload.data.extend_from_slice(bytemuck::cast_slice(values));
        upload.data.resize(offset + size, 0);
        Resource::Buffer(upload.buffer.clone(), offset as u64, size as u64)
    }

    fn resolve(
        &mut self,
        device: &wgpu::Device,
        binding: &EffectBinding,
        target: EffectTarget,
        sources: &Sources<'_>,
        upload_cursor: &mut usize,
    ) -> Result<Resource> {
        let texture = |index: usize| {
            sources
                .textures
                .get(index)
                .context("no such effect texture")
        };
        Ok(match binding {
            EffectBinding::Frame | EffectBinding::FramePixel => Resource::Texture(
                sources
                    .frame_input
                    .context("the frame isn't available")?
                    .clone(),
            ),
            EffectBinding::Texture(index) => Resource::Texture(self.view(texture(*index)?, None)),
            EffectBinding::TextureMip(index, mip) => {
                Resource::Texture(self.view(texture(*index)?, Some(*mip)))
            }
            EffectBinding::Image(image) => {
                let image = self
                    .images
                    .get(&Rc::as_ptr(image))
                    .context("effect image wasn't prepared")?;
                Resource::Texture(Self::cached_view(&mut self.views, &image.texture, None))
            }
            EffectBinding::Target => match target {
                EffectTarget::Texture { index, mip } => {
                    Resource::Texture(self.view(texture(index)?, Some(mip)))
                }
                EffectTarget::Image => Resource::Texture(
                    self.view(sources.image.context("no image to write")?, Some(0)),
                ),
                EffectTarget::Frame | EffectTarget::Kept => {
                    anyhow::bail!("only a compute step's target is a storage texture")
                }
            },
            EffectBinding::LinearSampler => Resource::Sampler(
                self.sampler
                    .get_or_insert_with(|| {
                        device.create_sampler(&wgpu::SamplerDescriptor {
                            label: Some("effect_sampler"),
                            mag_filter: wgpu::FilterMode::Linear,
                            min_filter: wgpu::FilterMode::Linear,
                            mipmap_filter: wgpu::MipmapFilterMode::Linear,
                            ..Default::default()
                        })
                    })
                    .clone(),
            ),
            EffectBinding::Uniform(values) => {
                if let Some(uploads) = sources.uploads {
                    let resource = uploads
                        .get(*upload_cursor)
                        .context("missing pre-uploaded effect uniform")?
                        .clone();
                    *upload_cursor += 1;
                    resource
                } else {
                    self.upload(
                        device,
                        values,
                        size_of_val(&**values).max(1).next_multiple_of(16),
                    )
                }
            }
            EffectBinding::Storage(values) => {
                if let Some(uploads) = sources.uploads {
                    let resource = uploads
                        .get(*upload_cursor)
                        .context("missing pre-uploaded effect storage")?
                        .clone();
                    *upload_cursor += 1;
                    resource
                } else {
                    self.upload(device, values, size_of_val(&**values).max(4))
                }
            }
        })
    }
}

impl PipelineKey {
    fn shader_key(&self) -> ShaderKey {
        match self {
            Self::Draw(draw) => draw.0,
            Self::Compute(compute) => compute.0,
        }
    }
}

impl EffectPipelines {
    fn get(&self, key: &PipelineKey) -> Option<&Result<Pipeline, String>> {
        match key {
            PipelineKey::Draw(key) => self.draws.get(key),
            PipelineKey::Compute(key) => self.computes.get(key),
        }
    }

    /// Drops what was built from programs that are gone.
    fn release_programs(&mut self) {
        let Self {
            modules,
            draws,
            computes,
            building,
            programs,
        } = self;
        programs.release(|key| {
            modules.remove(&key);
            draws.retain(|draw, _| draw.0 != key);
            computes.retain(|compute, _| compute.0 != key);
            building.retain(|wanted| wanted.shader_key() != key);
        });
    }
}

impl WantedPipeline {
    /// Returns the pipeline, and builds it if it doesn't exist. Other threads can use the cache meanwhile.
    fn pipeline(
        self,
        pipelines: &Mutex<EffectPipelines>,
        device: &wgpu::Device,
    ) -> Result<Pipeline> {
        if let Some(pipeline) = pipelines.lock().get(&self.key) {
            return pipeline.clone().map_err(anyhow::Error::msg);
        }
        let pipeline = self
            .module(pipelines, device)
            .and_then(|module| match &self.key {
                PipelineKey::Draw(key) => draw_pipeline(device, self.source.label(), &module, key),
                PipelineKey::Compute(key) => {
                    compute_pipeline(device, self.source.label(), &module, key)
                }
            });
        let mut pipelines = pipelines.lock();
        pipelines.programs.watch(&self.source);
        pipelines.building.remove(&self.key);
        match self.key {
            PipelineKey::Draw(key) => pipelines.draws.insert(key, pipeline.clone()),
            PipelineKey::Compute(key) => pipelines.computes.insert(key, pipeline.clone()),
        };
        pipeline.map_err(anyhow::Error::msg)
    }

    fn module(
        &self,
        pipelines: &Mutex<EffectPipelines>,
        device: &wgpu::Device,
    ) -> Result<wgpu::ShaderModule, String> {
        let key = self.source.key();
        if let Some(module) = pipelines.lock().modules.get(&key) {
            return module.clone();
        }
        let label = self.source.label();
        let has_half_floats = device.features().contains(wgpu::Features::SHADER_F16);
        let module = checked(device, || {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(self.source.wgsl(has_half_floats).into()),
            })
        })
        .map_err(|error| format!("{label}: {error}"));
        pipelines.lock().modules.insert(key, module.clone());
        module
    }
}

fn compute_pipeline(
    device: &wgpu::Device,
    label: &str,
    module: &wgpu::ShaderModule,
    (_, entry, entries): &ComputeKey,
) -> Result<Pipeline, String> {
    checked(device, || {
        let (layout, bindings) = pipeline_layout(device, entries);
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(entry),
            layout: Some(&layout),
            module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        });
        Pipeline::Compute(pipeline, bindings)
    })
    .map_err(|error| format!("{label}: {entry}: {error}"))
}

fn draw_pipeline(
    device: &wgpu::Device,
    label: &str,
    module: &wgpu::ShaderModule,
    (_, vertex, fragment, blend, format, depth, entries): &DrawKey,
) -> Result<Pipeline, String> {
    checked(device, || {
        let (layout, bindings) = pipeline_layout(device, entries);
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(fragment),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some(vertex),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some(fragment),
                targets: &[Some(wgpu::ColorTargetState {
                    format: *format,
                    blend: match blend {
                        EffectBlend::Replace => None,
                        EffectBlend::SourceOver => {
                            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING)
                        }
                    },
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            // The scene draws above the effect, so the depth of the effect doesn't matter.
            depth_stencil: depth.map(|format| wgpu::DepthStencilState {
                format,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        Pipeline::Draw(pipeline, bindings)
    })
    .map_err(|error| format!("{label}: {fragment}: {error}"))
}

/// Creates a GPU object and returns why it is invalid, so that a bad shader only loses its effect. Browsers report
/// errors later, so there they go to the device's error handler.
fn checked<T>(device: &wgpu::Device, create: impl FnOnce() -> T) -> Result<T, String> {
    #[cfg(not(target_family = "wasm"))]
    {
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let created = create();
        // Scopes are popped in the reverse of the order they were pushed in.
        let validation = gpui::block_on(validation.pop());
        let internal = gpui::block_on(internal.pop());
        match validation.or(internal) {
            Some(error) => Err(error.to_string()),
            None => Ok(created),
        }
    }
    #[cfg(target_family = "wasm")]
    {
        _ = device;
        Ok(create())
    }
}

fn pipeline_layout(
    device: &wgpu::Device,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> (wgpu::PipelineLayout, wgpu::BindGroupLayout) {
    let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("effect_bindings"),
        entries,
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("effect_pipeline_layout"),
        bind_group_layouts: &[Some(&bindings)],
        immediate_size: 0,
    });
    (layout, bindings)
}

fn stale_copy_area(
    area: Bounds<ScaledPixels>,
    scissor: Option<Scissor>,
    width: u32,
    height: u32,
) -> Option<[u32; 4]> {
    clip_scissor(effect_scissor(area, None, width, height)?, scissor)
}

fn copy_stale_areas(
    encoder: &mut wgpu::CommandEncoder,
    frame: &wgpu::Texture,
    snapshot: &wgpu::Texture,
    runs: &mut [Run<'_>],
    parts: &[Option<Scissor>],
) {
    let needs_copy = |run: &Run<'_>| {
        run.stale.is_some()
            && effect_steps_read_frame_before_write(&run.placed.effect.steps[run.next..])
    };
    for run in runs {
        if !needs_copy(run) {
            continue;
        }
        let Some(area) = run.stale.take() else {
            continue;
        };
        for &part in parts {
            let Some([x, y, width, height]) =
                stale_copy_area(area, part, snapshot.width(), snapshot.height())
            else {
                continue;
            };
            let at = |texture| wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            };
            encoder.copy_texture_to_texture(
                at(frame),
                at(snapshot),
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

fn effect_render_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("effect_pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        ..Default::default()
    })
}

fn effect_texture_usage(format: EffectFormat) -> wgpu::TextureUsages {
    let mut usage = wgpu::TextureUsages::TEXTURE_BINDING;
    if matches!(format, EffectFormat::Rgba8Unorm | EffectFormat::Rgba16Float) {
        usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
    }
    if format != EffectFormat::R8Unorm {
        usage |= wgpu::TextureUsages::STORAGE_BINDING;
    }
    usage
}

fn texture_format(format: EffectFormat) -> wgpu::TextureFormat {
    match format {
        EffectFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8Unorm,
        EffectFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
        EffectFormat::R32Float => wgpu::TextureFormat::R32Float,
        EffectFormat::R8Unorm => wgpu::TextureFormat::R8Unorm,
    }
}

fn new_texture(
    device: &wgpu::Device,
    description: &EffectTexture,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    let [width, height] = description.size;
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("effect_texture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: description.mip_levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: texture_format(description.format),
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use gpui::{
        ContentMask, EffectShader, EffectState, PlatformAtlas as _, PlatformHeadlessRenderer as _,
        Scene, test_effects,
    };
    use std::rc::Rc;

    const SIZE: [u32; 2] = [64, 64];
    const RED: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const CYAN: [u8; 4] = [255, 255, 0, 255];

    fn size() -> Size<DevicePixels> {
        gpui::size(DevicePixels(64), DevicePixels(64))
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

    #[test]
    fn a_snapshot_is_copied_only_where_the_frame_is_redrawn() {
        let area = quad(10., 10., 40., 30., gpui::red()).bounds;
        assert_eq!(stale_copy_area(area, None, 64, 64), Some([10, 10, 40, 30]));
        assert_eq!(
            stale_copy_area(area, Some((20, 5, 10, 20)), 64, 64),
            Some([20, 10, 10, 15])
        );
        assert_eq!(
            stale_copy_area(area, Some((0, 0, 64, 64)), 64, 64),
            Some([10, 10, 40, 30])
        );
        assert_eq!(stale_copy_area(area, Some((0, 50, 64, 10)), 64, 64), None);
        assert_eq!(stale_copy_area(area, Some((55, 0, 9, 64)), 64, 64), None);
    }

    fn paint(scene: &mut Scene, effect: BackdropEffect, clip_width: f32) {
        let clip = ContentMask {
            bounds: quad(0., 0., clip_width, 64., gpui::red()).bounds,
        };
        scene.insert_primitive(gpui::PaintCustom::backdrop_effect(Rc::new(effect), clip));
    }

    fn pixel(image: &gpui::BgraImage, x: usize, y: usize) -> [u8; 4] {
        image.pixels()[y * 64 + x]
    }

    fn scene(color: gpui::Hsla, clip_width: f32) -> Scene {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., color));
        paint(
            &mut scene,
            test_effects::inversion([8., 8., 48., 48.], SIZE),
            clip_width,
        );
        scene.insert_primitive(quad(24., 24., 16., 16., gpui::rgb(0x00ff00).into()));
        scene.finish();
        scene
    }

    #[test]
    fn offscreen_draws_require_render_attachments() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let area = [0., 0., 64., 64.];
        let mut effect = test_effects::inversion(area, SIZE);
        let EffectStep::Draw { target, .. } = &mut effect.steps[0] else {
            unreachable!()
        };
        *target = EffectTarget::Texture { index: 0, mip: 0 };

        for (format, drawable) in [
            (EffectFormat::R8Unorm, false),
            (EffectFormat::R32Float, false),
            (EffectFormat::Rgba8Unorm, true),
            (EffectFormat::Rgba16Float, true),
        ] {
            let mut image = test_effects::green_image();
            Rc::get_mut(&mut image).unwrap().texture.format = format;
            let device = &renderer.context.device;
            let prepared = renderer.core.effects.prepare(
                device,
                &renderer.context.queue,
                &mut device.create_command_encoder(&Default::default()),
                renderer.core.scene_formats(),
                &[image.texture],
                None,
                &effect.steps,
            );
            assert_eq!(prepared.is_ok(), drawable, "{format:?}");

            let mut scene = Scene::default();
            scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
            paint(&mut scene, test_effects::image_over(image, area, SIZE), 64.);
            scene.finish();
            let frame = renderer.render_scene_to_image(&scene, size())?;
            assert_eq!(pixel(&frame, 32, 32), if drawable { GREEN } else { RED });
        }
        Ok(())
    }

    #[test]
    fn effects_keep_the_drawing_order_and_their_clip() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let image = renderer.render_scene_to_image(&scene(gpui::red(), 48.), size())?;
        assert_eq!(pixel(&image, 2, 2), RED);
        assert_eq!(pixel(&image, 12, 12), CYAN);
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert_eq!(pixel(&image, 47, 12), CYAN);
        assert_eq!(pixel(&image, 48, 12), RED);
        Ok(())
    }

    #[test]
    fn effect_bindings_follow_steps_groups_and_frames() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let bounds = quad(0., 0., 64., 64., gpui::red()).bounds;
        let draw = |target, area, red, values: Vec<f32>| EffectStep::Draw {
            shader: EffectShader {
                label: "effect_bindings",
                half_source: None,
                source: "
                    @group(0) @binding(0) var<uniform> p: vec4f;
                    @group(0) @binding(1) var<storage, read> s: array<f32>;
                    @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                        return vec4f(f32(i & 1u) * 4. - 1., f32(i >> 1u) * 4. - 1., 0., 1.);
                    }
                    @fragment fn fragment() -> @location(0) vec4f {
                        let n = arrayLength(&s);
                        return vec4f(p.x, s[n - 1u], f32(n != u32(p.y)) + p.z, 1.);
                    }
                ",
            },
            vertex: "vertex",
            fragment: "fragment",
            bindings: vec![
                EffectBinding::Uniform(Rc::from([red, values.len().max(1) as f32])),
                EffectBinding::Storage(values.into()),
            ],
            target,
            blend: EffectBlend::Replace,
            vertices: 0..3,
            area,
        };
        let image = Rc::new(EffectImage {
            texture: EffectTexture {
                size: [1, 1],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Steps {
                textures: vec![],
                steps: vec![draw(EffectTarget::Image, None, 0., vec![1.])],
            },
        });
        let band = |x| Some(quad(x, 0., 16., 64., gpui::red()).bounds);
        let frame = EffectTarget::Frame;
        for (height, count, red) in [(64, 3, 1.), (64, 3, 0.), (80, 16385, 1.), (64, 2, 0.)] {
            if height == 80 {
                renderer.core.effects.pool.bytes_limit = 1;
            }
            let size = gpui::size(DevicePixels(64), DevicePixels(height));
            let dimensions = [64, height as u32];
            let mut scene = Scene::default();
            let mut effect =
                test_effects::image_over(image.clone(), [0., 0., 16., 64.], dimensions);
            effect.bounds = bounds;
            effect
                .steps
                .push(draw(frame, band(16.), red, vec![1. - red; count]));
            effect.steps.push(draw(frame, band(32.), 1., vec![]));
            paint(&mut scene, effect, 64.);
            paint(
                &mut scene,
                BackdropEffect {
                    bounds,
                    textures: vec![],
                    steps: vec![draw(frame, band(48.), 0., vec![0., 1.])],
                },
                64.,
            );
            paint(
                &mut scene,
                test_effects::channel_rotation([0., 0., 64., 64.], dimensions),
                64.,
            );
            scene.finish();
            let rendered = renderer.render_scene_to_image(&scene, size)?;
            for (x, expected) in [
                (8, RED),
                (24, if red == 1. { BLUE } else { RED }),
                (40, BLUE),
                (56, RED),
            ] {
                assert_eq!(pixel(&rendered, x, 32), expected);
            }
            assert_eq!(renderer.render_scene_to_image(&scene, size)?, rendered);
            if height == 80 {
                renderer.core.effects.discard_images();
                assert!(renderer.core.effects.groups.is_empty());
                assert_eq!(renderer.render_scene_to_image(&scene, size)?, rendered);
                renderer.core.effects.release_temporaries();
                assert!(renderer.core.effects.views.is_empty());
                assert_eq!(renderer.render_scene_to_image(&scene, size)?, rendered);
            }
        }
        Ok(())
    }

    #[test]
    fn compute_steps_and_images_draw() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let image = test_effects::green_image();
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::channel_rotation([0., 0., 32., 64.], SIZE),
            64.,
        );
        paint(
            &mut scene,
            test_effects::image_over(image, [32., 0., 32., 64.], SIZE),
            64.,
        );
        scene.finish();
        for _ in 0..2 {
            let rendered = renderer.render_scene_to_image(&scene, size())?;
            assert_eq!(pixel(&rendered, 16, 32), BLUE);
            assert_eq!(pixel(&rendered, 48, 32), GREEN);
        }
        Ok(())
    }

    #[test]
    fn a_kept_image_holds_the_frame_of_the_effect_that_wrote_it() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let kept = test_effects::kept_image(SIZE);
        for (color, inverted) in [(gpui::red(), CYAN), (gpui::blue(), [0, 255, 255, 255])] {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0., 0., 64., 64., color));
            paint(&mut scene, test_effects::keep(kept.clone()), 64.);
            scene.insert_primitive(quad(0., 0., 64., 64., gpui::rgb(0x00ff00).into()));
            paint(
                &mut scene,
                test_effects::image_over(kept.clone(), [32., 0., 32., 64.], SIZE),
                64.,
            );
            scene.finish();
            let image = renderer.render_scene_to_image(&scene, size())?;
            assert_eq!(pixel(&image, 16, 32), GREEN);
            assert_eq!(pixel(&image, 48, 32), inverted);
        }
        Ok(())
    }

    #[test]
    fn a_disjoint_compute_effect_reads_the_kept_image_an_earlier_effect_wrote() -> anyhow::Result<()>
    {
        const READ_KEPT_COMPUTE: EffectShader = EffectShader {
            label: "read_kept_compute",
            half_source: None,
            source: "
                @group(0) @binding(0) var kept: texture_2d<f32>;
                @group(0) @binding(1) var out: texture_storage_2d<rgba8unorm, write>;
                @compute @workgroup_size(1, 1, 1)
                fn copy(@builtin(global_invocation_id) id: vec3u) {
                    textureStore(out, vec2i(id.xy), textureLoad(kept, vec2i(8, 32), 0));
                }
            ",
        };
        const COPY_OUT: EffectShader = EffectShader {
            label: "copy_out",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    return vec4f(f32(i & 1u) * 4. - 1., f32(i >> 1u) * 4. - 1., 0., 1.);
                }
                @fragment fn fragment(@builtin(position) at: vec4f) -> @location(0) vec4f {
                    return textureLoad(src, vec2i(at.xy), 0);
                }
            ",
        };
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let kept = test_effects::kept_image(SIZE);
        let mut writer = test_effects::keep(kept.clone());
        writer.bounds = pixels(0., 0., 16., 64.);
        if let Some(EffectStep::Draw { area, .. }) = writer.steps.first_mut() {
            *area = Some(pixels(0., 0., 16., 64.));
        }
        let reader = BackdropEffect {
            bounds: pixels(48., 0., 16., 64.),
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
                    workgroups: [64, 64],
                },
                EffectStep::Draw {
                    shader: COPY_OUT,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: vec![EffectBinding::Texture(0)],
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..3,
                    area: Some(pixels(48., 0., 16., 64.)),
                },
            ],
        };
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(&mut scene, writer, 64.);
        paint(&mut scene, reader, 64.);
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, size())?;
        assert_eq!(pixel(&image, 56, 32), CYAN);
        Ok(())
    }

    #[test]
    fn subpixel_text_covers_a_frame_that_an_effect_cleared() -> anyhow::Result<()> {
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
        let mut renderer = WgpuHeadlessRenderer::new()?;
        if !renderer.core.dual_source_blending {
            return Ok(());
        }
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
            .core
            .atlas
            .get_or_insert_with(key.into(), &mut || {
                let size = gpui::size(DevicePixels(16), DevicePixels(16));
                Ok(Some((size, vec![255; 16 * 16 * 4].into())))
            })?
            .context("no glyph tile")?;
        let area = quad(0., 0., 64., 64., gpui::red()).bounds;
        let draw = |fragment, bindings| BackdropEffect {
            bounds: area,
            textures: vec![],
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
            scene.insert_primitive(quad(0., 0., 64., 64., gpui::white()));
            if is_cleared {
                paint(&mut scene, draw("clear", vec![]), 64.);
            }
            let bounds = quad(16., 16., 16., 16., gpui::red()).bounds;
            for (x, color) in [(16., gpui::black()), (32., gpui::black().opacity(0.5))] {
                let bounds = Bounds {
                    origin: gpui::point(ScaledPixels(x), bounds.origin.y),
                    ..bounds
                };
                scene.insert_primitive(gpui::SubpixelSprite {
                    order: 0,
                    pad: 0,
                    bounds,
                    content_mask: ContentMask { bounds },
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
            let image = renderer.render_scene_to_image(&scene, size())?;
            assert_eq!(pixel(&image, 8, 24), [255; 4], "{is_cleared}");
            assert_eq!(pixel(&image, 24, 24), [0, 0, 0, 255], "{is_cleared}");
            let [blue, green, red, alpha] = pixel(&image, 40, 24);
            assert_eq!(alpha, 255, "{is_cleared}");
            for channel in [blue, green, red] {
                assert!((126..=129).contains(&channel), "{is_cleared}: {channel}");
            }
        }
        Ok(())
    }

    #[test]
    fn r32_effect_textures_are_valid_compute_targets() -> anyhow::Result<()> {
        const WRITE_R32: EffectShader = EffectShader {
            label: "test_write_r32",
            source: "
                @group(0) @binding(0) var target_texture: texture_storage_2d<r32float, write>;

                @compute @workgroup_size(8, 8)
                fn write_r32(@builtin(global_invocation_id) id: vec3<u32>) {
                    textureStore(target_texture, id.xy, vec4<f32>(1.0, 0.0, 0.0, 1.0));
                }
            ",
            half_source: None,
        };
        let mut scene = Scene::default();
        paint(
            &mut scene,
            BackdropEffect {
                bounds: pixels(0., 0., 64., 64.),
                textures: vec![EffectTexture {
                    size: SIZE,
                    format: EffectFormat::R32Float,
                    mip_levels: 1,
                }],
                steps: vec![EffectStep::Compute {
                    shader: WRITE_R32,
                    entry: "write_r32",
                    bindings: vec![EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: SIZE.map(|side| side.div_ceil(8)),
                }],
            },
            64.,
        );
        scene.finish();
        let mut renderer = WgpuHeadlessRenderer::new()?;
        renderer.render_scene_to_image(&scene, size())?;
        Ok(())
    }

    fn pixels(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: gpui::point(ScaledPixels(x), ScaledPixels(y)),
            size: gpui::size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    #[test]
    fn an_effect_image_that_failed_to_allocate_is_drawn_later() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::with_own_device()?;
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::image_over(test_effects::green_image(), [32., 0., 32., 64.], SIZE),
            64.,
        );
        scene.finish();
        renderer.render_scene_to_image(&scene, size())?;

        // wgpu returns a texture like this one when it runs out of memory, too.
        let description = EffectTexture {
            size: SIZE,
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        };
        let failed = new_texture(
            &renderer.context.device,
            &description,
            wgpu::TextureUsages::empty(),
        );
        assert!(renderer.check_gpu_errors().is_err());
        renderer.render_scene_to_image(&scene, size())?;
        for image in renderer.core.effects.images.values_mut() {
            image.texture = failed.clone();
        }

        assert!(renderer.render_scene_to_image(&scene, size()).is_err());
        let rendered = renderer.render_scene_to_image(&scene, size())?;
        assert_eq!(pixel(&rendered, 48, 32), GREEN);
        Ok(())
    }

    #[test]
    fn only_effects_that_read_the_frame_keep_a_snapshot() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut image_only = Scene::default();
        paint(
            &mut image_only,
            test_effects::image_over(test_effects::green_image(), [0., 0., 64., 64.], SIZE),
            64.,
        );
        image_only.finish();

        let mut mixed = Scene::default();
        paint(
            &mut mixed,
            test_effects::image_over(test_effects::green_image(), [0., 0., 64., 64.], SIZE),
            64.,
        );
        paint(
            &mut mixed,
            test_effects::inversion([0., 0., 32., 64.], SIZE),
            64.,
        );
        mixed.finish();

        let magenta = [255, 0, 255, 255];
        for (scene, reads_frame, left) in [
            (&image_only, false, GREEN),
            (&mixed, true, magenta),
            (&image_only, false, GREEN),
        ] {
            let image = renderer.render_scene_to_image(scene, size())?;
            assert_eq!(renderer.core.effects.snapshot.is_some(), reads_frame);
            assert_eq!(pixel(&image, 48, 32), GREEN);
            assert_eq!(pixel(&image, 16, 32), left);
        }
        Ok(())
    }

    #[test]
    fn a_frame_in_the_corner_of_a_larger_texture_looks_the_same() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let scene = |effects: Vec<BackdropEffect>| {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0., 0., 64., 64., gpui::white()));
            scene.insert_primitive(quad(4., 8., 20., 12., gpui::red()));
            scene.insert_primitive(quad(50., 50., 14., 14., gpui::green()));
            for effect in effects {
                paint(&mut scene, effect, 64.);
            }
            scene.finish();
            scene
        };
        let middle = [16., 8., 40., 48.];
        let right = [32., 0., 32., 64.];
        for effects in [
            vec![],
            vec![test_effects::inversion(right, SIZE)],
            vec![test_effects::mirror(middle, SIZE)],
            vec![
                test_effects::mirror(middle, SIZE),
                test_effects::inversion(right, SIZE),
            ],
        ] {
            let scene = scene(effects);
            let exact = renderer.render_scene_to_image(&scene, size())?;
            let large = gpui::size(DevicePixels(256), DevicePixels(128));
            let target = renderer.core.create_render_target(large);
            let format = renderer.core.target_format;
            assert!(can_sample(&target.texture, format, large));
            assert!(!can_sample(&target.texture, format, size()));
            renderer.core.render_frame(
                &scene,
                &target.texture,
                &target.view,
                size(),
                wgpu::Color::BLACK,
                None,
            )?;
            if let Some(copy) = &renderer.core.effects.snapshot {
                assert_eq!(copy.size(), texture_extent(size()));
            }
            let pixels = renderer.core.read_render_target(&target)?;
            renderer.check_gpu_errors()?;
            let image = gpui::BgraImage::from_bgra(pixels.width, pixels.height, pixels.bytes)?;
            for y in 0..64 {
                for x in 0..64 {
                    assert_eq!(
                        image.pixels()[y * 256 + x],
                        pixel(&exact, x, y),
                        "at {x}, {y}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_damaged_corner_redraws_everything_that_the_effect_draws() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let scene = |corner| {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0., 0., 64., 64., gpui::white()));
            scene.insert_primitive(quad(8., 8., 4., 4., corner));
            paint(
                &mut scene,
                test_effects::mirror([8., 8., 48., 48.], SIZE),
                64.,
            );
            scene.finish();
            scene
        };
        renderer.render_scene(&scene(gpui::red()), size())?;
        let damage = Bounds {
            origin: gpui::point(DevicePixels(0), DevicePixels(0)),
            size: gpui::size(DevicePixels(12), DevicePixels(12)),
        };
        let blue = scene(gpui::blue());
        renderer.render_scene_damaged(&blue, size(), Some(damage))?;
        let damaged = renderer.read_image()?;
        assert_eq!(pixel(&damaged, 54, 10), BLUE);
        let full = renderer.render_scene_to_image(&blue, size())?;
        assert!(damaged == full);
        Ok(())
    }

    #[test]
    fn support_is_reported_as_effects_are_drawn() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        assert!(renderer.supports_backdrop_effects());
        assert!(
            !renderer
                .core
                .effects
                .supports(wgpu::TextureUsages::RENDER_ATTACHMENT),
            "a frame that can't be copied from"
        );
        // As on a GPU without compute shaders.
        renderer.core.effects.supported = false;
        assert!(!renderer.supports_backdrop_effects());
        let image = renderer.render_scene_to_image(&scene(gpui::red(), 64.), size())?;
        assert_eq!(pixel(&image, 12, 12), RED);
        Ok(())
    }

    fn inversion_chain(count: usize) -> BackdropEffect {
        let mut effect = test_effects::inversion([0., 0., 64., 64.], SIZE);
        let mut draw = effect.steps.pop().unwrap();
        for index in 0..count {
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
        effect
    }

    #[test]
    fn offscreen_reads_use_the_frame_and_do_not_retain_its_view() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut effect = inversion_chain(2);
        let last = effect.steps.clone();
        effect.steps.extend(last);
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(&mut scene, effect, 64.);
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, size())?;
        assert!(image.pixels().iter().all(|pixel| *pixel == RED));
        assert!(renderer.core.effects.snapshot.is_none());
        let target = renderer.render_target.as_ref().unwrap();
        assert!(!renderer.core.effects.views.contains_key(&target.texture));
        for resources in renderer
            .core
            .effects
            .groups
            .values()
            .flat_map(|inner| inner.keys())
        {
            assert!(!resources.iter().any(
                |resource| matches!(resource, Resource::Texture(view) if view == &target.view)
            ));
        }
        Ok(())
    }

    #[test]
    fn windows_on_one_device_compile_an_effect_once() -> anyhow::Result<()> {
        // Other tests use the same device, so they must not use this shader.
        static FILL: EffectShader = EffectShader {
            label: "fill",
            half_source: None,
            source: "
                @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    return vec4f(f32(i & 1u) * 4. - 1., f32(i >> 1u) * 4. - 1., 0., 1.);
                }
                @fragment fn green() -> @location(0) vec4f {
                    return vec4f(0., 1., 0., 1.);
                }
            ",
        };
        let mut scene = Scene::default();
        let bounds = quad(0., 0., 64., 64., gpui::red()).bounds;
        let fill = EffectStep::Draw {
            shader: FILL,
            vertex: "vertex",
            fragment: "green",
            bindings: Vec::new(),
            target: EffectTarget::Frame,
            blend: EffectBlend::Replace,
            vertices: 0..3,
            area: Some(bounds),
        };
        let effect = BackdropEffect {
            bounds,
            textures: Vec::new(),
            steps: vec![fill],
        };
        paint(&mut scene, effect, 64.);
        scene.finish();

        let mut first = WgpuHeadlessRenderer::new()?;
        let mut second =
            WgpuHeadlessRenderer::with_context(first.context.clone(), first.core.target_format);
        let compiled = |window: &WgpuHeadlessRenderer| {
            let pipelines = window.core.effects.pipelines.lock();
            let shader = FILL.source.as_ptr() as usize;
            pipelines.draws.keys().filter(|key| key.0 == shader).count()
        };
        assert_eq!((compiled(&first), compiled(&second)), (0, 0));
        let image = first.render_scene_to_image(&scene, size())?;
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert_eq!((compiled(&first), compiled(&second)), (1, 1));
        let image = second.render_scene_to_image(&scene, size())?;
        assert_eq!(pixel(&image, 32, 32), GREEN);
        assert_eq!((compiled(&first), compiled(&second)), (1, 1));
        Ok(())
    }

    fn scene_of(effect: BackdropEffect) -> Scene {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(&mut scene, effect, 64.);
        scene.finish();
        scene
    }

    #[test]
    fn a_generated_shader_is_built_on_another_thread_and_draws_its_instances() -> anyhow::Result<()>
    {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut other = WgpuHeadlessRenderer::with_context(
            renderer.context.clone(),
            renderer.core.target_format,
        );
        let program = test_effects::generated("color");
        let effect = |instances| test_effects::generated_fill(&program, instances, SIZE);

        let (state, build) = renderer.prepare_backdrop_effect(&effect(0..1));
        assert_eq!(state, EffectState::Building);
        let build = build.context("nothing to build")?;
        // Nobody else builds it, in this window or another one.
        for window in [&renderer, &other] {
            let (state, build) = window.prepare_backdrop_effect(&effect(0..1));
            assert_eq!(state, EffectState::Building);
            assert!(build.is_none());
        }
        std::thread::spawn(build)
            .join()
            .map_err(|_| anyhow::anyhow!("the build failed"))?;
        let shader = Arc::as_ptr(&program) as usize;
        let built = |window: &WgpuHeadlessRenderer| {
            let pipelines = window.core.effects.pipelines.lock();
            pipelines.draws.keys().filter(|key| key.0 == shader).count()
        };
        // One for each depth format of the scene.
        assert_eq!(built(&renderer), 2);
        for window in [&mut renderer, &mut other] {
            let (state, build) = window.prepare_backdrop_effect(&effect(0..2));
            assert_eq!(state, EffectState::Ready);
            assert!(build.is_none());
            let image = window.render_scene_to_image(&scene_of(effect(0..1)), size())?;
            assert_eq!([16, 48].map(|x| pixel(&image, x, 32)), [GREEN, RED]);
            let image = window.render_scene_to_image(&scene_of(effect(0..2)), size())?;
            assert_eq!([16, 48].map(|x| pixel(&image, x, 32)), [GREEN, GREEN]);
        }
        assert_eq!(built(&renderer), 2);
        Ok(())
    }

    #[test]
    fn a_device_that_other_threads_would_block_builds_nothing_for_them() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let is_gl = renderer.context.adapter.get_info().backend == wgpu::Backend::Gl;
        assert_eq!(renderer.core.effects.builds_in_background, !is_gl);
        renderer.core.effects.builds_in_background = false;
        let effect = test_effects::generated_fill(&test_effects::generated("color"), 0..1, SIZE);
        let (state, build) = renderer.prepare_backdrop_effect(&effect);
        assert_eq!(state, EffectState::unsupported());
        assert!(build.is_none());
        Ok(())
    }

    #[test]
    fn a_ready_effect_needs_no_build_when_the_depth_format_changes() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let effect = test_effects::generated_fill(&test_effects::generated("color"), 0..2, SIZE);
        let (_, build) = renderer.prepare_backdrop_effect(&effect);
        build.context("nothing to build")?();
        for depth in [DEPTH16_FORMAT, DEPTH32_FORMAT] {
            renderer.core.use_depth_format(depth);
            let (state, build) = renderer.prepare_backdrop_effect(&effect);
            assert_eq!(state, EffectState::Ready, "{depth:?}");
            assert!(build.is_none());
        }
        Ok(())
    }

    #[test]
    fn what_a_generated_shader_built_goes_with_it() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let program = test_effects::generated("color");
        let kept = test_effects::generated("color.grba");
        for program in [&program, &kept] {
            let effect = test_effects::generated_fill(program, 0..2, SIZE);
            let (_, build) = renderer.prepare_backdrop_effect(&effect);
            build.context("nothing to build")?();
        }
        let shader = Arc::as_ptr(&program) as usize;
        let kept_shader = Arc::as_ptr(&kept) as usize;
        let cached = |renderer: &WgpuHeadlessRenderer, shader: usize| {
            let pipelines = renderer.core.effects.pipelines.lock();
            [
                pipelines.modules.contains_key(&shader),
                pipelines.draws.keys().any(|key| key.0 == shader),
            ]
        };
        let mut empty = Scene::default();
        empty.finish();
        renderer.render_scene_to_image(&empty, size())?;
        assert_eq!(cached(&renderer, shader), [true; 2]);
        drop(program);
        renderer.render_scene_to_image(&empty, size())?;
        assert_eq!(cached(&renderer, shader), [false; 2]);
        assert_eq!(cached(&renderer, kept_shader), [true; 2]);
        Ok(())
    }

    #[test]
    fn the_draws_that_end_an_effect_join_the_pass_of_the_scene() {
        let draw = |target: EffectTarget, reads_frame: bool| {
            let mut step = test_effects::inversion([0., 0., 64., 64.], SIZE)
                .steps
                .remove(0);
            let EffectStep::Draw {
                bindings,
                target: to,
                ..
            } = &mut step
            else {
                unreachable!()
            };
            *to = target;
            if !reads_frame {
                bindings[1] = EffectBinding::Texture(0);
            }
            step
        };
        let texture = EffectTarget::Texture { index: 0, mip: 0 };
        let frame = EffectTarget::Frame;
        for (steps, expected) in [
            (vec![], 0),
            (vec![draw(texture, true)], 1),
            (vec![draw(texture, true), draw(frame, false)], 1),
            (vec![draw(frame, true)], 0),
            (vec![draw(frame, false), draw(frame, false)], 0),
            // The second one reads what the first one draws, so a pass has to end between them.
            (vec![draw(frame, false), draw(frame, true)], 1),
            (
                vec![draw(frame, true), draw(frame, true), draw(frame, false)],
                1,
            ),
            (
                vec![draw(frame, false), draw(texture, true), draw(frame, false)],
                2,
            ),
        ] {
            assert_eq!(last_draws(&steps), expected, "{} steps", steps.len());
        }
    }

    #[test]
    fn quads_cover_an_effect_that_shares_their_pass() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let green: gpui::Hsla = gpui::rgb(0x00ff00).into();
        // So many quads need another depth format.
        for (quads, depth) in [(1, DEPTH16_FORMAT), (32_768, DEPTH32_FORMAT)] {
            let mut scene = Scene::default();
            for _ in 0..quads {
                scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
            }
            let mut twice = test_effects::inversion([0., 0., 32., 64.], SIZE);
            twice.steps.push(twice.steps[0].clone());
            paint(&mut scene, twice, 64.);
            paint(
                &mut scene,
                test_effects::inversion([32., 0., 32., 64.], SIZE),
                48.,
            );
            scene.insert_primitive(quad(8., 8., 8., 8., green));
            scene.insert_primitive(quad(40., 8., 8., 8., green.opacity(0.999)));
            scene.finish();
            let image = renderer.render_scene_to_image(&scene, size())?;
            let shown =
                [(4, 32), (12, 12), (36, 32), (44, 12), (56, 32)].map(|(x, y)| pixel(&image, x, y));
            assert_eq!(shown[..3], [RED, GREEN, CYAN], "{depth:?}");
            assert!(shown[3][1] >= 254 && shown[3][2] <= 1, "{shown:?}");
            assert_eq!(shown[4], RED, "the clip ends before it");
            assert_eq!(renderer.core.resources.pipelines.depth_format, depth);
        }
        Ok(())
    }

    #[test]
    fn the_depth_of_an_effect_hides_nothing_above_it() -> anyhow::Result<()> {
        let nearest = EffectShader {
            label: "nearest",
            half_source: None,
            source: "
                @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    return vec4f(f32(i & 1u) * 4. - 1., f32(i >> 1u) * 4. - 1., 1., 1.);
                }
                @fragment fn fragment() -> @location(0) vec4f {
                    return vec4f(0., 0., 1., 1.);
                }
            ",
        };
        let bounds = quad(0., 0., 64., 64., gpui::red()).bounds;
        let fill = EffectStep::Draw {
            shader: nearest,
            vertex: "vertex",
            fragment: "fragment",
            bindings: Vec::new(),
            target: EffectTarget::Frame,
            blend: EffectBlend::Replace,
            vertices: 0..3,
            area: Some(bounds),
        };
        let mut scene = Scene::default();
        let effect = BackdropEffect {
            bounds,
            textures: Vec::new(),
            steps: vec![fill],
        };
        paint(&mut scene, effect, 64.);
        scene.insert_primitive(quad(0., 0., 32., 64., gpui::red()));
        scene.finish();
        let image = WgpuHeadlessRenderer::new()?.render_scene_to_image(&scene, size())?;
        assert_eq!([16, 48].map(|x| pixel(&image, x, 32)), [RED, BLUE]);
        Ok(())
    }

    #[test]
    fn only_effects_that_draw_what_they_read_use_the_copy() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        // It inverts the colors three times, first from the frame to a texture.
        paint(&mut scene, inversion_chain(2), 64.);
        paint(
            &mut scene,
            test_effects::inversion([0., 0., 32., 64.], SIZE),
            64.,
        );
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, size())?;
        assert_eq!(pixel(&image, 8, 32), RED);
        assert_eq!(pixel(&image, 48, 32), CYAN);

        let effects = &renderer.core.effects;
        let copy = effects.snapshot.clone().context("missing copy")?;
        let copy = effects.views[&copy]
            .all
            .as_ref()
            .context("missing copy view")?;
        let reads_copy = |resources: &&ResourceList| {
            let is_copy =
                |resource: &Resource| matches!(resource, Resource::Texture(view) if view == copy);
            resources.iter().any(is_copy)
        };
        assert_eq!(
            effects
                .groups
                .values()
                .flat_map(|inner| inner.keys())
                .filter(reads_copy)
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn offscreen_reads_fall_back_to_copy_only_targets() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let scene = rotation_scene(SIZE);
        let direct = renderer.render_scene_to_image(&scene, size())?;
        let target = renderer.render_target.as_ref().unwrap();
        let texture = renderer
            .core
            .resources
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("copy_only_frame"),
                size: target.texture.size(),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: target.texture.format(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
        let view = texture.create_view(&Default::default());
        renderer.render_target = Some(OffscreenRenderTarget { texture, view });
        let copied = renderer.render_scene_to_image(&scene, size())?;
        assert!(renderer.core.effects.snapshot.is_some());
        assert_eq!(copied, direct);
        Ok(())
    }

    #[test]
    fn switching_between_compute_and_in_place_reads_releases_the_snapshot() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        for _ in 0..2 {
            let image = renderer.render_scene_to_image(&scene(gpui::red(), 48.), size())?;
            assert_eq!(pixel(&image, 12, 12), CYAN);
            assert!(renderer.core.effects.snapshot.is_some());
            let image = renderer.render_scene_to_image(&rotation_scene(SIZE), size())?;
            assert_eq!(pixel(&image, 12, 12), BLUE);
            assert!(renderer.core.effects.snapshot.is_none());
        }
        Ok(())
    }

    #[test]
    fn effect_chain_reuses_only_finished_targets() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(&mut scene, inversion_chain(6), 64.);
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, size())?;
        assert!(image.pixels().iter().all(|pixel| *pixel == CYAN));
        assert_eq!(renderer.core.effects.pool.len(), 2);
        Ok(())
    }

    #[test]
    fn later_mip_reads_keep_a_target_live() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut effect = inversion_chain(3);
        let EffectStep::Draw { bindings, .. } = &mut effect.steps[3] else {
            unreachable!()
        };
        bindings[1] = EffectBinding::TextureMip(0, 0);
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(&mut scene, effect, 64.);
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, size())?;
        assert!(image.pixels().iter().all(|pixel| *pixel == RED));
        assert_eq!(renderer.core.effects.pool.len(), 3);
        Ok(())
    }

    #[test]
    fn only_a_first_draw_that_clears_the_entire_texture_can_reuse_storage() {
        let mut effect = inversion_chain(5);
        let EffectStep::Draw { area, .. } = &mut effect.steps[2] else {
            unreachable!()
        };
        *area = Some(effect.bounds);
        effect.textures[3].mip_levels = 2;
        let mut compute = test_effects::channel_rotation([0., 0., 64., 64.], SIZE)
            .steps
            .remove(0);
        let EffectStep::Compute { target, .. } = &mut compute else {
            unreachable!()
        };
        *target = EffectTarget::Texture { index: 4, mip: 0 };
        effect.steps[4] = compute;
        let aliases = gpui::effect_texture_aliases(&effect.textures, &effect.steps);
        assert_eq!(aliases.as_slice(), &[None, None, None, None, None]);
    }

    fn rotation_scene(effect_size: [u32; 2]) -> Scene {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::channel_rotation([0., 0., 64., 64.], effect_size),
            64.,
        );
        scene.finish();
        scene
    }

    #[test]
    fn effect_pool_evicts_oldest_idle_textures_over_budget() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let bytes_32 = 32 * 32 * 4;
        let bytes_48 = 48 * 48 * 4;
        let bytes_64 = 64 * 64 * 4;
        let budget = bytes_48 + bytes_64;
        assert!(bytes_32 + bytes_48 <= budget);
        assert!(bytes_32 + bytes_48 + bytes_64 > budget);
        renderer.core.effects.pool.bytes_limit = budget;

        // Frames that draw everything keep nothing else.
        let everything = Some(Bounds::new(Default::default(), size()));
        renderer.render_scene_damaged(&rotation_scene([32, 32]), size(), everything)?;
        renderer.render_scene_damaged(&rotation_scene([48, 48]), size(), everything)?;
        assert_eq!(renderer.core.effects.pool.len(), 2);

        renderer.render_scene_damaged(&rotation_scene([64, 64]), size(), everything)?;
        let sizes: Vec<[u32; 2]> = renderer
            .core
            .effects
            .pool
            .iter()
            .map(|pooled| pooled.key.size)
            .collect();
        let pooled_bytes = renderer.core.effects.pool.bytes();
        assert!(pooled_bytes <= budget);
        assert_eq!(sizes.len(), 2);
        assert!(sizes.contains(&[48, 48]));
        assert!(sizes.contains(&[64, 64]));
        assert!(!sizes.contains(&[32, 32]));

        let len_before = renderer.core.effects.pool.len();
        renderer.render_scene_damaged(&rotation_scene([64, 64]), size(), everything)?;
        assert_eq!(renderer.core.effects.pool.len(), len_before);
        Ok(())
    }

    #[test]
    fn effect_pool_returns_to_budget_on_the_first_frame_without_effects() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        renderer.core.effects.pool.bytes_limit = 64 * 64 * 4;
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
        for x in [0., 32.] {
            paint(
                &mut scene,
                test_effects::channel_rotation([x, 0., 32., 64.], SIZE),
                64.,
            );
        }
        scene.finish();

        renderer.render_scene(&scene, size())?;
        assert_eq!(renderer.core.effects.pool.len(), 2);
        let everything = Some(Bounds::new(Default::default(), size()));
        renderer.render_scene_damaged(&Scene::default(), size(), everything)?;
        assert_eq!(renderer.core.effects.pool.len(), 1);
        let retained = renderer
            .core
            .effects
            .pool
            .iter()
            .next()
            .unwrap()
            .texture
            .clone();

        let image = renderer.render_scene_to_image(&scene, size())?;
        let pool = &renderer.core.effects.pool;
        assert!(pool.iter().any(|pooled| pooled.texture == retained));
        assert_eq!(pixel(&image, 16, 32), BLUE);
        assert_eq!(pixel(&image, 48, 32), BLUE);
        Ok(())
    }

    #[test]
    fn a_full_frame_keeps_only_the_textures_that_it_used() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let sizes = |renderer: &WgpuHeadlessRenderer| -> Vec<_> {
            let pool = renderer.core.effects.pool.iter();
            pool.map(|pooled| pooled.key.size).collect()
        };
        // An effect that grows has textures of another size in each frame.
        for side in [32, 40, 48] {
            let image = renderer.render_scene_to_image(&rotation_scene([side, side]), size())?;
            assert_eq!(pixel(&image, 32, 32), BLUE);
            assert_eq!(sizes(&renderer), [[side, side]]);
        }
        renderer.render_scene(&Scene::default(), size())?;
        assert!(sizes(&renderer).is_empty());
        assert!(renderer.core.effects.views.is_empty());
        Ok(())
    }

    #[test]
    fn effect_pool_keeps_latest_run_textures_even_above_budget() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        renderer.core.effects.pool.bytes_limit = 1;
        renderer.render_scene(&rotation_scene([64, 64]), size())?;
        assert_eq!(renderer.core.effects.pool.len(), 1);
        let pooled = renderer.core.effects.pool.iter().next().unwrap();
        assert_eq!(pooled.key.size, [64, 64]);
        assert!(!pooled.is_in_use());

        renderer.core.effects.release_temporaries();
        assert!(renderer.core.effects.pool.is_empty());
        assert!(renderer.core.effects.snapshot.is_none());
        Ok(())
    }

    #[test]
    fn rotating_over_budget_effects_do_not_thrash_the_pool() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let pairs = [(32, 48), (48, 64), (64, 32)];
        renderer.core.effects.pool.bytes_limit = (48 * 48 + 64 * 64) * 4;
        let everything = Some(Bounds::new(Default::default(), size()));
        let mut rounds = Vec::new();
        for _ in 0..4 {
            for (first, second) in pairs {
                let mut scene = Scene::default();
                scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
                for side in [first, second] {
                    paint(
                        &mut scene,
                        test_effects::channel_rotation([0., 0., 64., 64.], [side, side]),
                        64.,
                    );
                }
                scene.finish();
                renderer.render_scene_damaged(&scene, size(), everything)?;
            }
            let mut textures: Vec<_> = renderer
                .core
                .effects
                .pool
                .iter()
                .map(|pooled| (pooled.key.size, pooled.texture.clone()))
                .collect();
            textures.sort_by_key(|(size, _)| *size);
            rounds.push(textures);
        }
        assert_eq!(rounds[3].len(), 3);
        assert!(rounds[2..].iter().all(|textures| *textures == rounds[2]));
        Ok(())
    }

    #[test]
    fn release_programs_evicts_dropped_compute_pipelines_and_building_keys() {
        let dropped = Arc::new(gpui::EffectProgram {
            label: "dropped_compute".into(),
            source: "@compute @workgroup_size(1) fn main() {}".into(),
        });
        let kept = Arc::new(gpui::EffectProgram {
            label: "kept_compute".into(),
            source: "@compute @workgroup_size(1) fn main() {}".into(),
        });
        let dropped_source = EffectSource::Program(dropped.clone());
        let kept_source = EffectSource::Program(kept.clone());
        let dropped_key: ComputeKey = (dropped_source.key(), "main", LayoutEntries::new());
        let kept_key: ComputeKey = (kept_source.key(), "main", LayoutEntries::new());

        let mut pipelines = EffectPipelines::default();
        pipelines.programs.watch(&dropped_source);
        pipelines.programs.watch(&kept_source);
        pipelines
            .computes
            .insert(dropped_key.clone(), Err("dropped".into()));
        pipelines
            .computes
            .insert(kept_key.clone(), Err("kept".into()));
        pipelines
            .building
            .insert(PipelineKey::Compute(dropped_key.clone()));
        pipelines
            .building
            .insert(PipelineKey::Compute(kept_key.clone()));

        drop(dropped_source);
        drop(dropped);
        pipelines.release_programs();

        assert!(!pipelines.computes.contains_key(&dropped_key));
        assert!(pipelines.computes.contains_key(&kept_key));
        assert!(
            !pipelines
                .building
                .contains(&PipelineKey::Compute(dropped_key))
        );
        assert!(pipelines.building.contains(&PipelineKey::Compute(kept_key)));
        drop(kept_source);
        drop(kept);
    }

    #[test]
    fn disjoint_effects_deduplicate_pipelines_and_reuse_bind_groups() -> anyhow::Result<()> {
        static MULTI_STEP: EffectShader = EffectShader {
            label: "disjoint_multi_step",
            half_source: None,
            source: "
                @group(0) @binding(0) var src: texture_2d<f32>;
                @group(0) @binding(1) var dst: texture_storage_2d<rgba8unorm, write>;
                @group(0) @binding(2) var<uniform> tint: vec4f;

                @compute @workgroup_size(8, 8)
                fn stage_a(@builtin(global_invocation_id) id: vec3u) {
                    let size = textureDimensions(dst);
                    if (id.x >= size.x || id.y >= size.y) { return; }
                    let c = textureLoad(src, vec2i(id.xy), 0);
                    textureStore(dst, vec2i(id.xy), vec4f(c.rgb * 0.5 + tint.rgb * 0.5, 1.0));
                }

                @compute @workgroup_size(8, 8)
                fn stage_b(@builtin(global_invocation_id) id: vec3u) {
                    let size = textureDimensions(dst);
                    if (id.x >= size.x || id.y >= size.y) { return; }
                    let c = textureLoad(src, vec2i(id.xy), 0);
                    textureStore(dst, vec2i(id.xy), vec4f(1.0 - c.rgb, 1.0));
                }

                @group(0) @binding(0) var out_tex: texture_2d<f32>;

                @vertex
                fn vs_full(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                    return vec4f(f32(i & 1u) * 4. - 1., f32(i >> 1u) * 4. - 1., 0., 1.);
                }

                @fragment
                fn fs_copy(@builtin(position) pos: vec4f) -> @location(0) vec4f {
                    return textureLoad(out_tex, vec2i(pos.xy) % vec2i(8, 8), 0);
                }
            ",
        };

        let mut renderer = WgpuHeadlessRenderer::new()?;
        let make_effect = |area: [f32; 4], tint: [f32; 4]| BackdropEffect {
            bounds: Bounds {
                origin: gpui::point(ScaledPixels(area[0]), ScaledPixels(area[1])),
                size: gpui::size(ScaledPixels(area[2]), ScaledPixels(area[3])),
            },
            textures: vec![
                EffectTexture {
                    size: [8, 8],
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
                EffectTexture {
                    size: [8, 8],
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
            ],
            steps: vec![
                EffectStep::Compute {
                    shader: MULTI_STEP,
                    entry: "stage_a",
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: [1, 1],
                    bindings: vec![
                        EffectBinding::FramePixel,
                        EffectBinding::Target,
                        EffectBinding::Uniform(tint.into()),
                    ],
                },
                EffectStep::Compute {
                    shader: MULTI_STEP,
                    entry: "stage_b",
                    target: EffectTarget::Texture { index: 1, mip: 0 },
                    workgroups: [1, 1],
                    bindings: vec![EffectBinding::Texture(0), EffectBinding::Target],
                },
                EffectStep::Draw {
                    shader: MULTI_STEP,
                    vertex: "vs_full",
                    fragment: "fs_copy",
                    target: EffectTarget::Frame,
                    blend: EffectBlend::Replace,
                    vertices: 0..3,
                    area: Some(Bounds {
                        origin: gpui::point(ScaledPixels(area[0]), ScaledPixels(area[1])),
                        size: gpui::size(ScaledPixels(area[2]), ScaledPixels(area[3])),
                    }),
                    bindings: vec![EffectBinding::Texture(1)],
                },
            ],
        };

        let make_scene = |tint: [f32; 4]| {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0., 0., 64., 64., gpui::red()));
            for tile in [
                [4., 4., 12., 12.],
                [24., 4., 12., 12.],
                [4., 24., 12., 12.],
                [24., 24., 12., 12.],
            ] {
                paint(&mut scene, make_effect(tile, tint), 64.);
            }
            scene.finish();
            scene
        };

        // Frame 1 populates pipeline, texture view, and bind-group caches.
        let img1 = renderer.render_scene_to_image(&make_scene([0.0, 1.0, 0.0, 1.0]), size())?;
        // Red (1,0,0) -> stage_a with green (0,1,0) => (0.5, 0.5, 0) -> stage_b invert => (0.5, 0.5, 1.0) in RGBA
        // => BGRA ~ [255, 127/128, 127/128, 255].
        for (x, y) in [(8, 8), (28, 8), (8, 28), (28, 28)] {
            let px = pixel(&img1, x, y);
            assert_eq!(px[0], 255);
            assert!((126..=129).contains(&px[1]), "unexpected G: {px:?}");
            assert!((126..=129).contains(&px[2]), "unexpected R: {px:?}");
            assert_eq!(px[3], 255);
        }

        // Frame 2 changes uniform data while keeping structure identical:
        // must reuse bind groups for all non-frame-sampling steps, and set each compute/draw
        // pipeline only once across all 4 disjoint effects.
        let bg_before = renderer.core.effects.bind_group_creations;
        let comp_sets_before = renderer.core.effects.compute_pipeline_sets;
        let draw_sets_before = renderer.core.effects.draw_pipeline_sets;
        let img2 = renderer.render_scene_to_image(&make_scene([0.0, 0.0, 1.0, 1.0]), size())?;

        // `stage_a` samples the render target directly (`samples_frame == true`), so it creates 4
        // bind groups (one per effect); `stage_b` (4) and `fs_copy` (4) all hit the cache (0 new).
        assert_eq!(renderer.core.effects.bind_group_creations - bg_before, 4);
        // 4 disjoint effects * 2 compute stages -> only 2 compute pipeline sets (breadth-first!).
        assert_eq!(
            renderer.core.effects.compute_pipeline_sets - comp_sets_before,
            2
        );
        // 4 disjoint effects * 1 frame draw -> only 1 draw pipeline set.
        assert_eq!(
            renderer.core.effects.draw_pipeline_sets - draw_sets_before,
            1
        );

        // Red (1,0,0) -> stage_a with blue (0,0,1) => (0.5, 0, 0.5) -> stage_b invert => (0.5, 1.0, 0.5) in RGBA
        // => BGRA ~ [127/128, 255, 127/128, 255].
        for (x, y) in [(8, 8), (28, 8), (8, 28), (28, 28)] {
            let px = pixel(&img2, x, y);
            assert!((126..=129).contains(&px[0]), "unexpected B: {px:?}");
            assert_eq!(px[1], 255);
            assert!((126..=129).contains(&px[2]), "unexpected R: {px:?}");
            assert_eq!(px[3], 255);
        }
        Ok(())
    }
}
