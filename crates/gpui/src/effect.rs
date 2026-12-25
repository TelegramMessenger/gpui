use std::{
    collections::VecDeque,
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    rc::{Rc, Weak},
    sync::{self, Arc},
};

use crate::{Bounds, ContentMask, ScaledPixels, Scene, SharedString};
use smallvec::{SmallVec, smallvec};

/// A GPU program that reads the pixels already drawn below it and draws over them, such as frosted or refracting glass.
///
/// Paint one with [`crate::Window::paint_backdrop_effect`]. The renderer ends the scene's render pass where the effect
/// sits in the drawing order, runs the steps and then resumes the scene, so the effect sees everything painted before
/// it and nothing painted after it.
///
/// Shaders are WGSL and are the same for every renderer. A renderer without support draws nothing for the effect.
pub struct BackdropEffect {
    /// The part of the frame that the effect reads or draws, in device pixels. It decides the effect's place in the
    /// drawing order: primitives painted earlier that touch it are drawn before the effect, later ones after.
    pub bounds: Bounds<ScaledPixels>,
    /// Textures that hold intermediate results and can be written by the steps.
    pub textures: Vec<EffectTexture>,
    /// What to run, in order.
    pub steps: Vec<EffectStep>,
}

/// A shader module. Renderers cache the compiled module by the address of `source`.
#[derive(Clone, Copy, Debug)]
pub struct EffectShader {
    /// Shown in GPU debuggers and errors.
    pub label: &'static str,
    /// WGSL. All bindings are in group 0, numbered in the order of [`EffectStep`]'s `bindings`.
    pub source: &'static str,
    /// WGSL to use where the GPU has 16-bit floats in shaders (`enable f16;`).
    pub half_source: Option<&'static str>,
}

/// A shader module that the app generates while it runs, for [`EffectStep::Program`]. Renderers cache what they build
/// from it by its address and free it after the last reference is gone, so keep one for each source.
///
/// Only pass WGSL that the app's own code writes, for example from a syntax tree that it has checked. Never pass on the
/// text of a document or a message: the GPU runs it, and nothing here limits how long that takes.
pub struct EffectProgram {
    /// Shown in GPU debuggers and errors.
    pub label: SharedString,
    /// WGSL. All bindings are in group 0, numbered in the order of [`EffectStep`]'s `bindings`.
    pub source: String,
}

/// Whether a [`BackdropEffect`] can be painted, as [`crate::Window::prepare_backdrop_effect`] reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffectState {
    /// Everything that the effect runs is built.
    Ready,
    /// It is being built in the background. The windows are drawn again when that is done.
    Building,
    /// The renderer can't draw the effect, for this reason. Asking again doesn't change that.
    Failed(SharedString),
}

impl EffectState {
    /// The answer of a renderer that doesn't build effects in the background.
    pub fn unsupported() -> Self {
        Self::Failed("this renderer doesn't build effects in the background".into())
    }
}

/// Builds what an effect lacks, on any thread.
pub type EffectBuild = Box<dyn FnOnce() + Send>;

/// The functions of an [`EffectShader`] that a step runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectEntryPoints {
    /// The functions of an [`EffectStep::Draw`].
    Draw {
        /// The vertex entry point.
        vertex: &'static str,
        /// The fragment entry point.
        fragment: &'static str,
    },
    /// The function of an [`EffectStep::Compute`].
    Compute(&'static str),
}

/// The format of an [`EffectTexture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectFormat {
    /// Four 8-bit channels, not sRGB-decoded on reads.
    Rgba8Unorm,
    /// Four 16-bit float channels.
    Rgba16Float,
    /// One 32-bit float channel. It can't be sampled with a filter, only loaded.
    R32Float,
    /// One 8-bit channel. It can't be written by a step.
    R8Unorm,
}

impl EffectFormat {
    /// The size of one texel.
    pub fn bytes_per_texel(self) -> u32 {
        match self {
            Self::Rgba8Unorm | Self::R32Float => 4,
            Self::Rgba16Float => 8,
            Self::R8Unorm => 1,
        }
    }
}

/// An intermediate texture of a [`BackdropEffect`]. Its contents are undefined until a step writes them, and don't
/// outlive the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EffectTexture {
    /// Width and height in texels.
    pub size: [u32; 2],
    /// The texel format.
    pub format: EffectFormat,
    /// The number of mip levels.
    pub mip_levels: u32,
}

impl EffectTexture {
    /// The number of bytes needed for all mip levels of this texture.
    pub fn byte_size(self) -> u64 {
        (0..self.mip_levels)
            .map(|mip| {
                let [width, height] = self.size.map(|side| u64::from((side >> mip).max(1)));
                width * height * u64::from(self.format.bytes_per_texel())
            })
            .sum()
    }

    /// Checks that the texture's size and mip count fit within `max_dimension`.
    pub fn validate(self, max_dimension: u32) -> anyhow::Result<()> {
        let [width, height] = self.size;
        anyhow::ensure!(
            (1..=max_dimension).contains(&width)
                && (1..=max_dimension).contains(&height)
                && (1..=width.max(height).ilog2() + 1).contains(&self.mip_levels),
            "invalid effect texture size {width}x{height} with {} mip levels",
            self.mip_levels
        );
        Ok(())
    }
}

/// Temporary textures that the latest effects didn't use are dropped while all of them together take more than this.
pub const EFFECT_POOL_BYTES: u64 = 32 << 20;
/// How many frames a temporary texture survives without being used.
pub const EFFECT_POOL_IDLE_FRAMES: u64 = 2;

/// Key identifying a reusable temporary texture in [`EffectTexturePool`].
pub trait EffectPoolKey: Copy + PartialEq {
    /// The number of bytes needed for the texture.
    fn byte_size(&self) -> u64;
}

impl EffectPoolKey for EffectTexture {
    fn byte_size(&self) -> u64 {
        EffectTexture::byte_size(*self)
    }
}

struct PooledEntry<K, T> {
    key: K,
    texture: T,
    in_use: bool,
    last_frame: u64,
    last_run: u64,
}

struct PoolCrowding<K> {
    limit: u64,
    idle: u64,
    until: u64,
    dropped: VecDeque<(K, u64)>,
}

/// Reusable pool of temporary GPU textures shared by [`BackdropEffect`]s.
pub struct EffectTexturePool<K, T> {
    entries: Vec<PooledEntry<K, T>>,
    byte_limit: u64,
    frame: u64,
    run: u64,
    crowding: Option<PoolCrowding<K>>,
}

impl<K, T> Default for EffectTexturePool<K, T> {
    fn default() -> Self {
        Self::new(EFFECT_POOL_BYTES)
    }
}

impl<K, T> EffectTexturePool<K, T> {
    /// Creates an empty pool with the given byte budget.
    pub fn new(byte_limit: u64) -> Self {
        Self {
            entries: Vec::new(),
            byte_limit,
            frame: 0,
            run: 0,
            crowding: None,
        }
    }

    /// Creates an empty pool that raises its budget to `crowded_byte_limit` for `window` frames
    /// after a key evicted within the previous `window` frames is requested again.
    pub fn with_crowding(byte_limit: u64, crowded_byte_limit: u64, window: u64) -> Self {
        Self {
            entries: Vec::new(),
            byte_limit,
            frame: 0,
            run: 0,
            crowding: Some(PoolCrowding {
                limit: crowded_byte_limit,
                idle: window,
                until: 0,
                dropped: VecDeque::new(),
            }),
        }
    }

    /// The current frame counter.
    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// The current run counter.
    pub fn run(&self) -> u64 {
        self.run
    }

    /// The byte budget used when trimming idle entries.
    pub fn byte_limit(&self) -> u64 {
        self.byte_limit
    }

    /// Sets the byte budget used when trimming idle entries.
    pub fn set_byte_limit(&mut self, byte_limit: u64) {
        self.byte_limit = byte_limit;
    }

    /// The number of pooled textures.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the pool holds no textures.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether any pooled texture is currently marked in use.
    pub fn has_in_use(&self) -> bool {
        self.entries.iter().any(|entry| entry.in_use)
    }

    /// Iterates over the pooled keys and textures.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &T)> {
        self.entries
            .iter()
            .map(|entry| (&entry.key, &entry.texture))
    }

    /// Iterates over the textures currently marked in use.
    pub fn iter_in_use(&self) -> impl Iterator<Item = &T> {
        self.entries
            .iter()
            .filter(|entry| entry.in_use)
            .map(|entry| &entry.texture)
    }

    /// Whether the pool holds an unused texture matching `key`.
    pub fn has_free(&self, key: &K) -> bool
    where
        K: PartialEq,
    {
        self.entries
            .iter()
            .any(|entry| !entry.in_use && entry.key == *key)
    }

    /// Total size in bytes of all pooled textures.
    pub fn total_bytes(&self) -> u64
    where
        K: EffectPoolKey,
    {
        self.entries.iter().map(|entry| entry.key.byte_size()).sum()
    }

    /// Advances the frame counter, drops entries idle for more than `idle_frames`, and clears
    /// stale in-use flags. Returns whether any entry was dropped.
    pub fn begin_frame(&mut self, idle_frames: u64) -> bool {
        self.frame += 1;
        let frame = self.frame;
        let before = self.entries.len();
        self.entries
            .retain(|entry| frame.saturating_sub(entry.last_frame) <= idle_frames);
        if self.entries.is_empty() {
            self.entries.shrink_to_fit();
        }
        self.release_all();
        self.entries.len() != before
    }

    /// Advances the run counter and returns the new run id.
    pub fn begin_run(&mut self) -> u64 {
        self.run += 1;
        self.run
    }

    /// Marks all pooled textures as no longer in use.
    pub fn release_all(&mut self) {
        for entry in &mut self.entries {
            entry.in_use = false;
        }
    }

    /// Marks the pooled textures at `indices` as no longer in use.
    pub fn release_indices(&mut self, indices: &[usize]) {
        for &index in indices {
            self.entries[index].in_use = false;
        }
    }

    /// Updates each entry's in-use flag from `is_in_use`.
    pub fn restore_in_use(&mut self, mut is_in_use: impl FnMut(&T) -> bool) {
        for entry in &mut self.entries {
            entry.in_use = is_in_use(&entry.texture);
        }
    }

    /// Drops pooled textures that were not used in the current frame. Returns whether any entry was dropped.
    pub fn release_unused_in_frame(&mut self) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.last_frame == self.frame);
        self.entries.len() != before
    }

    /// Drops all pooled textures and releases the backing allocation.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }

    /// Drops the oldest unused textures until the pool fits within its byte budget, keeping those
    /// of `protected_run` and the previous frame when `protected_run` is `Some`. Returns whether
    /// any entry was dropped.
    pub fn trim(&mut self, protected_run: Option<u64>) -> bool
    where
        K: EffectPoolKey,
    {
        self.trim_for(0, protected_run)
    }

    /// Drops the oldest unused textures until `incoming_bytes` plus the retained pool fit within
    /// the byte budget. Returns whether any entry was dropped.
    pub fn trim_for(&mut self, incoming_bytes: u64, protected_run: Option<u64>) -> bool
    where
        K: EffectPoolKey,
    {
        let limit = match &self.crowding {
            Some(crowding) if self.frame < crowding.until => crowding.limit,
            _ => self.byte_limit,
        };
        let mut bytes = self.total_bytes();
        let mut dropped = false;
        while bytes.saturating_add(incoming_bytes) > limit {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| {
                    !entry.in_use
                        && Some(entry.last_run) != protected_run
                        && (protected_run.is_none()
                            || entry.last_frame.saturating_add(1) < self.frame)
                })
                .min_by_key(|(_, entry)| (entry.last_frame, entry.last_run));
            let Some((index, _)) = oldest else {
                break;
            };
            let key = self.entries.swap_remove(index).key;
            bytes -= key.byte_size();
            dropped = true;
            if let Some(crowding) = &mut self.crowding {
                crowding.dropped.push_back((key, self.frame));
            }
        }
        dropped
    }

    /// Returns a free texture matching `key` or inserts one built by `create`. When
    /// `trim_before_create` is true, idle entries from earlier frames are trimmed first.
    pub fn acquire<E>(
        &mut self,
        key: K,
        trim_before_create: bool,
        create: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<(usize, &T), E>
    where
        K: EffectPoolKey,
    {
        let free = self
            .entries
            .iter()
            .position(|entry| !entry.in_use && entry.key == key);
        let index = match free {
            Some(index) => index,
            None => {
                if let Some(crowding) = &mut self.crowding {
                    let oldest = self.frame.saturating_sub(crowding.idle);
                    crowding.dropped.retain(|&(_, frame)| frame >= oldest);
                    if crowding.dropped.iter().any(|(dropped, _)| *dropped == key) {
                        crowding.until = self.frame + crowding.idle;
                    }
                }
                if trim_before_create {
                    self.trim_for(key.byte_size(), Some(self.run));
                }
                let texture = create()?;
                self.entries.push(PooledEntry {
                    key,
                    texture,
                    in_use: false,
                    last_frame: 0,
                    last_run: 0,
                });
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[index];
        entry.in_use = true;
        entry.last_frame = self.frame;
        entry.last_run = self.run;
        Ok((index, &entry.texture))
    }
}

/// A texture that stays on the GPU for as long as the caller keeps it, for contents that don't change every frame.
pub struct EffectImage {
    /// The texture's size and format.
    pub texture: EffectTexture,
    /// Where the contents come from, once per renderer.
    pub contents: EffectContents,
}

/// The contents of an [`EffectImage`].
pub enum EffectContents {
    /// Rows from top to bottom without padding, for the first mip level.
    Pixels(Vec<u8>),
    /// Steps that write [`EffectTarget::Image`]. They can't read or draw to the frame.
    Steps {
        /// Intermediate textures for the steps.
        textures: Vec<EffectTexture>,
        /// The steps.
        steps: Vec<EffectStep>,
    },
    /// Draws of the effects themselves, with [`EffectTarget::Kept`]. A later effect of the same frame can read what an
    /// earlier one kept, for example the frame before a group of primitives was painted over it.
    Kept,
}

/// What an [`EffectStep`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectTarget {
    /// The frame. Only draws can target it.
    Frame,
    /// A mip level of one of the effect's textures.
    Texture {
        /// The index in the effect's `textures`.
        index: usize,
        /// The mip level.
        mip: u32,
    },
    /// The [`EffectImage`] that the steps belong to.
    Image,
    /// An [`EffectImage`] with [`EffectContents::Kept`], which is the draw's last binding. The shader doesn't declare
    /// that binding.
    Kept,
}

/// A shader resource.
#[derive(Clone)]
pub enum EffectBinding {
    /// The frame as the previous steps left it, at its own size. Only the pixels inside the effect's bounds are
    /// defined.
    Frame,
    /// All mip levels of one of the effect's textures.
    Texture(usize),
    /// One mip level of one of the effect's textures.
    TextureMip(usize, u32),
    /// A texture kept by the caller.
    Image(Rc<EffectImage>),
    /// A sampler that filters linearly, also between mip levels, and clamps to the edge.
    LinearSampler,
    /// A uniform buffer.
    Uniform(Rc<[f32]>),
    /// A read-only storage buffer. Declare its arrays with a fixed length: `arrayLength` is not supported.
    Storage(Rc<[f32]>),
    /// The texture level that a compute step writes, declared as `texture_storage_2d<format, write>`.
    Target,
}

/// How a draw combines with its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectBlend {
    /// The shader's output replaces the target.
    Replace,
    /// Premultiplied source over target.
    SourceOver,
}

/// One step of a [`BackdropEffect`].
#[derive(Clone)]
pub enum EffectStep {
    /// Runs a compute shader.
    Compute {
        /// The shader module.
        shader: EffectShader,
        /// The entry point.
        entry: &'static str,
        /// The resources, numbered from 0. One of them is [`EffectBinding::Target`].
        bindings: Vec<EffectBinding>,
        /// What it writes. It can't be the frame.
        target: EffectTarget,
        /// The number of workgroups in x and y.
        workgroups: [u32; 2],
    },
    /// Draws one triangle strip.
    Draw {
        /// The shader module.
        shader: EffectShader,
        /// The vertex entry point.
        vertex: &'static str,
        /// The fragment entry point.
        fragment: &'static str,
        /// The resources, numbered from 0.
        bindings: Vec<EffectBinding>,
        /// What it draws to.
        target: EffectTarget,
        /// How it blends.
        blend: EffectBlend,
        /// The vertices to draw.
        vertices: Range<u32>,
        /// The pixels of the target that it may change. `None` is the whole target, which is cleared to transparent
        /// first. Draws to the frame need an area and never clear.
        area: Option<Bounds<ScaledPixels>>,
    },
    /// Draws one triangle strip per instance with a generated shader. Only renderers for which
    /// [`crate::Window::prepare_backdrop_effect`] returns [`EffectState::Ready`] draw it.
    Program {
        /// The shader module.
        program: Arc<EffectProgram>,
        /// The vertex entry point.
        vertex: &'static str,
        /// The fragment entry point.
        fragment: &'static str,
        /// The resources, numbered from 0.
        bindings: Vec<EffectBinding>,
        /// What it draws to.
        target: EffectTarget,
        /// How it blends.
        blend: EffectBlend,
        /// The vertices to draw.
        vertices: Range<u32>,
        /// The instances to draw.
        instances: Range<u32>,
        /// The pixels of the target that it may change, as for [`Self::Draw`].
        area: Option<Bounds<ScaledPixels>>,
    },
}

impl EffectStep {
    /// What the step writes.
    pub fn target(&self) -> EffectTarget {
        match self {
            Self::Compute { target, .. }
            | Self::Draw { target, .. }
            | Self::Program { target, .. } => *target,
        }
    }

    /// The step's resources.
    pub fn bindings(&self) -> &[EffectBinding] {
        match self {
            Self::Compute { bindings, .. }
            | Self::Draw { bindings, .. }
            | Self::Program { bindings, .. } => bindings,
        }
    }

    /// The image that a draw to [`EffectTarget::Kept`] writes.
    pub fn kept_image(&self) -> Option<&Rc<EffectImage>> {
        match (self, self.bindings().last()) {
            (
                Self::Draw { target, .. } | Self::Program { target, .. },
                Some(EffectBinding::Image(image)),
            ) if *target == EffectTarget::Kept
                && matches!(image.contents, EffectContents::Kept) =>
            {
                Some(image)
            }
            _ => None,
        }
    }

    /// The resources that the shader reads or writes: [`Self::bindings`] without the image that a draw keeps.
    pub fn resources(&self) -> &[EffectBinding] {
        let bindings = self.bindings();
        match self.target() {
            EffectTarget::Kept => &bindings[..bindings.len().saturating_sub(1)],
            _ => bindings,
        }
    }

    /// Whether the step samples the frame.
    pub fn reads_frame(&self) -> bool {
        self.bindings()
            .iter()
            .any(|binding| matches!(binding, EffectBinding::Frame))
    }
}

/// A [`BackdropEffect`] in a scene.
pub struct PlacedEffect {
    /// The effect.
    pub effect: Rc<BackdropEffect>,
    /// Where it may draw. It can read outside of it.
    pub clip: ContentMask<ScaledPixels>,
}

impl PlacedEffect {
    /// Identifies everything that decides what the effect draws, except the pixels below it.
    ///
    /// An image or a program counts by its address, so a key is only good while an [`EffectImages`] of its scene is
    /// kept.
    pub(crate) fn content_key(&self) -> u64 {
        let Self { effect, clip } = self;
        let BackdropEffect {
            bounds,
            textures,
            steps,
        } = &**effect;
        let mut hasher = DefaultHasher::new();
        (bounds, clip, textures, steps.len()).hash(&mut hasher);
        for step in steps {
            step.hash_content(&mut hasher);
        }
        hasher.finish()
    }
}

impl EffectStep {
    fn hash_content(&self, hasher: &mut impl Hasher) {
        std::mem::discriminant(self).hash(hasher);
        let bindings = match self {
            Self::Compute {
                shader,
                entry,
                bindings,
                target,
                workgroups,
            } => {
                shader.hash_address(hasher);
                (entry, target, workgroups).hash(hasher);
                bindings
            }
            Self::Draw {
                shader,
                vertex,
                fragment,
                bindings,
                target,
                blend,
                vertices,
                area,
            } => {
                shader.hash_address(hasher);
                (vertex, fragment, target, blend, vertices, area).hash(hasher);
                bindings
            }
            Self::Program {
                program,
                vertex,
                fragment,
                bindings,
                target,
                blend,
                vertices,
                instances,
                area,
            } => {
                Arc::as_ptr(program).hash(hasher);
                (vertex, fragment, target, blend, vertices, instances, area).hash(hasher);
                bindings
            }
        };
        bindings.len().hash(hasher);
        for binding in bindings {
            binding.hash_content(hasher);
        }
    }
}

impl EffectShader {
    /// The sources are static, and renderers tell them apart by address too.
    fn hash_address(&self, hasher: &mut impl Hasher) {
        let Self {
            label: _,
            source,
            half_source,
        } = self;
        (source.as_ptr(), half_source.map(str::as_ptr)).hash(hasher);
    }
}

impl EffectBinding {
    fn hash_content(&self, hasher: &mut impl Hasher) {
        std::mem::discriminant(self).hash(hasher);
        match self {
            Self::Frame | Self::LinearSampler | Self::Target => {}
            Self::Texture(index) => index.hash(hasher),
            Self::TextureMip(index, mip) => (index, mip).hash(hasher),
            Self::Image(image) => Rc::as_ptr(image).hash(hasher),
            Self::Uniform(values) | Self::Storage(values) => {
                values.len().hash(hasher);
                for value in values.iter() {
                    value.to_bits().hash(hasher);
                }
            }
        }
    }
}

/// Keeps the addresses of the images and programs in a scene's effects from being reused, but not their contents.
#[derive(Default)]
pub(crate) struct EffectImages {
    images: Vec<Weak<EffectImage>>,
    programs: Vec<sync::Weak<EffectProgram>>,
}

impl EffectImages {
    /// Replaces what is kept with the images of `scene`.
    pub(crate) fn keep(&mut self, scene: &Scene) {
        let steps = || {
            scene
                .customs
                .iter()
                .filter_map(crate::PaintCustom::effect)
                .flat_map(|placed| &placed.effect.steps)
        };
        self.programs.clear();
        self.programs.extend(steps().filter_map(|step| match step {
            EffectStep::Program { program, .. } => Some(Arc::downgrade(program)),
            EffectStep::Compute { .. } | EffectStep::Draw { .. } => None,
        }));
        self.images.clear();
        self.images
            .extend(
                steps()
                    .flat_map(EffectStep::bindings)
                    .filter_map(|binding| match binding {
                        EffectBinding::Image(image) => Some(Rc::downgrade(image)),
                        EffectBinding::Frame
                        | EffectBinding::Texture(_)
                        | EffectBinding::TextureMip(..)
                        | EffectBinding::LinearSampler
                        | EffectBinding::Uniform(_)
                        | EffectBinding::Storage(_)
                        | EffectBinding::Target => None,
                    }),
            );
    }
}

/// Clips `bounds` to `clip` and to a `width` by `height` target, as x, y, width and height in whole pixels.
pub fn effect_scissor(
    bounds: Bounds<ScaledPixels>,
    clip: Option<&ContentMask<ScaledPixels>>,
    width: u32,
    height: u32,
) -> Option<[u32; 4]> {
    let bounds = match clip {
        Some(clip) => bounds.intersect(&clip.bounds),
        None => bounds,
    };
    if bounds.is_empty() {
        return None;
    }
    let left = bounds.left().0.floor().max(0.) as u32;
    let top = bounds.top().0.floor().max(0.) as u32;
    let right = (bounds.right().0.ceil().max(0.) as u32).min(width);
    let bottom = (bounds.bottom().0.ceil().max(0.) as u32).min(height);
    (left < right && top < bottom).then(|| [left, top, right - left, bottom - top])
}

/// Returns, for each slot in `textures`, an earlier slot whose storage it can reuse because that
/// slot's last use precedes a full-texture overwrite of this slot.
pub fn effect_texture_aliases(
    textures: &[EffectTexture],
    steps: &[EffectStep],
) -> SmallVec<[Option<usize>; 8]> {
    let mut aliases = smallvec![None; textures.len()];
    if textures.len() < 2 || steps.len() < 2 {
        return aliases;
    }
    #[derive(Clone, Copy, Default)]
    struct Lifetime {
        clear: Option<usize>,
        last: usize,
    }
    let mut lifetimes: SmallVec<[Lifetime; 8]> = smallvec![Lifetime::default(); textures.len()];
    for (step_index, step) in steps.iter().enumerate().rev() {
        if let EffectTarget::Texture { index, mip: 0 } = step.target()
            && textures
                .get(index)
                .is_some_and(|texture| texture.mip_levels == 1)
        {
            let life = &mut lifetimes[index];
            life.last = life.last.max(step_index);
            life.clear = matches!(
                step,
                EffectStep::Draw { area: None, .. } | EffectStep::Program { area: None, .. }
            )
            .then_some(step_index);
        }
        for binding in step.bindings() {
            if let EffectBinding::Texture(index) | EffectBinding::TextureMip(index, _) = *binding
                && let Some(life) = lifetimes.get_mut(index)
            {
                life.last = life.last.max(step_index);
                life.clear = None;
            }
        }
    }
    for (slot, description) in textures.iter().enumerate() {
        if let Some(first) = lifetimes[slot].clear
            && let Some(previous) = lifetimes[..slot].iter().enumerate().position(|(i, life)| {
                life.clear.is_some() && life.last < first && textures[i] == *description
            })
        {
            lifetimes[previous].clear = None;
            aliases[slot] = Some(previous);
        }
    }
    aliases
}

/// Effects for the tests of renderers.
#[cfg(any(
    test,
    feature = "test-support",
    feature = "bench-support",
    feature = "headless-renderer"
))]
pub mod test_effects {
    use super::*;
    use crate::{point, size};

    const AREA_VERTEX: &str = "
        struct Params { area: vec4<f32>, frame_size: vec4<f32> }
        @group(0) @binding(0) var<uniform> params: Params;
        @group(0) @binding(1) var source: texture_2d<f32>;

        @vertex
        fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
            let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
            let at = (params.area.xy + corner * params.area.zw) / params.frame_size.xy;
            return vec4<f32>(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0);
        }
    ";

    const INVERT: EffectShader = EffectShader {
        label: "test_invert",
        source: "
            @fragment
            fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                let color = textureLoad(source, vec2<i32>(position.xy), 0);
                return vec4<f32>(vec3<f32>(1.0) - color.rgb, 1.0);
            }
        ",
        half_source: None,
    };

    const MIRROR: EffectShader = EffectShader {
        label: "test_mirror",
        source: "
            @fragment
            fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                let x = 2.0 * params.area.x + params.area.z - position.x;
                return textureLoad(source, vec2<i32>(vec2<f32>(ceil(x) - 1.0, position.y)), 0);
            }
        ",
        half_source: None,
    };

    const COPY: EffectShader = EffectShader {
        label: "test_copy",
        source: "
            @fragment
            fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                let at = vec2<i32>(position.xy) % vec2<i32>(textureDimensions(source));
                return textureLoad(source, at, 0);
            }
        ",
        half_source: None,
    };

    const ROTATE: EffectShader = EffectShader {
        label: "test_rotate",
        source: "
            @group(0) @binding(0) var source: texture_2d<f32>;
            @group(0) @binding(1) var target_texture: texture_storage_2d<rgba8unorm, write>;

            @compute @workgroup_size(8, 8)
            fn rotate(@builtin(global_invocation_id) id: vec3<u32>) {
                textureStore(target_texture, id.xy, textureLoad(source, vec2<i32>(id.xy), 0).gbra);
            }
        ",
        half_source: None,
    };

    const FILL: EffectShader = EffectShader {
        label: "test_fill",
        source: "
            @vertex
            fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                let corner = vec2<f32>(f32(index & 1u), f32(index >> 1u));
                return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
            }

            @fragment
            fn fragment() -> @location(0) vec4<f32> {
                return vec4<f32>(0.0, 1.0, 0.0, 1.0);
            }
        ",
        half_source: None,
    };

    /// Adds the vertex shader and bindings that the draws to the frame share.
    fn with_vertex(shader: EffectShader) -> EffectShader {
        // Renderers cache modules by the address of the source, so each one is built once.
        static SOURCES: std::sync::Mutex<Vec<(&str, &str)>> = std::sync::Mutex::new(Vec::new());
        let mut sources = SOURCES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let source = match sources.iter().find(|(label, _)| *label == shader.label) {
            Some((_, source)) => source,
            None => {
                let source: &str = Box::leak(format!("{AREA_VERTEX}{}", shader.source).into());
                sources.push((shader.label, source));
                source
            }
        };
        EffectShader { source, ..shader }
    }

    fn pixels(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    fn draw_over(
        shader: EffectShader,
        [x, y, width, height]: [f32; 4],
        frame_size: [u32; 2],
        source: EffectBinding,
    ) -> EffectStep {
        EffectStep::Draw {
            shader: with_vertex(shader),
            vertex: "vertex",
            fragment: "fragment",
            bindings: vec![
                EffectBinding::Uniform(Rc::from([
                    x,
                    y,
                    width,
                    height,
                    frame_size[0] as f32,
                    frame_size[1] as f32,
                    0.,
                    0.,
                ])),
                source,
            ],
            target: EffectTarget::Frame,
            blend: EffectBlend::Replace,
            vertices: 0..4,
            area: Some(pixels(x, y, width, height)),
        }
    }

    /// Inverts the colors of what is below `area`, in a frame of `frame_size`.
    pub fn inversion(area: [f32; 4], frame_size: [u32; 2]) -> BackdropEffect {
        let [x, y, width, height] = area;
        BackdropEffect {
            bounds: pixels(x, y, width, height),
            textures: Vec::new(),
            steps: vec![draw_over(INVERT, area, frame_size, EffectBinding::Frame)],
        }
    }

    /// Swaps the left and the right of what is below `area`, so that most pixels depend on distant ones.
    pub fn mirror(area: [f32; 4], frame_size: [u32; 2]) -> BackdropEffect {
        let [x, y, width, height] = area;
        BackdropEffect {
            bounds: pixels(x, y, width, height),
            textures: Vec::new(),
            steps: vec![draw_over(MIRROR, area, frame_size, EffectBinding::Frame)],
        }
    }

    /// Moves red to blue, green to red and blue to green below `area`, through a compute step and a texture.
    pub fn channel_rotation(area: [f32; 4], frame_size: [u32; 2]) -> BackdropEffect {
        let [x, y, width, height] = area;
        BackdropEffect {
            bounds: pixels(x, y, width, height),
            textures: vec![EffectTexture {
                size: frame_size,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            }],
            steps: vec![
                EffectStep::Compute {
                    shader: ROTATE,
                    entry: "rotate",
                    bindings: vec![EffectBinding::Frame, EffectBinding::Target],
                    target: EffectTarget::Texture { index: 0, mip: 0 },
                    workgroups: frame_size.map(|side| side.div_ceil(8)),
                },
                draw_over(COPY, area, frame_size, EffectBinding::Texture(0)),
            ],
        }
    }

    /// An image that a step fills with green.
    pub fn green_image() -> Rc<EffectImage> {
        Rc::new(EffectImage {
            texture: EffectTexture {
                size: [4, 4],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Steps {
                textures: Vec::new(),
                steps: vec![EffectStep::Draw {
                    shader: FILL,
                    vertex: "vertex",
                    fragment: "fragment",
                    bindings: Vec::new(),
                    target: EffectTarget::Image,
                    blend: EffectBlend::Replace,
                    vertices: 0..4,
                    area: None,
                }],
            },
        })
    }

    /// An image of `size` that [`keep`] writes.
    pub fn kept_image(size: [u32; 2]) -> Rc<EffectImage> {
        Rc::new(EffectImage {
            texture: EffectTexture {
                size,
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Kept,
        })
    }

    /// Copies the frame below `image` to it, inverted, and leaves the frame alone.
    pub fn keep(image: Rc<EffectImage>) -> BackdropEffect {
        let size = image.texture.size;
        let [width, height] = size.map(|side| side as f32);
        let mut step = draw_over(INVERT, [0., 0., width, height], size, EffectBinding::Frame);
        if let EffectStep::Draw {
            bindings,
            target,
            area,
            ..
        } = &mut step
        {
            bindings.push(EffectBinding::Image(image));
            *target = EffectTarget::Kept;
            *area = None;
        }
        BackdropEffect {
            bounds: pixels(0., 0., width, height),
            textures: Vec::new(),
            steps: vec![step],
        }
    }

    /// Draws `image` over `area`.
    pub fn image_over(
        image: Rc<EffectImage>,
        area: [f32; 4],
        frame_size: [u32; 2],
    ) -> BackdropEffect {
        let [x, y, width, height] = area;
        BackdropEffect {
            bounds: pixels(x, y, width, height),
            textures: Vec::new(),
            steps: vec![draw_over(
                COPY,
                area,
                frame_size,
                EffectBinding::Image(image),
            )],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, size};

    const TEXTURE: EffectTexture = EffectTexture {
        size: [16, 8],
        format: EffectFormat::Rgba8Unorm,
        mip_levels: 1,
    };

    fn draw(source: usize, target: usize) -> EffectStep {
        EffectStep::Draw {
            shader: EffectShader {
                label: "test",
                source: "",
                half_source: None,
            },
            vertex: "vertex",
            fragment: "fragment",
            bindings: vec![EffectBinding::Texture(source)],
            target: EffectTarget::Texture {
                index: target,
                mip: 0,
            },
            blend: EffectBlend::Replace,
            vertices: 0..4,
            area: None,
        }
    }

    #[test]
    fn byte_size_accounts_for_format_and_mips() {
        assert_eq!(
            EffectTexture {
                size: [64, 64],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 3,
            }
            .byte_size(),
            (64 * 64 + 32 * 32 + 16 * 16) * 4
        );
        assert_eq!(
            EffectTexture {
                size: [16, 8],
                format: EffectFormat::Rgba16Float,
                mip_levels: 1,
            }
            .byte_size(),
            16 * 8 * 8
        );
        assert_eq!(
            EffectTexture {
                size: [4, 2],
                format: EffectFormat::R32Float,
                mip_levels: 4,
            }
            .byte_size(),
            (4 * 2 + 2 + 1 + 1) * 4
        );
        assert_eq!(
            EffectTexture {
                size: [16, 16],
                format: EffectFormat::R8Unorm,
                mip_levels: 1,
            }
            .byte_size(),
            16 * 16
        );
    }

    #[test]
    fn sizes_and_mip_levels_have_limits() {
        let valid = |size, mip_levels| {
            EffectTexture {
                size,
                mip_levels,
                ..TEXTURE
            }
            .validate(16)
            .is_ok()
        };
        assert!(valid([16, 8], 5));
        assert!(!valid([16, 8], 6));
        assert!(!valid([16, 8], 0));
        assert!(!valid([17, 8], 1));
        assert!(!valid([16, 0], 1));
    }

    #[test]
    fn a_texture_reuses_one_that_no_later_step_reads() {
        let chain = || vec![draw(4, 0), draw(0, 1), draw(1, 2), draw(2, 3)];
        let aliases = |textures: &[EffectTexture], steps: &[EffectStep]| {
            effect_texture_aliases(textures, steps).into_vec()
        };
        let textures = [TEXTURE; 5];
        assert_eq!(
            aliases(&textures, &chain()),
            [None, None, Some(0), Some(1), None]
        );

        let mut other_format = textures;
        other_format[2].format = EffectFormat::R8Unorm;
        assert_eq!(
            aliases(&other_format, &chain()),
            [None, None, None, Some(0), None]
        );

        let mut keeps_pixels = chain();
        if let EffectStep::Draw { area, .. } = &mut keeps_pixels[2] {
            *area = Some(Bounds::new(
                point(ScaledPixels(0.), ScaledPixels(0.)),
                size(ScaledPixels(1.), ScaledPixels(1.)),
            ));
        }
        assert_eq!(
            aliases(&textures, &keeps_pixels),
            [None, None, None, Some(0), None]
        );
    }

    fn sized(side: u32) -> EffectTexture {
        EffectTexture {
            size: [side, side],
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        }
    }

    #[test]
    fn pool_reuses_free_slot_without_creating_and_ignores_failed_create() {
        let key = sized(32);
        let mut pool = EffectTexturePool::<EffectTexture, u32>::new(EFFECT_POOL_BYTES);
        pool.begin_frame(EFFECT_POOL_IDLE_FRAMES);
        pool.begin_run();

        let (index, &id) = pool.acquire(key, true, || Ok::<_, &str>(1)).unwrap();
        assert_eq!(id, 1);
        assert!(pool.has_in_use());
        assert!(!pool.has_free(&key));

        let (second_index, &second_id) = pool.acquire(key, true, || Ok::<_, &str>(2)).unwrap();
        assert_ne!(index, second_index);
        assert_eq!(second_id, 2);
        assert_eq!(pool.len(), 2);

        pool.release_indices(&[index]);
        assert!(pool.has_in_use());
        assert!(pool.has_free(&key));
        let (reused_index, &reused_id) = pool
            .acquire(key, true, || -> std::result::Result<u32, ()> {
                panic!("free slot should be reused")
            })
            .unwrap();
        assert_eq!(reused_index, index);
        assert_eq!(reused_id, 1);

        let missing = sized(48);
        assert_eq!(pool.acquire(missing, true, || Err("boom")), Err("boom"));
        assert_eq!(pool.len(), 2);
        assert!(!pool.has_free(&missing));
        assert_eq!(pool.iter_in_use().count(), 2);

        pool.release_all();
        assert!(!pool.has_in_use());
        assert_eq!(pool.iter_in_use().count(), 0);
    }

    #[test]
    fn pool_trim_before_create_and_previous_frame_protection() {
        let old = sized(32);
        let prev = sized(48);
        let curr = sized(64);
        let budget = prev.byte_size() + curr.byte_size();
        let mut pool = EffectTexturePool::<EffectTexture, u32>::new(budget);

        pool.begin_frame(EFFECT_POOL_IDLE_FRAMES);
        pool.begin_run();
        let (_, &old_id) = pool.acquire(old, true, || Ok::<_, ()>(1)).unwrap();
        pool.release_all();

        pool.begin_frame(EFFECT_POOL_IDLE_FRAMES);
        pool.begin_run();
        let (_, &prev_id) = pool.acquire(prev, true, || Ok::<_, ()>(2)).unwrap();
        pool.release_all();

        pool.begin_frame(EFFECT_POOL_IDLE_FRAMES);
        let run = pool.begin_run();
        let (_, &curr_id) = pool.acquire(curr, true, || Ok::<_, ()>(3)).unwrap();
        assert_eq!(pool.len(), 2);
        assert!(!pool.iter().any(|(_, &id)| id == old_id));
        assert!(pool.iter().any(|(_, &id)| id == prev_id));
        assert!(pool.iter().any(|(_, &id)| id == curr_id));
        pool.release_all();

        let over = sized(80);
        assert!(!pool.trim_for(over.byte_size(), Some(run)));
        assert_eq!(pool.len(), 2);

        let over_run = pool.begin_run();
        let (_, &over_id) = pool.acquire(over, false, || Ok::<_, ()>(4)).unwrap();
        assert_eq!(pool.len(), 3);
        pool.release_all();

        assert!(!pool.trim(Some(over_run)));
        assert_eq!(pool.len(), 3);
        assert!(pool.iter().any(|(_, &id)| id == prev_id));
        assert!(pool.iter().any(|(_, &id)| id == curr_id));
        assert!(pool.iter().any(|(_, &id)| id == over_id));

        assert!(pool.trim(None));
        assert_eq!(pool.len(), 1);
        assert!(pool.total_bytes() <= budget);
        assert!(!pool.iter().any(|(_, &id)| id == prev_id));
        assert!(!pool.iter().any(|(_, &id)| id == curr_id));
        assert!(pool.iter().any(|(_, &id)| id == over_id));
    }

    #[test]
    fn pool_expires_idle_frames_releases_unused_restores_in_use_and_clears() {
        let a = sized(32);
        let b = sized(48);
        let mut pool = EffectTexturePool::<EffectTexture, u32>::new(EFFECT_POOL_BYTES);

        pool.begin_frame(EFFECT_POOL_IDLE_FRAMES);
        pool.begin_run();
        let _ = pool.acquire(a, true, || Ok::<_, ()>(10)).unwrap();
        pool.release_all();

        pool.begin_frame(EFFECT_POOL_IDLE_FRAMES);
        pool.begin_run();
        let _ = pool.acquire(b, true, || Ok::<_, ()>(20)).unwrap();
        assert!(!pool.begin_frame(EFFECT_POOL_IDLE_FRAMES));
        assert!(!pool.has_in_use());
        assert_eq!(pool.len(), 2);

        assert!(pool.begin_frame(EFFECT_POOL_IDLE_FRAMES));
        assert_eq!(pool.len(), 1);
        assert!(pool.iter().any(|(_, &id)| id == 20));
        assert!(pool.release_unused_in_frame());
        assert!(pool.is_empty());
        assert!(!pool.release_unused_in_frame());

        let _ = pool.acquire(a, true, || Ok::<_, ()>(30)).unwrap();
        assert!(!pool.release_unused_in_frame());
        assert_eq!(pool.iter_in_use().copied().collect::<Vec<_>>(), vec![30]);
        pool.restore_in_use(|&id| id == 99);
        assert!(!pool.has_in_use());
        pool.restore_in_use(|&id| id == 30);
        assert!(pool.has_in_use());

        pool.clear();
        assert!(pool.is_empty());
        assert_eq!(pool.total_bytes(), 0);
    }

    #[test]
    fn pool_crowding_expands_within_window_and_decays_after() {
        let first = sized(64);
        let second = sized(65);
        let third = sized(66);
        let mut pool = EffectTexturePool::<EffectTexture, u32>::with_crowding(
            first.byte_size(),
            first.byte_size() * 4,
            4,
        );
        let mut next = 0;
        let mut alloc = |pool: &mut EffectTexturePool<EffectTexture, u32>, key| {
            pool.begin_frame(10);
            let run = pool.begin_run();
            let id = *pool
                .acquire(key, true, || {
                    next += 1;
                    Ok::<_, ()>(next)
                })
                .unwrap()
                .1;
            pool.release_all();
            pool.trim(Some(run));
            id
        };

        let _ = alloc(&mut pool, first);
        let _ = alloc(&mut pool, second);
        let _ = alloc(&mut pool, third);
        assert_eq!(pool.len(), 2);

        let _ = alloc(&mut pool, first);
        assert_eq!(pool.len(), 3);
        assert_eq!(
            pool.total_bytes(),
            first.byte_size() + second.byte_size() + third.byte_size()
        );

        for _ in 0..4 {
            pool.begin_frame(10);
        }
        assert!(pool.trim(None));
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.total_bytes(), first.byte_size());

        let fourth = sized(67);
        let _ = alloc(&mut pool, fourth);
        let _ = alloc(&mut pool, second);
        for _ in 0..5 {
            pool.begin_frame(10);
        }
        let _ = alloc(&mut pool, first);
        assert_eq!(pool.len(), 1);
        assert!(pool.iter().any(|(key, _)| *key == first));
    }
}
