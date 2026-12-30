//! Runs [`gpui::BackdropEffect`]s: copies the frame below each effect, then runs its compute and draw steps.

use std::{
    collections::HashMap,
    rc::{Rc, Weak},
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
use gpui_util::defer;
use windows::Win32::Graphics::{
    Direct3D::{
        D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, D3D11_SRV_DIMENSION_BUFFEREX,
        D3D11_SRV_DIMENSION_TEXTURE2D,
    },
    Direct3D11::*,
    Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_TYPELESS,
        DXGI_SAMPLE_DESC,
    },
};

use super::effect_shaders::{Bytecode, COMPILER, CONSTANTS_SLOT, Program};
use super::{SharedShaders, create_immutable_constant_buffer, rect};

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
const MAX_CACHED_BUFFER_BYTES: usize = 256;
/// Caps how many small cached buffers are retained across steps in a frame.
const MAX_CACHED_BUFFERS: usize = 64;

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
    fixed: Option<FixedState>,
    snapshot: Option<Rc<Texture>>,
    #[cfg(test)]
    pub(super) dispatches: usize,
    #[cfg(test)]
    pub(super) buffer_maps: usize,
    #[cfg(test)]
    pub(super) vs_srv_unbinds: usize,
    pub(super) pool: EffectTexturePool<EffectTexture, Rc<Texture>>,
    images: HashMap<*const EffectImage, CachedImage>,
    buffers: Vec<PooledBuffer>,
    resolved: Vec<Resource>,
    wanted: Vec<Wanted>,
}

/// What a step runs.
type Wanted = (EffectSource, EffectEntryPoints);

#[derive(Clone)]
enum Shaders {
    Draw(ID3D11VertexShader, ID3D11PixelShader),
    Compute(ID3D11ComputeShader),
}

/// The shaders of effects that one device created, or `None` for those that it can't.
#[derive(Default)]
pub(super) struct EffectShaders {
    programs: HashMap<Program, Option<Shaders>>,
    /// The generated shaders in `programs`.
    generated: EffectPrograms,
}

/// State objects that are the same for every effect.
#[derive(Clone)]
struct FixedState {
    sampler: Option<ID3D11SamplerState>,
    replace: ID3D11BlendState,
    source_over: ID3D11BlendState,
    zero_constants: Option<ID3D11Buffer>,
}

/// Deduplicates fixed pipeline state across consecutive draw steps of a single effect run.
#[derive(Default)]
struct DrawPassState {
    initialized: bool,
    blend: Option<EffectBlend>,
    viewport: Option<[u32; 2]>,
    zero_constants_bound: bool,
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
    texture: Rc<Texture>,
}

/// A buffer that gets new contents when its uploaded values change.
struct PooledBuffer {
    kind: BufferKind,
    bytes: usize,
    buffer: ID3D11Buffer,
    view: Option<ID3D11ShaderResourceView>,
    in_use: bool,
    used_this_frame: bool,
    last_frame: u64,
    cached_values: Vec<u32>,
}

impl PooledBuffer {
    fn matches(&self, values: &[f32]) -> bool {
        self.cached_values.len() == values.len()
            && self
                .cached_values
                .iter()
                .zip(values)
                .all(|(&cached, value)| cached == value.to_bits())
    }

    fn remember(&mut self, values: &[f32], cacheable: bool) {
        self.cached_values.clear();
        if cacheable {
            self.cached_values
                .extend(values.iter().map(|value| value.to_bits()));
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

enum Resource {
    Texture(Option<ID3D11ShaderResourceView>),
    Target(Option<ID3D11UnorderedAccessView>),
    Sampler(Option<ID3D11SamplerState>),
    Uniform(Option<ID3D11Buffer>),
    Storage(Option<ID3D11ShaderResourceView>),
}

/// Whether `effect` writes or reads a kept image.
fn uses_kept_image(effect: &BackdropEffect) -> bool {
    effect
        .steps
        .iter()
        .flat_map(EffectStep::bindings)
        .any(|binding| {
            matches!(binding, EffectBinding::Image(image)
                if matches!(image.contents, EffectContents::Kept))
        })
}

fn drawn_area(placed: &PlacedEffect, [width, height]: [u32; 2]) -> Option<DamageRegion> {
    effect_scissor(placed.effect.bounds, Some(&placed.clip), width, height).map(DamageRegion::from)
}

/// Whether the effect may draw in one of `regions`.
fn draws_in(placed: &PlacedEffect, size: [u32; 2], regions: &[DamageRegion]) -> bool {
    drawn_area(placed, size).is_some_and(|area| {
        regions
            .iter()
            .any(|region| !area.intersect(*region).is_empty())
    })
}

impl Effects {
    pub(super) fn new(
        device: &ID3D11Device,
        shaders: Arc<SharedShaders>,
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
            fixed: None,
            snapshot: None,
            #[cfg(test)]
            dispatches: 0,
            #[cfg(test)]
            buffer_maps: 0,
            #[cfg(test)]
            vs_srv_unbinds: 0,
            pool: EffectTexturePool::default(),
            images: HashMap::new(),
            buffers: Vec::new(),
            resolved: Vec::new(),
            wanted: Vec::new(),
        }
    }

    /// Lets go of everything that belongs to the device.
    pub(super) fn release(&mut self) {
        self.shaders = Arc::default();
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
        self.buffers.clear();
        self.buffers.shrink_to_fit();
        self.resolved.clear();
        self.resolved.shrink_to_fit();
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
        if !self.buffers.is_empty() || self.buffers.capacity() > 0 {
            self.buffers.clear();
            self.buffers.shrink_to_fit();
            released = true;
        }
        self.resolved.clear();
        self.resolved.shrink_to_fit();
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
        self.buffers.len()
    }

    /// Starts over on a new device. Compiled shaders are kept, so nothing has to wait for them again.
    pub(super) fn recreate(&mut self, device: &ID3D11Device, shaders: Arc<SharedShaders>) {
        let bytes_limit = self.pool.bytes_limit;
        *self = Self {
            on_ready: self.on_ready.take(),
            ..Self::new(device, shaders, self.waits_for_shaders)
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
        if let Err(error) =
            self.collect_wanted(&effect.textures, &effect.steps, None, 0, &mut wanted)
        {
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
        scene: &Scene,
        frame: &Frame<'_>,
    ) -> Result<(Vec<bool>, bool)> {
        self.release_programs();
        let has_effects = scene.customs.iter().any(|custom| custom.effect().is_some());
        if !has_effects && self.pool.frame() == 0 {
            return Ok((Vec::new(), false));
        }
        self.release_unused(has_effects);
        self.incomplete = false;
        let waits_since = self.waits_since.take();
        if !has_effects {
            return Ok((Vec::new(), false));
        }
        if !self.supported {
            if !std::mem::replace(&mut self.warned_unsupported, true) {
                log::warn!(
                    "the GPU has no compute shaders that write textures, so backdrop effects are not drawn"
                );
            }
            return Ok((Vec::new(), false));
        }

        let was_supported = self.supported();
        self.has_broken_shader = false;
        let (mut visible, mut drawable, mut reads_frame) = (false, false, false);
        let mut lacks_part_of_group = false;
        // An app knows from `state` whether a generated shader can be drawn. Only the other effects decide whether it
        // has to do without effects.
        let (mut decides, mut lacks_shaders) = (false, false);
        let mut runs = Vec::with_capacity(scene.customs.len());
        let mut wanted = std::mem::take(&mut self.wanted);
        for custom in &scene.customs {
            let Some(placed) = custom.effect() else {
                runs.push(false);
                continue;
            };
            if drawn_area(placed, frame.size).is_none() {
                runs.push(false);
                continue;
            }
            visible = true;
            let effect = &placed.effect;
            wanted.clear();
            let checked =
                self.collect_wanted(&effect.textures, &effect.steps, None, 0, &mut wanted);
            let is_generated = |(source, _): &Wanted| matches!(source, EffectSource::Program(_));
            let is_fixed = !wanted.iter().any(is_generated);
            decides |= is_fixed;
            let ready = match checked.and_then(|()| self.prepare(device, &wanted)) {
                Ok(ready) => ready,
                Err(error) => {
                    self.report(format!("{error:#}"));
                    runs.push(false);
                    continue;
                }
            };
            drawable |= ready && is_fixed;
            lacks_shaders |= !ready && is_fixed;
            self.incomplete |= !ready;
            // A kept image joins the effects around a group. A frame with only some of them shows a hole, or the
            // group without its mask or opacity.
            lacks_part_of_group |= !ready && uses_kept_image(effect);
            let runs_now = ready && draws_in(placed, frame.size, frame.regions);
            reads_frame |= runs_now && effect.steps.iter().any(EffectStep::reads_frame);
            runs.push(runs_now);
        }
        wanted.clear();
        self.wanted = wanted;

        if !visible {
            return Ok((runs, false));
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
        if reads_frame {
            self.ensure_snapshot(device, frame.texture)?;
        } else if !scene
            .customs
            .iter()
            .filter_map(PaintCustom::effect)
            .any(|placed| placed.effect.steps.iter().any(EffectStep::reads_frame))
        {
            self.snapshot = None;
        }
        Ok((runs, holds_frame))
    }

    /// Forgets the generated shaders that are gone.
    fn release_programs(&mut self) {
        COMPILER.release_programs();
        let EffectShaders {
            programs,
            generated,
        } = &mut *self.shaders.effects();
        generated.release(|source| programs.retain(|program, _| program.source != source));
    }

    fn release_unused(&mut self, has_effects: bool) {
        self.pool.begin_frame(IDLE_FRAMES);
        let frame = self.pool.frame();
        self.buffers
            .retain(|pooled| pooled.last_frame + IDLE_FRAMES >= frame);
        for pooled in &mut self.buffers {
            pooled.in_use = false;
            pooled.used_this_frame = false;
        }
        self.images
            .retain(|_, image| image.owner.strong_count() > 0);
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

    /// Checks whether a step's shaders are compiled and cached without cloning COM shader pointers
    /// on the fast path.
    fn shader_ready(
        &mut self,
        device: &ID3D11Device,
        source: &EffectSource,
        entry_points: EffectEntryPoints,
    ) -> Result<bool> {
        let program = Program::new(source, entry_points);
        let is_fixed = matches!(source, EffectSource::Shader(_));
        if let Some(known) = self.shaders.effects().programs.get(&program) {
            return match known {
                Some(_) => Ok(true),
                None => {
                    self.has_broken_shader |= is_fixed;
                    anyhow::bail!(cant_run(source, entry_points))
                }
            };
        }
        Ok(self.shaders(device, source, entry_points)?.is_some())
    }

    /// Checks `steps` and adds what they run to `wanted`, also for the images that they need and that aren't drawn yet.
    fn collect_wanted(
        &self,
        textures: &[EffectTexture],
        steps: &[EffectStep],
        image: Option<EffectTexture>,
        depth: usize,
        wanted: &mut Vec<Wanted>,
    ) -> Result<()> {
        anyhow::ensure!(
            depth <= MAX_EFFECT_IMAGE_DEPTH,
            "nested effect images exceed maximum depth of {MAX_EFFECT_IMAGE_DEPTH}"
        );
        for texture in textures {
            texture.validate(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)?;
        }
        for step in steps {
            check_step(step, textures, image)?;
            wanted.push(step.shader());
            for binding in step.bindings() {
                let EffectBinding::Image(image) = binding else {
                    continue;
                };
                if self.images.contains_key(&Rc::as_ptr(image)) {
                    continue;
                }
                image
                    .texture
                    .validate(D3D11_REQ_TEXTURE2D_U_OR_V_DIMENSION)?;
                if let EffectContents::Steps { textures, steps } = &image.contents {
                    anyhow::ensure!(
                        steps.iter().all(|step| !step.reads_frame()
                            && !matches!(step.target(), EffectTarget::Frame | EffectTarget::Kept)),
                        "an effect image can't use the frame"
                    );
                    self.collect_wanted(textures, steps, Some(image.texture), depth + 1, wanted)?;
                }
            }
        }
        Ok(())
    }

    /// Returns the shaders of a step, or `None` while they are being compiled.
    fn shaders(
        &mut self,
        device: &ID3D11Device,
        source: &EffectSource,
        entry_points: EffectEntryPoints,
    ) -> Result<Option<Shaders>> {
        let program = Program::new(source, entry_points);
        let is_fixed = matches!(source, EffectSource::Shader(_));
        let known = self.shaders.effects().programs.get(&program).cloned();
        if let Some(shaders) = known {
            return match shaders {
                Some(shaders) => Ok(Some(shaders)),
                None => {
                    self.has_broken_shader |= is_fixed;
                    anyhow::bail!(cant_run(source, entry_points))
                }
            };
        }
        let compiled = if self.waits_for_shaders {
            COMPILER.wait(program, source)
        } else {
            match COMPILER.get(program, source) {
                Some(compiled) => compiled,
                None => return Ok(None),
            }
        };
        let created = match compiled.as_ref() {
            Ok(bytecode) => create_shaders(device, bytecode)
                .with_context(|| format!("{}: {entry_points:?}", source.label())),
            Err(error) => Err(anyhow::anyhow!("{error}")),
        };
        let mut shared = self.shaders.effects();
        shared.generated.watch(source);
        shared
            .programs
            .insert(program, created.as_ref().ok().cloned());
        drop(shared);
        match created {
            Ok(shaders) => Ok(Some(shaders)),
            Err(error) => {
                self.has_broken_shader |= is_fixed;
                // The effect fails with a shorter message from now on.
                self.reported.push(cant_run(source, entry_points));
                Err(error)
            }
        }
    }

    fn fixed(&mut self, device: &ID3D11Device) -> Result<FixedState> {
        if let Some(fixed) = &self.fixed {
            return Ok(fixed.clone());
        }
        let fixed = FixedState::new(device)?;
        self.fixed = Some(fixed.clone());
        Ok(fixed)
    }

    fn ensure_snapshot(&mut self, device: &ID3D11Device, frame: &ID3D11Texture2D) -> Result<()> {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the texture is live and the description is written before the call returns.
        unsafe { frame.GetDesc(&mut description) };
        let size = [description.Width, description.Height];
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
    /// Leaves its own state bound to `context`.
    pub(super) fn run(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        frame: &Frame<'_>,
        placed: &PlacedEffect,
    ) {
        self.pool.begin_run();
        if let Err(error) = self.run_steps(device, context, frame, placed) {
            self.report(format!("{error:#}"));
        }
        self.pool.end_run();
    }

    fn run_steps(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        frame: &Frame<'_>,
        placed: &PlacedEffect,
    ) -> Result<()> {
        let effect = &placed.effect;
        for step in &effect.steps {
            for binding in step.bindings() {
                if let EffectBinding::Image(image) = binding {
                    self.prepare_image(device, context, image)?;
                }
            }
        }
        let (textures, first) = match self.pool.filtered(placed) {
            Some(hit) => hit,
            None => (self.allocate(device, &effect.textures, &effect.steps)?, 0),
        };
        let snapshot = self.snapshot.clone();
        let sources = Sources {
            textures: &textures,
            snapshot: snapshot.as_ref(),
            image: None,
        };
        // The part of the frame that changed since it was last copied to the snapshot.
        let mut stale = Some(effect.bounds);
        let mut draw_state = DrawPassState::default();
        for step in &effect.steps[first..] {
            if step.reads_frame()
                && let Some(area) = stale.take()
            {
                let snapshot = snapshot.as_ref().context("the frame isn't available")?;
                copy_area(context, frame, &snapshot.texture, area);
            }
            match step {
                EffectStep::Compute { .. } => {
                    self.compute(device, context, step, &sources)?;
                    draw_state = DrawPassState::default();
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
                            device,
                            context,
                            step,
                            &sources,
                            frame.view,
                            frame.size,
                            scissors.as_slice(),
                            &mut draw_state,
                        )?;
                        stale = Some(stale.map_or(area, |stale| stale.union(&area)));
                    }
                }
                EffectStep::Draw { .. } | EffectStep::Program { .. } => {
                    self.draw_offscreen(device, context, step, &sources, &mut draw_state)?;
                }
            }
        }
        self.pool.save_filter(placed, &textures, Rc::ptr_eq);
        Ok(())
    }

    fn allocate(
        &mut self,
        device: &ID3D11Device,
        descriptions: &[EffectTexture],
        steps: &[EffectStep],
    ) -> Result<Vec<Rc<Texture>>> {
        let create = |description| Texture::for_effect(device, description).map(Rc::new);
        self.pool.allocate_slots(descriptions, steps, || {}, create)
    }

    fn prepare_image(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        image: &Rc<EffectImage>,
    ) -> Result<()> {
        self.prepare_image_with_depth(device, context, image, 0)
    }

    fn prepare_image_with_depth(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        image: &Rc<EffectImage>,
        depth: usize,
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
                    device,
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
                let texture = Texture::for_effect(device, description)?;
                if let Some(target) = &texture.mip(0)?.target {
                    // SAFETY: the view belongs to this device.
                    unsafe { context.ClearRenderTargetView(target, &[0.0; 4]) };
                }
                Rc::new(texture)
            }
            EffectContents::Steps { textures, steps } => {
                for binding in steps.iter().flat_map(EffectStep::bindings) {
                    if let EffectBinding::Image(image) = binding {
                        self.prepare_image_with_depth(device, context, image, depth + 1)?;
                    }
                }
                let texture = Rc::new(Texture::for_effect(device, description)?);
                let scope = self.pool.push_scope();
                let result = self.allocate(device, textures, steps).and_then(|textures| {
                    let sources = Sources {
                        textures: &textures,
                        snapshot: None,
                        image: Some(&texture),
                    };
                    let mut draw_state = DrawPassState::default();
                    for step in steps {
                        match step {
                            EffectStep::Compute { .. } => {
                                self.compute(device, context, step, &sources)?;
                                draw_state = DrawPassState::default();
                            }
                            EffectStep::Draw { .. } | EffectStep::Program { .. } => {
                                self.draw_offscreen(
                                    device,
                                    context,
                                    step,
                                    &sources,
                                    &mut draw_state,
                                )?;
                            }
                        }
                    }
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

    fn compute(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        step: &EffectStep,
        sources: &Sources<'_>,
    ) -> Result<()> {
        let result = self.compute_inner(device, context, step, sources);
        self.return_buffers();
        result
    }

    fn compute_inner(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        step: &EffectStep,
        sources: &Sources<'_>,
    ) -> Result<()> {
        let EffectStep::Compute {
            workgroups: [x, y], ..
        } = step
        else {
            anyhow::bail!("not a compute step");
        };
        let (source, entry_points) = step.shader();
        let Some(Shaders::Compute(shader)) = self.shaders(device, &source, entry_points)? else {
            anyhow::bail!("the shader isn't ready");
        };
        self.resolve_into(device, context, step, sources)?;
        let constants = self.constants(device, context, [*x, *y, 1])?;
        let mut max_cs_srv = 0usize;
        let mut bound_uav = false;
        // SAFETY: everything belongs to this device, and the slices outlive the calls. A resource can't be bound for
        // writing and reading at once, so the last target is unbound first and this one afterwards.
        unsafe {
            context.OMSetRenderTargets(None, None);
            context.CSSetShader(&shader, None);
            context.CSSetConstantBuffers(CONSTANTS_SLOT, Some(&[constants]));
            for (slot, resource) in self.resolved.iter().enumerate() {
                let slot_u32 = slot as u32;
                match resource {
                    Resource::Texture(view) | Resource::Storage(view) => {
                        context.CSSetShaderResources(slot_u32, Some(std::slice::from_ref(view)));
                        max_cs_srv = slot + 1;
                    }
                    Resource::Target(view) => {
                        context.CSSetUnorderedAccessViews(0, 1, Some(view), None);
                        bound_uav = true;
                    }
                    Resource::Sampler(sampler) => {
                        context.CSSetSamplers(slot_u32, Some(std::slice::from_ref(sampler)));
                    }
                    Resource::Uniform(buffer) => {
                        context.CSSetConstantBuffers(slot_u32, Some(std::slice::from_ref(buffer)));
                    }
                }
            }
            context.Dispatch(*x, *y, 1);
            if bound_uav {
                context.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            }
            if max_cs_srv > 0 {
                unbind_shader_resources(max_cs_srv, |slot, unbound| {
                    context.CSSetShaderResources(slot, Some(unbound));
                });
            }
        }
        #[cfg(test)]
        {
            self.dispatches += 1;
        }
        Ok(())
    }

    fn draw_offscreen(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        step: &EffectStep,
        sources: &Sources<'_>,
        draw_state: &mut DrawPassState,
    ) -> Result<()> {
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
                unsafe { context.ClearRenderTargetView(view, &[0.0; 4]) };
                Some([0, 0, size[0], size[1]])
            }
        };
        match whole {
            Some(scissor) => self.draw(
                device,
                context,
                step,
                sources,
                view,
                size,
                &[scissor.into()],
                draw_state,
            ),
            None => Ok(()),
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        step: &EffectStep,
        sources: &Sources<'_>,
        target: &Option<ID3D11RenderTargetView>,
        size: [u32; 2],
        scissors: &[DamageRegion],
        draw_state: &mut DrawPassState,
    ) -> Result<()> {
        let result = self.draw_inner(
            device, context, step, sources, target, size, scissors, draw_state,
        );
        self.return_buffers();
        result
    }

    #[expect(clippy::too_many_arguments)]
    fn draw_inner(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        step: &EffectStep,
        sources: &Sources<'_>,
        target: &Option<ID3D11RenderTargetView>,
        [width, height]: [u32; 2],
        scissors: &[DamageRegion],
        draw_state: &mut DrawPassState,
    ) -> Result<()> {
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
        let (source, entry_points) = step.shader();
        let Some(Shaders::Draw(vertex, fragment)) = self.shaders(device, &source, entry_points)?
        else {
            anyhow::bail!("the shader isn't ready");
        };
        anyhow::ensure!(target.is_some(), "can't draw to this format");
        let fixed = self.fixed(device)?;
        self.resolve_into(device, context, step, sources)?;
        let is_zero_constants = vertices.start == 0 && instances.start == 0;
        let constants = if is_zero_constants && draw_state.zero_constants_bound {
            None
        } else {
            Some(self.constants(device, context, [vertices.start, instances.start, 0])?)
        };
        let blend_state = match blend {
            EffectBlend::Replace => &fixed.replace,
            EffectBlend::SourceOver => &fixed.source_over,
        };
        let mut max_vs_srv = 0usize;
        let mut max_ps_srv = 0usize;
        // SAFETY: everything belongs to this device, and the slices outlive the calls.
        unsafe {
            // Without a depth buffer the depth test passes everywhere.
            context.OMSetRenderTargets(Some(std::slice::from_ref(target)), None);
            if !draw_state.initialized {
                context.OMSetDepthStencilState(None, 0);
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                draw_state.initialized = true;
            }
            if draw_state.blend != Some(blend) {
                context.OMSetBlendState(blend_state, None, u32::MAX);
                draw_state.blend = Some(blend);
            }
            if draw_state.viewport != Some([width, height]) {
                let viewport = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                context.RSSetViewports(Some(&[viewport]));
                draw_state.viewport = Some([width, height]);
            }
            context.VSSetShader(&vertex, None);
            context.PSSetShader(&fragment, None);
            if let Some(constants) = constants {
                context.VSSetConstantBuffers(CONSTANTS_SLOT, Some(&[constants]));
                draw_state.zero_constants_bound = is_zero_constants;
            }
            for (slot, resource) in self.resolved.iter().enumerate() {
                let slot_u32 = slot as u32;
                match resource {
                    Resource::Texture(view) => {
                        context.PSSetShaderResources(slot_u32, Some(std::slice::from_ref(view)));
                        max_ps_srv = slot + 1;
                    }
                    Resource::Sampler(sampler) => {
                        context.PSSetSamplers(slot_u32, Some(std::slice::from_ref(sampler)));
                    }
                    Resource::Uniform(buffer) => {
                        let buffer = Some(std::slice::from_ref(buffer));
                        context.VSSetConstantBuffers(slot_u32, buffer);
                        context.PSSetConstantBuffers(slot_u32, buffer);
                    }
                    Resource::Storage(view) => {
                        let view = Some(std::slice::from_ref(view));
                        context.VSSetShaderResources(slot_u32, view);
                        context.PSSetShaderResources(slot_u32, view);
                        max_vs_srv = slot + 1;
                        max_ps_srv = slot + 1;
                    }
                    Resource::Target(_) => {}
                }
            }
            for scissor in scissors {
                context.RSSetScissorRects(Some(&[rect(*scissor)]));
                context.DrawInstanced(
                    vertex_count,
                    instances.len() as u32,
                    vertices.start,
                    instances.start,
                );
            }
            if max_vs_srv > 0 {
                #[cfg(test)]
                {
                    self.vs_srv_unbinds += 1;
                }
                unbind_shader_resources(max_vs_srv, |slot, unbound| {
                    context.VSSetShaderResources(slot, Some(unbound));
                });
            }
            if max_ps_srv > 0 {
                unbind_shader_resources(max_ps_srv, |slot, unbound| {
                    context.PSSetShaderResources(slot, Some(unbound));
                });
            }
        }
        Ok(())
    }

    fn resolve_into(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        step: &EffectStep,
        sources: &Sources<'_>,
    ) -> Result<()> {
        let mut resolved = std::mem::take(&mut self.resolved);
        resolved.clear();
        let result = (|| -> Result<()> {
            for binding in step.resources() {
                resolved.push(self.resolve(device, context, binding, step.target(), sources)?);
            }
            Ok(())
        })();
        self.resolved = resolved;
        result
    }

    fn resolve(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        binding: &EffectBinding,
        target: EffectTarget,
        sources: &Sources<'_>,
    ) -> Result<Resource> {
        let texture = |index: usize| {
            sources
                .textures
                .get(index)
                .context("no such effect texture")
        };
        Ok(match binding {
            EffectBinding::Frame | EffectBinding::FramePixel => {
                let snapshot = sources.snapshot.context("the frame isn't available")?;
                Resource::Texture(snapshot.whole.clone())
            }
            EffectBinding::Texture(index) => Resource::Texture(texture(*index)?.whole.clone()),
            EffectBinding::TextureMip(index, mip) => {
                Resource::Texture(texture(*index)?.mip(*mip)?.source.clone())
            }
            EffectBinding::Image(image) => {
                let image = self.images.get(&Rc::as_ptr(image));
                let image = image.context("effect image wasn't prepared")?;
                Resource::Texture(image.texture.whole.clone())
            }
            EffectBinding::Target => {
                let mip = match target {
                    EffectTarget::Texture { index, mip } => texture(index)?.mip(mip)?,
                    EffectTarget::Image => sources.image.context("no image to write")?.mip(0)?,
                    EffectTarget::Frame | EffectTarget::Kept => {
                        anyhow::bail!("only a compute step's target is a storage texture")
                    }
                };
                anyhow::ensure!(mip.storage.is_some(), "a step can't write this format");
                Resource::Target(mip.storage.clone())
            }
            EffectBinding::LinearSampler => Resource::Sampler(self.fixed(device)?.sampler),
            EffectBinding::Uniform(values) => {
                let bytes = size_of_val(&**values).max(1).next_multiple_of(16);
                let buffer = self.buffer(device, context, BufferKind::Uniform, bytes, values)?;
                Resource::Uniform(Some(buffer.buffer.clone()))
            }
            EffectBinding::Storage(values) => {
                let bytes = size_of_val(&**values).max(4);
                let buffer = self.buffer(device, context, BufferKind::Storage, bytes, values)?;
                Resource::Storage(buffer.view.clone())
            }
        })
    }

    fn constants(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        [x, y, z]: [u32; 3],
    ) -> Result<Option<ID3D11Buffer>> {
        if [x, y, z] == [0, 0, 0] {
            return Ok(self.fixed(device)?.zero_constants);
        }
        let values = [x, y, z, 0].map(f32::from_bits);
        let buffer = self.buffer(device, context, BufferKind::Uniform, 16, &values)?;
        Ok(Some(buffer.buffer.clone()))
    }

    /// Returns a buffer of `bytes` that starts with `values`. Small repeated buffers reuse their
    /// already-uploaded GPU contents without remapping; otherwise a pooled buffer is rewritten via
    /// `D3D11_MAP_WRITE_DISCARD` so earlier steps keep their data.
    fn buffer(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        kind: BufferKind,
        bytes: usize,
        values: &[f32],
    ) -> Result<&PooledBuffer> {
        let frame = self.pool.frame();
        let cacheable = bytes <= MAX_CACHED_BUFFER_BYTES;
        if cacheable
            && let Some(hit) = self.buffers.iter().position(|pooled| {
                pooled.kind == kind && pooled.bytes == bytes && pooled.matches(values)
            })
        {
            let pooled = &mut self.buffers[hit];
            pooled.in_use = true;
            pooled.used_this_frame = true;
            pooled.last_frame = frame;
            return Ok(pooled);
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
        if let Err(error) =
            update_padded_f32_buffer(context, &self.buffers[index].buffer, bytes, values)
        {
            self.buffers.swap_remove(index);
            return Err(error);
        }
        let pooled = &mut self.buffers[index];
        pooled.in_use = true;
        pooled.used_this_frame = true;
        pooled.last_frame = frame;
        pooled.remember(values, cacheable);
        #[cfg(test)]
        {
            self.buffer_maps += 1;
        }
        Ok(pooled)
    }

    fn return_buffers(&mut self) {
        self.resolved.clear();
        for pooled in &mut self.buffers {
            pooled.in_use = false;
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
            buffer,
            view,
            in_use: false,
            used_this_frame: false,
            last_frame: 0,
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
    fn new(device: &ID3D11Device) -> Result<Self> {
        let sampler_description = D3D11_SAMPLER_DESC {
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
        let mut sampler = None;
        // SAFETY: the description and the output slot outlive the call.
        unsafe { device.CreateSamplerState(&sampler_description, Some(&mut sampler)) }
            .context("creating the effect sampler")?;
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
    mut set: impl FnMut(u32, &[Option<ID3D11ShaderResourceView>]),
) {
    const UNBOUND: [Option<ID3D11ShaderResourceView>; 16] = [const { None }; 16];
    let mut slot = 0usize;
    while slot < count {
        let chunk = (count - slot).min(UNBOUND.len());
        set(slot as u32, &UNBOUND[..chunk]);
        slot += chunk;
    }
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
        )),
        [compute] => {
            let mut shader = None;
            // SAFETY: the bytecode and the output slot outlive the call.
            unsafe { device.CreateComputeShader(compute, None, Some(&mut shader)) }?;
            Ok(Shaders::Compute(
                shader.context("creating a compute shader")?,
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

/// Copies what is redrawn of `area`. No other part of the snapshot is read.
fn copy_area(
    context: &ID3D11DeviceContext,
    frame: &Frame<'_>,
    snapshot: &ID3D11Texture2D,
    area: Bounds<ScaledPixels>,
) {
    let [width, height] = frame.size;
    let Some(area) = effect_scissor(area, None, width, height) else {
        return;
    };
    for &part in parts(frame.regions, area.into()).as_slice() {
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
            let effect = renderer.effects.shaders(device, &source, entry_points)?;
            let Some(Shaders::Draw(vertex, fragment)) = effect else {
                anyhow::bail!("the effect has no shaders");
            };
            let pipelines = &renderer.pipelines;
            Ok((
                [&pipelines.quad_pipeline.vertex, &vertex].map(Clone::clone),
                [
                    &pipelines.quad_pipeline.fragment,
                    &pipelines.opaque_quad_pipeline.fragment,
                    &fragment,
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
        Ok(())
    }

    #[test]
    fn what_a_generated_shader_compiled_goes_with_it() -> Result<()> {
        let mut renderer = test_renderer(64, 64)?;
        let [program, kept] = ["color", "color.grba"].map(test_effects::generated);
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
        assert!(!renderer.effects.buffers.is_empty());
        assert!(!renderer.effects.shaders.effects().programs.is_empty());

        renderer.release_window_buffers()?;
        assert!(renderer.effects.snapshot.is_none());
        assert!(renderer.effects.pool.is_empty());
        assert!(renderer.effects.images.is_empty());
        assert!(renderer.effects.buffers.is_empty());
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
        assert!(!renderer.effects.buffers.is_empty());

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
        assert!(
            renderer
                .effects
                .draw(
                    &device,
                    &device_context,
                    &failing_draw,
                    &sources,
                    &target_view,
                    SIZE,
                    &[DamageRegion {
                        left: 0,
                        top: 0,
                        right: 64,
                        bottom: 64,
                    }],
                    &mut DrawPassState::default(),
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
                .prepare_image(&device, &device_context, &overflow_image)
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
                .prepare_image(&device, &device_context, &nested)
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
        let shader = EffectShader {
            label: "offset_storage_draw",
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
        let effect = BackdropEffect {
            bounds: bounds(0., 0., 64., 64.),
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader,
                vertex: "vs",
                fragment: "fs",
                bindings: vec![EffectBinding::Storage(Rc::from([0.0f32, 1.0, 1.0, 1.0]))],
                target: EffectTarget::Frame,
                blend: EffectBlend::Replace,
                vertices: 4..8,
                area: Some(bounds(0., 0., 64., 64.)),
            }],
        };
        let test_scene = scene([effect]);
        let image = render(&mut renderer, &test_scene)?;
        assert_eq!(pixel(&image, 32, 32), CYAN);
        assert!(
            renderer.effects.vs_srv_unbinds > 0,
            "draw step with Storage binding must unbind VS SRV after drawing"
        );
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
            // 10 groups = 20 kept-image customs (> old 16-custom cap), each copying a tile.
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
            // Backdrop filter on the lower half (y=32..64).
            let mut filter = test_effects::channel_rotation([0., 32., 64., 32.], [64, 64]);
            filter.bounds = bounds(0., 32., 64., 32.);
            s.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(filter),
                ContentMask {
                    bounds: bounds(0., 32., 64., 32.),
                },
            ));
            // Small blinking caret drawn ABOVE the filter.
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

        // Frame 2: same visuals with swapped kept Rc handles -> zero GPU runs, zero dispatches.
        let frame2 = build_scene(&images_swapped, false);
        let runs_before_2 = partial.effects.runs();
        partial.render_changes(&frame2, CLEAR, 1)?;
        assert_eq!(partial.effects.runs(), runs_before_2);
        assert_eq!(partial.effects.dispatches, dispatches_after_1);

        // Frame 3: caret appears above the filter while kept Rc handles swap again ->
        // pixel-identical to full redraw AND filter compute dispatch is skipped via cache!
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
}
