use crate::metal_atlas::MAX_TEXTURE_SIZE;
use gpui::CompositeGroup;
use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandBufferStatus, MTLDevice, MTLPixelFormat, MTLStorageMode,
    MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

type MetalTexture = Retained<ProtocolObject<dyn MTLTexture>>;
type MetalCommandBuffer = Retained<ProtocolObject<dyn MTLCommandBuffer>>;

#[derive(Default)]
pub(super) struct GroupTargetPool {
    pub(super) pool: gpui::GroupTargetPool<MetalTexture, MetalCommandBuffer>,
}

impl GroupTargetPool {
    pub(super) fn prepare(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        groups: &[CompositeGroup],
    ) -> anyhow::Result<()> {
        if groups.is_empty()
            && self.pool.cached_target_count() == 0
            && self.pool.last_frame().is_empty()
        {
            return Ok(());
        }
        if !self.pool.is_retirement_held() {
            self.reclaim(false);
        }
        self.pool.prepare(
            groups,
            MAX_TEXTURE_SIZE.width.0 as u32,
            |texture, width, height| {
                texture.width() == width as usize && texture.height() == height as usize
            },
            |width, height| Self::create_texture(device, width, height),
        )
    }

    pub(super) fn retire_encoded(&mut self, command_buffer: &ProtocolObject<dyn MTLCommandBuffer>) {
        self.pool.retire_with(|| command_buffer.retain());
    }

    pub(super) fn release_unused(&mut self) {
        self.pool
            .release_unused(|command_buffer| Self::is_complete(command_buffer, false));
    }

    pub(super) fn reclaim(&mut self, wait: bool) {
        self.pool.reclaim(wait, |command_buffer| {
            Self::is_complete(command_buffer, wait)
        });
    }

    fn is_complete(command_buffer: &ProtocolObject<dyn MTLCommandBuffer>, wait: bool) -> bool {
        let status = command_buffer.status();
        if wait
            && status != MTLCommandBufferStatus::NotEnqueued
            && status != MTLCommandBufferStatus::Completed
            && status != MTLCommandBufferStatus::Error
        {
            command_buffer.waitUntilCompleted();
        }
        matches!(
            command_buffer.status(),
            MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error
        )
    }

    fn create_texture(
        device: &ProtocolObject<dyn MTLDevice>,
        width: u32,
        height: u32,
    ) -> anyhow::Result<MetalTexture> {
        let descriptor = MTLTextureDescriptor::new();
        // SAFETY: The dimensions are positive and limited to the largest texture Metal supports.
        unsafe {
            descriptor.setWidth(width as usize);
            descriptor.setHeight(height as usize);
        }
        descriptor.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        descriptor.setStorageMode(MTLStorageMode::Private);
        device
            .newTextureWithDescriptor(&descriptor)
            .ok_or_else(|| anyhow::anyhow!("allocating Metal composite group target"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Bounds, GroupTargetFrame, ScaledPixels, point, size};
    use objc2::rc::{Weak, autoreleasepool};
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
        let mut pool = GroupTargetPool::default();
        let same = group(12., 16.);
        pool.prepare(&device, &[group(8., 8.), same.clone()])?;
        let first = pool.pool.last_frame()[0];
        let second = pool.pool.last_frame()[1];
        pool.prepare(&device, &[group(9., 8.), same])?;

        assert_eq!(pool.pool.live().len(), 2);
        assert_ne!(pool.pool.live()[0].id, first.id);
        assert_eq!(pool.pool.live()[1].id, second.id);
        assert_eq!(
            pool.pool.last_frame(),
            &[
                GroupTargetFrame {
                    id: pool.pool.live()[0].id,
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
        autoreleasepool(|_| -> anyhow::Result<()> {
            let mut pool = GroupTargetPool::default();
            pool.prepare(&device, &[group(8., 8.), group(16., 16.)])?;
            let old: Vec<_> = pool
                .pool
                .live()
                .iter()
                .map(|target| Weak::from_retained(&target.texture))
                .collect();
            pool.pool.release_unsubmitted();
            pool.pool.prepare(
                &[group(9., 8.), group(17., 16.)],
                MAX_TEXTURE_SIZE.width.0 as u32,
                |texture, width, height| {
                    texture.width() == width as usize && texture.height() == height as usize
                },
                |width, height| {
                    assert!(old.iter().all(|texture| texture.load().is_none()));
                    GroupTargetPool::create_texture(&device, width, height)
                },
            )?;
            Ok(())
        })
    }
}
