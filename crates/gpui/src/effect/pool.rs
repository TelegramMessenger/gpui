use std::{
    collections::VecDeque,
    rc::{Rc, Weak},
};

use anyhow::Context as _;
use gpui_util::collections::FxHashMap;

use crate::{Bounds, ScaledPixels};

use super::{
    EffectImage, EffectStep, EffectTarget, EffectTexture, effect_scissor, effect_texture_aliases,
};

/// Unused textures are dropped while the pool takes more than this.
#[doc(hidden)]
pub const EFFECT_POOL_BYTES: u64 = 32 << 20;
/// Raised pool budget while recently evicted textures are requested again.
#[doc(hidden)]
pub const CROWDED_EFFECT_POOL_BYTES: u64 = 128 << 20;
pub(super) const CROWDED_WINDOW: u64 = 64;

/// Splits items that follow each other into groups in which none reads what an earlier one draws.
#[doc(hidden)]
pub fn effect_groups<T>(items: &[T], reads: impl Fn(&T, &T) -> bool) -> impl Iterator<Item = &[T]> {
    let mut rest = items;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let len = (1..rest.len())
            .find(|&index| rest[..index].iter().any(|other| reads(&rest[index], other)))
            .unwrap_or(rest.len());
        let (group, tail) = rest.split_at(len);
        rest = tail;
        Some(group)
    })
}

#[doc(hidden)]
pub trait EffectPoolKey: Copy + PartialEq {
    fn byte_size(self) -> u64;
}

impl EffectPoolKey for EffectTexture {
    fn byte_size(self) -> u64 {
        EffectTexture::byte_size(self)
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectPoolScope(u32);

#[doc(hidden)]
pub struct PooledEffectTexture<K, T> {
    pub key: K,
    pub texture: T,
    in_use_scope: u32,
    last_frame: u64,
    last_run: u64,
}

impl<K, T> PooledEffectTexture<K, T> {
    pub fn is_in_use(&self) -> bool {
        self.in_use_scope != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrimMode {
    ProtectRecent,
    Unprotected,
}

/// Reuses temporary GPU textures across backdrop effects with a crowded-pool thrashing guard.
#[doc(hidden)]
pub struct EffectTexturePool<K, T> {
    /// Base memory budget in bytes before idle textures are evicted.
    pub bytes_limit: u64,
    entries: Vec<PooledEffectTexture<K, T>>,
    dropped: VecDeque<(K, u64)>,
    crowded_until: u64,
    frame: u64,
    run: u64,
    scope: u32,
    peak_bytes: u64,
}

impl<K, T> Default for EffectTexturePool<K, T> {
    fn default() -> Self {
        Self {
            bytes_limit: EFFECT_POOL_BYTES,
            entries: Vec::new(),
            dropped: VecDeque::new(),
            crowded_until: 0,
            frame: 0,
            run: 0,
            scope: 1,
            peak_bytes: 0,
        }
    }
}

impl<K: EffectPoolKey, T: Clone> EffectTexturePool<K, T> {
    pub fn frame(&self) -> u64 {
        self.frame
    }

    pub fn run(&self) -> u64 {
        self.run
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, PooledEffectTexture<K, T>> {
        self.entries.iter()
    }

    pub fn peak_bytes(&self) -> u64 {
        self.peak_bytes
    }

    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.key.byte_size()).sum()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.dropped.clear();
        self.crowded_until = 0;
        self.scope = 1;
    }

    /// Advances the frame counter, drops idle textures, and clears active leases.
    pub fn begin_frame(&mut self, idle_frames: u64) -> bool {
        self.frame += 1;
        let oldest = self.frame.saturating_sub(idle_frames);
        let removed = self.retain_entries(|entry| entry.last_frame >= oldest);
        // A frame that failed may not have returned its textures.
        self.release_in_use();
        self.prune_dropped();
        removed
    }

    pub fn begin_run(&mut self) {
        self.run += 1;
    }

    pub fn release_in_use(&mut self) {
        self.pop_scope(EffectPoolScope(1));
    }

    /// Drops textures that the current frame did not use.
    pub fn release_unused(&mut self) -> bool {
        let frame = self.frame;
        self.retain_entries(|entry| entry.last_frame == frame)
    }

    /// Starts a nested lease scope so temporary image builds release only their own textures.
    pub fn push_scope(&mut self) -> EffectPoolScope {
        self.scope += 1;
        EffectPoolScope(self.scope)
    }

    pub fn pop_scope(&mut self, scope: EffectPoolScope) {
        for entry in &mut self.entries {
            if entry.in_use_scope >= scope.0 {
                entry.in_use_scope = 0;
            }
        }
        self.scope = scope.0.saturating_sub(1).max(1);
    }

    /// Drops oldest unused textures down to the base budget without protecting the previous frame.
    pub fn trim_unprotected(&mut self) -> bool {
        self.trim_for(0, TrimMode::Unprotected)
    }

    /// Releases active leases and trims idle textures down to the active budget.
    pub fn end_run(&mut self) -> bool {
        self.release_in_use();
        self.trim_for(0, TrimMode::ProtectRecent)
    }

    fn retain_entries(&mut self, f: impl FnMut(&PooledEffectTexture<K, T>) -> bool) -> bool {
        let before = self.entries.len();
        self.entries.retain(f);
        if self.entries.is_empty() {
            self.entries.shrink_to_fit();
        }
        self.entries.len() != before
    }

    fn prune_dropped(&mut self) {
        let oldest = self.frame.saturating_sub(CROWDED_WINDOW);
        self.dropped.retain(|&(_, frame)| frame >= oldest);
    }

    fn trim_for(&mut self, incoming_bytes: u64, mode: TrimMode) -> bool {
        let protect_recent = mode == TrimMode::ProtectRecent;
        let factor = CROWDED_EFFECT_POOL_BYTES / EFFECT_POOL_BYTES;
        let limit = if protect_recent && self.frame < self.crowded_until {
            self.bytes_limit.saturating_mul(factor)
        } else {
            self.bytes_limit
        };
        let mut bytes = self.bytes();
        let mut evicted = false;
        while bytes.saturating_add(incoming_bytes) > limit {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| {
                    !entry.is_in_use()
                        && (!protect_recent
                            || (entry.last_run != self.run
                                && entry.last_frame.saturating_add(1) < self.frame))
                })
                .min_by_key(|(_, entry)| (entry.last_frame, entry.last_run));
            let Some((index, _)) = oldest else {
                break;
            };
            let key = self.entries.swap_remove(index).key;
            bytes -= key.byte_size();
            if protect_recent {
                self.dropped.push_back((key, self.frame));
            }
            evicted = true;
        }
        evicted
    }

    /// Acquires a free texture matching `key`, trimming before `create` runs.
    pub fn acquire<E>(
        &mut self,
        key: K,
        on_evict: impl FnOnce(),
        create: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let index = match self
            .entries
            .iter()
            .position(|entry| !entry.is_in_use() && entry.key == key)
        {
            Some(index) => index,
            None => {
                // Separate runs or encodes only protect the previous frame's textures.
                // Raise the limit while recently evicted textures are requested again.
                self.prune_dropped();
                if self.dropped.iter().any(|(dropped, _)| *dropped == key) {
                    self.crowded_until = self.frame + CROWDED_WINDOW;
                }
                if self.trim_for(key.byte_size(), TrimMode::ProtectRecent) {
                    on_evict();
                }
                let texture = create()?;
                self.entries.push(PooledEffectTexture {
                    key,
                    texture,
                    in_use_scope: 0,
                    last_frame: 0,
                    last_run: 0,
                });
                self.peak_bytes = self.peak_bytes.max(self.bytes());
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[index];
        entry.in_use_scope = self.scope;
        entry.last_frame = self.frame;
        entry.last_run = self.run;
        Ok(entry.texture.clone())
    }

    /// Acquires textures for `descriptions`, aliasing non-overlapping slots.
    pub fn allocate_slots<E>(
        &mut self,
        descriptions: &[EffectTexture],
        steps: &[EffectStep],
        mut on_evict: impl FnMut(),
        mut create: impl FnMut(EffectTexture) -> Result<T, E>,
    ) -> Result<Vec<T>, E>
    where
        K: From<EffectTexture>,
    {
        let aliases = effect_texture_aliases(descriptions, steps);
        let mut textures: Vec<T> = Vec::with_capacity(descriptions.len());
        for (&description, alias) in descriptions.iter().zip(aliases) {
            if let Some(previous) = alias {
                textures.push(textures[previous].clone());
                continue;
            }
            let key = description.into();
            let texture = self.acquire(key, &mut on_evict, || create(description))?;
            textures.push(texture);
        }
        Ok(textures)
    }
}

struct CachedEffectImage<T> {
    owner: Weak<EffectImage>,
    value: T,
}

/// Caches per-renderer resources for caller-owned [`EffectImage`]s by identity, dropping entries
/// once no strong reference remains.
#[doc(hidden)]
pub struct EffectImageCache<T> {
    entries: FxHashMap<*const EffectImage, CachedEffectImage<T>>,
}

impl<T> Default for EffectImageCache<T> {
    fn default() -> Self {
        Self {
            entries: FxHashMap::default(),
        }
    }
}

impl<T> EffectImageCache<T> {
    pub fn get(&self, image: &Rc<EffectImage>) -> Option<&T> {
        self.entries
            .get(&Rc::as_ptr(image))
            .map(|entry| &entry.value)
    }

    pub fn contains(&self, image: &Rc<EffectImage>) -> bool {
        self.entries.contains_key(&Rc::as_ptr(image))
    }

    pub fn insert(&mut self, image: &Rc<EffectImage>, value: T) {
        self.entries.insert(
            Rc::as_ptr(image),
            CachedEffectImage {
                owner: Rc::downgrade(image),
                value,
            },
        );
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.values_mut().map(|entry| &mut entry.value)
    }

    /// Drops entries whose [`EffectImage`] has no remaining strong references.
    pub fn prune(&mut self) -> bool {
        self.retain(|_| true)
    }

    /// Drops dead entries and any entry for which `keep` returns `false`, returning whether any
    /// entry was removed.
    pub fn retain(&mut self, mut keep: impl FnMut(&mut T) -> bool) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| keep(&mut entry.value) && entry.owner.strong_count() > 0);
        self.entries.len() != before
    }

    /// Resolves an offscreen draw target to its texture and mip level.
    pub fn offscreen_target<'a, U>(
        &'a self,
        step: &EffectStep,
        textures: &'a [U],
        image: Option<&'a U>,
        texture: impl FnOnce(&'a T) -> &'a U,
    ) -> anyhow::Result<(&'a U, u32)> {
        match step.target() {
            EffectTarget::Kept => {
                let image = step.kept_image().context("no kept image to draw to")?;
                let cached = self.get(image).context("no kept image to draw to")?;
                Ok((texture(cached), 0))
            }
            EffectTarget::Texture { index, mip } => {
                Ok((textures.get(index).context("no such effect texture")?, mip))
            }
            EffectTarget::Image => Ok((image.context("no image to draw to")?, 0)),
            EffectTarget::Frame => anyhow::bail!("not an offscreen draw"),
        }
    }
}

/// Resolves a compute step's storage target to its texture and mip level.
#[doc(hidden)]
pub fn effect_compute_target<'a, T>(
    target: EffectTarget,
    textures: &'a [T],
    image: Option<&'a T>,
) -> anyhow::Result<(&'a T, u32)> {
    match target {
        EffectTarget::Texture { index, mip } => {
            Ok((textures.get(index).context("no such effect texture")?, mip))
        }
        EffectTarget::Image => Ok((image.context("no image to write")?, 0)),
        EffectTarget::Frame | EffectTarget::Kept => {
            anyhow::bail!("only a compute step's target is a storage texture")
        }
    }
}

/// Returns the mip dimensions and scissor rectangle for an offscreen effect draw target.
#[doc(hidden)]
pub fn effect_target_scissor(
    area: Option<Bounds<ScaledPixels>>,
    size: [u32; 2],
    mip: u32,
) -> ([u32; 2], Option<[u32; 4]>) {
    let mip_size = size.map(|side| (side >> mip).max(1));
    let scissor = match area {
        Some(area) => effect_scissor(area, None, mip_size[0], mip_size[1]),
        None => Some([0, 0, mip_size[0], mip_size[1]]),
    };
    (mip_size, scissor)
}
