use crate::metal_atlas::MAX_TEXTURE_SIZE;
use gpui::{Bounds, CompositeGroup, ScaledPixels};
use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandBufferStatus, MTLDevice, MTLPixelFormat, MTLStorageMode,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

pub(super) struct GroupTarget {
    frame: GroupTargetFrame,
    _texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

struct RetiredGroupTargets {
    command_buffer: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    targets: Vec<GroupTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GroupTargetFrame {
    pub(super) id: u64,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) struct GroupTargetPool {
    next_id: u64,
    live: Vec<GroupTarget>,
    retired: Vec<RetiredGroupTargets>,
    free: Vec<GroupTarget>,
    last_frame: Vec<GroupTargetFrame>,
    hold_retirement: bool,
    #[cfg(test)]
    max_free_at_allocation: usize,
}

impl GroupTargetPool {
    pub(super) fn new() -> Self {
        Self {
            next_id: 1,
            live: Vec::new(),
            retired: Vec::new(),
            free: Vec::new(),
            last_frame: Vec::new(),
            hold_retirement: false,
            #[cfg(test)]
            max_free_at_allocation: 0,
        }
    }

    pub(super) fn prepare(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        groups: &[CompositeGroup],
    ) -> anyhow::Result<()> {
        if !self.hold_retirement {
            self.reclaim(false);
        }
        if !self.live.is_empty() {
            self.free.append(&mut self.live);
        }
        self.last_frame.clear();
        if groups.is_empty() {
            self.free.clear();
            return Ok(());
        }
        let max_texture_size = MAX_TEXTURE_SIZE.width.0 as u32;
        let extent = |target: &GroupTarget| (target.frame.width, target.frame.height);
        let mut pending = Vec::new();
        for group in groups {
            if group.hidden {
                continue;
            }
            let Some(size) = group_target_extent(group.visible_bounds, max_texture_size) else {
                continue;
            };
            // Keep short reorders in place without scanning the whole pool.
            let matched = self.last_frame.len();
            if pending.is_empty()
                && let Some(offset) = self.free[matched..]
                    .iter()
                    .take(8)
                    .position(|target| extent(target) == size)
            {
                self.free.swap(matched, matched + offset);
                self.last_frame.push(self.free[matched].frame);
            } else {
                pending.push((size, None));
            }
        }

        // Match the changed suffix by size, keeping the requests in group order.
        let matched = self.last_frame.len();
        if !pending.is_empty() && matched < self.free.len() {
            self.free[matched..].sort_unstable_by_key(extent);
            let mut by_size: Vec<_> = pending.iter_mut().collect();
            by_size.sort_unstable_by_key(|request| request.0);
            let mut available = self.free.drain(matched..).peekable();
            for (size, slot) in by_size {
                while available.next_if(|target| extent(target) < *size).is_some() {}
                *slot = available.next_if(|target| extent(target) == *size);
            }
        }

        // Drop unused textures before allocating any replacements.
        self.free.truncate(matched);
        std::mem::swap(&mut self.live, &mut self.free);
        self.live.reserve(pending.len());
        for ((width, height), target) in pending {
            let target = match target {
                Some(target) => target,
                None => self.create_target(device, width, height)?,
            };
            self.last_frame.push(target.frame);
            self.live.push(target);
        }
        Ok(())
    }

    pub(super) fn retire_encoded(&mut self, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>) {
        if self.live.is_empty() {
            return;
        }
        self.retired.push(RetiredGroupTargets {
            command_buffer: command_buffer.retain(),
            targets: std::mem::take(&mut self.live),
        });
    }

    pub(super) fn release_unsubmitted(&mut self) {
        self.free.append(&mut self.live);
        self.last_frame.clear();
    }

    pub(super) fn reclaim(&mut self, wait: bool) {
        self.retired.retain_mut(|batch| {
            if wait
                && !matches!(
                    batch.command_buffer.status(),
                    MTLCommandBufferStatus::NotEnqueued
                        | MTLCommandBufferStatus::Completed
                        | MTLCommandBufferStatus::Error
                )
            {
                batch.command_buffer.waitUntilCompleted();
            }
            if matches!(
                batch.command_buffer.status(),
                MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error
            ) {
                if self.free.is_empty() {
                    self.free = std::mem::take(&mut batch.targets);
                } else {
                    self.free.append(&mut batch.targets);
                }
                false
            } else {
                true
            }
        });
        if wait {
            self.hold_retirement = false;
        }
    }

    #[cfg(test)]
    pub(super) fn hold_retirement(&mut self) {
        self.hold_retirement = true;
    }

    #[cfg(test)]
    pub(super) fn last_frame(&self) -> &[GroupTargetFrame] {
        &self.last_frame
    }

    #[cfg(test)]
    pub(super) fn last_frame_bytes(&self) -> u64 {
        self.last_frame.iter().fold(0, |bytes, target| {
            bytes.saturating_add(u64::from(target.width) * u64::from(target.height) * 4)
        })
    }

    fn create_target(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        width: u32,
        height: u32,
    ) -> anyhow::Result<GroupTarget> {
        #[cfg(test)]
        {
            self.max_free_at_allocation = self.max_free_at_allocation.max(self.free.len());
        }
        let descriptor = MTLTextureDescriptor::new();
        // SAFETY: The dimensions are positive and limited to the largest texture Metal supports.
        unsafe {
            descriptor.setWidth(width as usize);
            descriptor.setHeight(height as usize);
        }
        descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        descriptor.setStorageMode(MTLStorageMode::Private);
        let texture = device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| anyhow::anyhow!("allocating Metal composite group target"))?;
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        Ok(GroupTarget {
            frame: GroupTargetFrame { id, width, height },
            _texture: texture,
        })
    }
}

pub(super) fn group_target_extent(
    bounds: Bounds<ScaledPixels>,
    max_texture_size: u32,
) -> Option<(u32, u32)> {
    if bounds.is_empty() || max_texture_size == 0 {
        return None;
    }
    let width = bounds.size.width.0.ceil();
    let height = bounds.size.height.0.ceil();
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return None;
    }
    Some((
        (width as u32).min(max_texture_size).max(1),
        (height as u32).min(max_texture_size).max(1),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};
    use objc2_metal::MTLCreateSystemDefaultDevice;

    fn bounds(width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    fn group(width: f32, height: f32) -> CompositeGroup {
        let bounds = bounds(width, height);
        CompositeGroup {
            clip: None,
            opacity: 1.,
            content_bounds: bounds,
            visible_bounds: bounds,
            hidden: false,
            depth: 1,
            parent: None,
        }
    }

    #[test]
    fn mixed_resize_keeps_group_order_and_reuses_matching_target() -> anyhow::Result<()> {
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            return Ok(());
        };
        let mut pool = GroupTargetPool::new();
        let same = group(12., 16.);
        pool.prepare(&device, &[group(8., 8.), same.clone()])?;
        let first = pool.last_frame()[0];
        let second = pool.last_frame()[1];
        pool.prepare(&device, &[group(9., 8.), same])?;

        assert_eq!(pool.live.len(), 2);
        assert_ne!(pool.live[0].frame.id, first.id);
        assert_eq!(pool.live[1].frame.id, second.id);
        assert_eq!(
            pool.last_frame(),
            &[
                GroupTargetFrame {
                    id: pool.live[0].frame.id,
                    width: 9,
                    height: 8,
                },
                second,
            ]
        );
        Ok(())
    }

    #[test]
    fn resize_drops_unused_targets_before_allocation() -> anyhow::Result<()> {
        let Some(device) = MTLCreateSystemDefaultDevice() else {
            return Ok(());
        };
        let mut pool = GroupTargetPool::new();
        pool.prepare(&device, &[group(8., 8.), group(16., 16.)])?;
        pool.release_unsubmitted();
        pool.prepare(&device, &[group(9., 8.), group(17., 16.)])?;
        assert_eq!(pool.max_free_at_allocation, 0);
        Ok(())
    }

    #[test]
    fn group_target_extent_ceils_visible_bounds() {
        assert_eq!(group_target_extent(bounds(10.2, 4.1), 16384), Some((11, 5)));
        assert_eq!(group_target_extent(bounds(0., 8.), 16384), None);
        assert_eq!(
            group_target_extent(bounds(20000., 8.), 16384),
            Some((16384, 8))
        );
    }
}
