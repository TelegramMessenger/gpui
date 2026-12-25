use gpui::CompositeGroup;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(super) struct GroupTargetPool {
    pub(super) pool: gpui::GroupTargetPool<wgpu::Texture, Arc<AtomicBool>>,
    last_submission: Option<wgpu::SubmissionIndex>,
}

impl GroupTargetPool {
    pub(super) fn prepare(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        max_texture_size: u32,
        groups: &[CompositeGroup],
    ) -> anyhow::Result<()> {
        if !self.pool.is_retirement_held() {
            self.reclaim(device, false)?;
        }
        self.pool.prepare(
            groups,
            max_texture_size,
            |texture, width, height| {
                texture.width() == width && texture.height() == height && texture.format() == format
            },
            |width, height| {
                Ok::<_, anyhow::Error>(Self::create_texture(device, format, width, height))
            },
        )
    }

    pub(super) fn retire_submitted(
        &mut self,
        queue: &wgpu::Queue,
        submission: Option<wgpu::SubmissionIndex>,
    ) {
        self.last_submission = submission;
        self.pool.retire_with(|| {
            let done = Arc::new(AtomicBool::new(false));
            queue.on_submitted_work_done({
                let done = Arc::clone(&done);
                move || done.store(true, Ordering::Release)
            });
            done
        });
    }

    pub(super) fn reclaim(&mut self, device: &wgpu::Device, wait: bool) -> anyhow::Result<()> {
        let waited = if wait {
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: self.last_submission.clone(),
                    timeout: Some(std::time::Duration::from_secs(30)),
                })
                .map_err(|error| anyhow::anyhow!("waiting for WGPU group targets: {error}"))?
                .wait_finished()
        } else {
            let _ = device.poll(wgpu::PollType::Poll);
            false
        };
        // This pool's last submission covers all of its frames; the shared queue callback may wait
        // behind later work from another window.
        self.pool
            .reclaim(wait, |done| waited || done.load(Ordering::Acquire));
        Ok(())
    }

    pub(super) fn release_unused(&mut self, device: &wgpu::Device) {
        let _ = device.poll(wgpu::PollType::Poll);
        self.pool
            .release_unused(|done| done.load(Ordering::Acquire));
    }

    fn create_texture(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("composite_group_target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use gpui::{Bounds, ScaledPixels, point, size};

    fn bounds(width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    fn group(width: f32) -> CompositeGroup {
        CompositeGroup {
            clip: None,
            opacity: 0.75,
            content_bounds: bounds(width, 10.),
            visible_bounds: bounds(width, 10.),
            hidden: false,
            depth: 1,
            parent: None,
        }
    }

    #[test]
    fn group_targets_reuse_only_matching_formats() -> anyhow::Result<()> {
        let (context, _) = crate::WgpuContext::new_headless()?;
        let mut pool = GroupTargetPool::default();
        let groups = [group(12.)];
        let format_a = wgpu::TextureFormat::Bgra8Unorm;
        let format_b = wgpu::TextureFormat::Rgba8Unorm;

        pool.prepare(&context.device, format_a, 8192, &groups)?;
        let first_id = pool.pool.live()[0].id;
        assert_eq!(pool.pool.live()[0].texture.format(), format_a);
        pool.pool.release_unsubmitted();

        pool.prepare(&context.device, format_a, 8192, &groups)?;
        assert_eq!(pool.pool.live()[0].id, first_id);
        assert_eq!(pool.pool.live()[0].texture.format(), format_a);
        pool.pool.release_unsubmitted();

        pool.prepare(&context.device, format_b, 8192, &groups)?;
        assert_eq!(pool.pool.live()[0].texture.format(), format_b);
        assert_ne!(pool.pool.live()[0].id, first_id);
        Ok(())
    }

    #[test]
    fn resizing_groups_preserves_matches_after_misses_in_paint_order() -> anyhow::Result<()> {
        let (context, format) = crate::WgpuContext::new_headless()?;
        let mut pool = GroupTargetPool::default();
        let draw = |pool: &mut GroupTargetPool, widths: &[f32]| -> anyhow::Result<Vec<u64>> {
            let groups: Vec<_> = widths.iter().copied().map(group).collect();
            pool.prepare(&context.device, format, 8192, &groups)?;
            let ids: Vec<_> = pool.pool.live().iter().map(|target| target.id).collect();
            assert_eq!(pool.pool.cached_target_count(), groups.len());
            assert!(
                ids.iter()
                    .copied()
                    .eq(pool.pool.last_frame().iter().map(|entry| entry.id))
            );
            Ok(ids)
        };
        let old = draw(&mut pool, &[12., 24., 36., 48.])?;
        let new = draw(&mut pool, &[60., 36., 72., 12., 36.])?;
        assert_eq!(new[1], old[2]);
        assert_eq!(new[3], old[0]);
        for i in [0, 2, 4] {
            assert!(!old.contains(&new[i]));
        }
        let mut unique = new;
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 5);
        Ok(())
    }

    #[test]
    fn waiting_for_group_targets_does_not_depend_on_a_later_callback() -> anyhow::Result<()> {
        let (context, format) = crate::WgpuContext::new_headless()?;
        let mut pool = GroupTargetPool::default();
        pool.prepare(&context.device, format, 8192, &[group(8.)])?;
        pool.last_submission = context.queue.submit([]);
        assert!(pool.last_submission.is_some());
        // Another window can submit work to the shared queue between frame submission and callback
        // registration.
        pool.pool.retire_with(|| Arc::new(AtomicBool::new(false)));

        pool.reclaim(&context.device, false)?;
        assert_eq!(pool.pool.free_len(), 0);
        pool.reclaim(&context.device, true)?;
        assert_eq!(pool.pool.free_len(), 1);
        assert_eq!(pool.pool.retired_len(), 0);
        Ok(())
    }
}
