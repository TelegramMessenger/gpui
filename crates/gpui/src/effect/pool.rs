use std::collections::VecDeque;

use super::{EffectStep, EffectTexture, PlacedEffect, effect_texture_aliases};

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
    filter: Option<(u64, usize)>,
    in_use_scope: u32,
    last_frame: u64,
    last_run: u64,
}

impl<K, T> PooledEffectTexture<K, T> {
    pub fn is_in_use(&self) -> bool {
        self.in_use_scope != 0 || self.filter.is_some()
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
    total_bytes: u64,
    active_leases: u32,
    dropped: VecDeque<(K, u64)>,
    crowded_until: u64,
    frame: u64,
    run: u64,
    scope: u32,
    filters: Vec<(usize, u64, usize)>,
    planned: bool,
    peak_bytes: u64,
}

impl<K, T> Default for EffectTexturePool<K, T> {
    fn default() -> Self {
        Self {
            bytes_limit: EFFECT_POOL_BYTES,
            entries: Vec::new(),
            total_bytes: 0,
            active_leases: 0,
            dropped: VecDeque::new(),
            crowded_until: 0,
            frame: 0,
            run: 0,
            scope: 1,
            filters: Vec::new(),
            planned: false,
            peak_bytes: 0,
        }
    }
}

impl<K: EffectPoolKey, T: Clone> EffectTexturePool<K, T> {
    pub fn needs_filter_plan(&self, scene: &crate::Scene) -> bool {
        !self.planned && scene.has_cacheable_filters()
    }

    pub(crate) fn plan(&mut self, filters: Vec<(usize, u64, usize)>, reset: bool) -> Vec<usize> {
        self.planned = true;
        self.filters = filters;
        let mut hits = Vec::new();
        let reset = reset || self.bytes() > self.bytes_limit;
        for entry in &mut self.entries {
            let Some((key, _)) = entry.filter else {
                continue;
            };
            if !reset && let Some(&(id, _, _)) = self.filters.iter().find(|f| f.1 == key) {
                entry.last_frame = self.frame + 1;
                hits.push(id);
            } else {
                entry.filter = None;
            }
        }
        hits
    }

    fn filter(&self, placed: &PlacedEffect) -> Option<(u64, usize)> {
        if self.filters.is_empty() {
            return None;
        }
        let id = std::ptr::from_ref(placed).addr();
        self.filters.iter().find(|f| f.0 == id).map(|f| (f.1, f.2))
    }

    pub fn filtered_first(&self, placed: &PlacedEffect) -> Option<usize> {
        let (key, first) = self.filter(placed)?;
        self.entries
            .iter()
            .any(|entry| matches!(entry.filter, Some((owner, _)) if owner == key))
            .then_some(first)
    }

    pub fn filtered_into(&self, placed: &PlacedEffect, out: &mut Vec<T>) -> Option<usize> {
        out.clear();
        let (key, first) = self.filter(placed)?;
        for entry in &self.entries {
            if let Some((owner, i)) = entry.filter
                && owner == key
            {
                if out.is_empty() {
                    out.resize(placed.effect.textures.len(), entry.texture.clone());
                }
                out[i] = entry.texture.clone();
            }
        }
        (!out.is_empty()).then_some(first)
    }

    pub fn filtered(&self, placed: &PlacedEffect) -> Option<(Vec<T>, usize)> {
        let mut slots = Vec::new();
        let first = self.filtered_into(placed, &mut slots)?;
        Some((slots, first))
    }

    pub fn save_filter(
        &mut self,
        placed: &PlacedEffect,
        textures: &[T],
        same: impl Fn(&T, &T) -> bool,
    ) {
        let Some((key, first)) = self.filter(placed) else {
            return;
        };
        if self.bytes() > self.bytes_limit {
            return;
        }
        for i in placed.effect.outputs(first) {
            if let Some(entry) = self
                .entries
                .iter_mut()
                .find(|e| same(&e.texture, &textures[i]))
            {
                entry.filter = Some((key, i));
            }
        }
    }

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
        debug_assert_eq!(
            self.total_bytes,
            self.entries
                .iter()
                .map(|entry| entry.key.byte_size())
                .sum::<u64>()
        );
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.filters.clear();
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.total_bytes = 0;
        self.active_leases = 0;
        self.dropped.clear();
        self.crowded_until = 0;
        self.scope = 1;
    }

    /// Advances the frame counter, drops idle textures, and clears active leases.
    pub fn begin_frame(&mut self, idle_frames: u64) -> bool {
        if !std::mem::take(&mut self.planned) && !self.filters.is_empty() {
            self.plan(Vec::new(), true);
            self.planned = false;
        }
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
        if self.active_leases > 0 {
            let mut remaining = 0u32;
            for entry in &mut self.entries {
                if entry.in_use_scope >= scope.0 {
                    entry.in_use_scope = 0;
                } else if entry.in_use_scope != 0 {
                    remaining += 1;
                }
            }
            self.active_leases = remaining;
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
        if self.total_bytes <= self.bytes_limit {
            return false;
        }
        self.trim_for(0, TrimMode::ProtectRecent)
    }

    fn retain_entries(&mut self, mut f: impl FnMut(&PooledEffectTexture<K, T>) -> bool) -> bool {
        let before = self.entries.len();
        let total_bytes = &mut self.total_bytes;
        let active_leases = &mut self.active_leases;
        self.entries.retain(|entry| {
            let keep = f(entry);
            if !keep {
                *total_bytes -= entry.key.byte_size();
                if entry.in_use_scope != 0 {
                    *active_leases = active_leases.saturating_sub(1);
                }
            }
            keep
        });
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
            let key_bytes = key.byte_size();
            self.total_bytes -= key_bytes;
            bytes -= key_bytes;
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
                self.total_bytes += key.byte_size();
                self.entries.push(PooledEffectTexture {
                    key,
                    texture,
                    filter: None,
                    in_use_scope: 0,
                    last_frame: 0,
                    last_run: 0,
                });
                self.peak_bytes = self.peak_bytes.max(self.total_bytes);
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[index];
        if entry.in_use_scope == 0 {
            self.active_leases += 1;
        }
        entry.in_use_scope = self.scope;
        entry.last_frame = self.frame;
        entry.last_run = self.run;
        Ok(entry.texture.clone())
    }

    /// Acquires textures for `descriptions` into `out`, aliasing non-overlapping slots.
    pub fn allocate_slots_into<E>(
        &mut self,
        descriptions: &[EffectTexture],
        steps: &[EffectStep],
        out: &mut Vec<T>,
        mut on_evict: impl FnMut(),
        mut create: impl FnMut(EffectTexture) -> Result<T, E>,
    ) -> Result<(), E>
    where
        K: From<EffectTexture>,
    {
        out.clear();
        if descriptions.is_empty() {
            return Ok(());
        }
        if let &[description] = descriptions {
            let texture =
                self.acquire(description.into(), &mut on_evict, || create(description))?;
            out.push(texture);
            return Ok(());
        }
        let aliases = effect_texture_aliases(descriptions, steps);
        out.reserve(descriptions.len());
        for (&description, alias) in descriptions.iter().zip(aliases) {
            if let Some(previous) = alias {
                out.push(out[previous].clone());
                continue;
            }
            let key = description.into();
            let texture = self.acquire(key, &mut on_evict, || create(description))?;
            out.push(texture);
        }
        Ok(())
    }

    /// Acquires textures for `descriptions`, aliasing non-overlapping slots.
    pub fn allocate_slots<E>(
        &mut self,
        descriptions: &[EffectTexture],
        steps: &[EffectStep],
        on_evict: impl FnMut(),
        create: impl FnMut(EffectTexture) -> Result<T, E>,
    ) -> Result<Vec<T>, E>
    where
        K: From<EffectTexture>,
    {
        let mut textures = Vec::new();
        self.allocate_slots_into(descriptions, steps, &mut textures, on_evict, create)?;
        Ok(textures)
    }
}
