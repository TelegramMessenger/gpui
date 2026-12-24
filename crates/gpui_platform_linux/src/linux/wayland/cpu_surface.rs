use std::{
    os::fd::AsFd as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Context as _;
use gpui::{Bounds, DevicePixels, Scene, Size};
use gpui_renderer_cpu::{Canvas, CpuRenderer, MAX_DAMAGE_REGIONS};
use smallvec::{SmallVec, smallvec};
use wayland_client::{
    Proxy,
    protocol::{wl_buffer, wl_shm, wl_surface},
};

use super::client::Globals;
use crate::linux::{CpuSurface, SharedMemory};

const MAX_BUFFERS: usize = 3;

/// Enough for the two frames that a buffer misses when all of them take turns.
const MAX_STALE_PARTS: usize = 2 * MAX_DAMAGE_REGIONS;

pub(super) struct WaylandCpuSurface {
    globals: Globals,
    surface: wl_surface::WlSurface,
    size: Size<DevicePixels>,
    format: wl_shm::Format,
    buffers: Vec<Buffer>,
    presented: Option<usize>,
}

#[derive(Clone, Default)]
pub(super) struct BufferAvailability(Arc<AtomicBool>);

impl BufferAvailability {
    fn available(&self) -> bool {
        !self.0.load(Ordering::Acquire)
    }

    fn submit(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn released(&self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Buffer {
    proxy: wl_buffer::WlBuffer,
    memory: SharedMemory,
    availability: BufferAvailability,
    pending: StaleParts,
}

/// What changed in a window since a buffer was drawn.
#[derive(Default)]
struct StaleParts(SmallVec<[Bounds<DevicePixels>; MAX_STALE_PARTS]>);

impl StaleParts {
    fn add(&mut self, part: Bounds<DevicePixels>) {
        if self.0.iter().any(|stale| part.is_contained_within(stale)) {
            return;
        }
        self.0.retain(|stale| !stale.is_contained_within(&part));
        if self.0.len() == MAX_STALE_PARTS {
            let all = self.0.drain(..).fold(part, |all, stale| all.union(&stale));
            self.0.push(all);
        } else {
            self.0.push(part);
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

impl WaylandCpuSurface {
    pub(super) fn new(surface: wl_surface::WlSurface, globals: Globals) -> Self {
        Self {
            globals,
            surface,
            size: Size::default(),
            format: wl_shm::Format::Argb8888,
            buffers: Vec::new(),
            presented: None,
        }
    }

    fn buffer(&self, pixels: usize) -> anyhow::Result<Buffer> {
        let length = i32::try_from(pixels * size_of::<u32>())?;
        let width = i32::from(self.size.width);
        let height = i32::from(self.size.height);
        let (memory, descriptor) = SharedMemory::new(pixels)?;
        let availability = BufferAvailability::default();
        let pool = self
            .globals
            .shm
            .create_pool(descriptor.as_fd(), length, &self.globals.qh, ());
        let proxy = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            self.format,
            &self.globals.qh,
            availability.clone(),
        );
        pool.destroy();
        Ok(Buffer {
            proxy,
            memory,
            availability,
            pending: StaleParts(smallvec![Bounds {
                origin: Default::default(),
                size: self.size,
            }]),
        })
    }
}

impl CpuSurface for WaylandCpuSurface {
    fn configure(&mut self, size: Size<DevicePixels>, transparent: bool) {
        self.size = size;
        self.format = if transparent {
            wl_shm::Format::Argb8888
        } else {
            wl_shm::Format::Xrgb8888
        };
        self.buffers.clear();
        self.presented = None;
    }

    fn draw(&mut self, renderer: &mut CpuRenderer, scene: &Scene) -> anyhow::Result<bool> {
        let width = usize::from(self.size.width);
        let height = usize::from(self.size.height);
        let count = width
            .checked_mul(height)
            .context("the Wayland window is too large to draw")?;
        let slot = if let Some(slot) = self
            .buffers
            .iter()
            .position(|buffer| buffer.availability.available())
        {
            slot
        } else if self.buffers.len() < MAX_BUFFERS {
            self.buffers.push(self.buffer(count)?);
            self.buffers.len() - 1
        } else {
            return Ok(false);
        };

        if self.presented.is_none() {
            renderer.forget();
        }
        let pending = std::mem::take(&mut self.buffers[slot].pending);
        let canvas = Canvas::new(
            self.buffers[slot].memory.pixels(),
            self.size.width.into(),
            self.size.height.into(),
        );
        let changed = renderer.draw(scene, canvas, 1);
        if let Some(latest) = self.presented
            && latest != slot
        {
            let (previous, next): (&Buffer, &mut Buffer) = if latest < slot {
                let (before, after) = self.buffers.split_at_mut(slot);
                (&before[latest], &mut after[0])
            } else {
                let (before, after) = self.buffers.split_at_mut(latest);
                (&after[0], &mut before[slot])
            };
            copy_unpainted_rows(
                previous.memory.read_pixels(),
                next.memory.pixels(),
                width,
                &pending,
                &changed,
            );
        }
        for region in changed.iter().copied() {
            let bounds = Bounds::from(region);
            for (index, buffer) in self.buffers.iter_mut().enumerate() {
                if index == slot {
                    continue;
                }
                buffer.pending.add(bounds);
            }
            if self.surface.version() >= 4 {
                self.surface.damage_buffer(
                    bounds.left().into(),
                    bounds.top().into(),
                    bounds.size.width.into(),
                    bounds.size.height.into(),
                );
            }
        }
        if self.surface.version() < 4 {
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
        }

        let buffer = &mut self.buffers[slot];
        buffer.availability.submit();
        self.surface.attach(Some(&buffer.proxy), 0, 0);
        self.surface.commit();
        self.presented = Some(slot);
        Ok(true)
    }

    fn is_intact(&self) -> bool {
        self.presented.is_some()
    }
}

/// Copies the parts of `pending` not overwritten by any region in `painted`.
fn copy_unpainted_rows(
    source: &[u32],
    destination: &mut [u32],
    width: usize,
    pending: &StaleParts,
    painted: &[gpui_renderer_cpu::DamageRegion],
) {
    let mut remaining = pending.0.to_vec();
    let mut next = Vec::new();
    for region in painted {
        if remaining.is_empty() {
            return;
        }
        let cut = Bounds::from(*region);
        if cut.is_empty() {
            continue;
        }
        next.clear();
        for rect in remaining.drain(..) {
            subtract_bounds(rect, cut, &mut next);
        }
        std::mem::swap(&mut remaining, &mut next);
    }
    for rect in remaining {
        copy_rows(source, destination, width, rect);
    }
}

fn subtract_bounds(
    rect: Bounds<DevicePixels>,
    cut: Bounds<DevicePixels>,
    out: &mut Vec<Bounds<DevicePixels>>,
) {
    let left = rect.left().max(cut.left());
    let top = rect.top().max(cut.top());
    let right = rect.right().min(cut.right());
    let bottom = rect.bottom().min(cut.bottom());
    if left >= right || top >= bottom {
        out.push(rect);
        return;
    }
    if rect.top() < top {
        out.push(Bounds::from_corners(
            gpui::point(rect.left(), rect.top()),
            gpui::point(rect.right(), top),
        ));
    }
    if bottom < rect.bottom() {
        out.push(Bounds::from_corners(
            gpui::point(rect.left(), bottom),
            gpui::point(rect.right(), rect.bottom()),
        ));
    }
    if rect.left() < left {
        out.push(Bounds::from_corners(
            gpui::point(rect.left(), top),
            gpui::point(left, bottom),
        ));
    }
    if right < rect.right() {
        out.push(Bounds::from_corners(
            gpui::point(right, top),
            gpui::point(rect.right(), bottom),
        ));
    }
}

fn copy_rows(source: &[u32], destination: &mut [u32], width: usize, region: Bounds<DevicePixels>) {
    let columns = usize::from(region.left())..usize::from(region.right());
    for row in usize::from(region.top())..usize::from(region.bottom()) {
        let part = row * width + columns.start..row * width + columns.end;
        destination[part.clone()].copy_from_slice(&source[part]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};
    use gpui_renderer_cpu::DamageRegion;

    #[test]
    fn the_compositor_must_release_a_submitted_buffer_before_reuse() {
        let availability = BufferAvailability::default();
        assert!(availability.available());
        availability.submit();
        assert!(!availability.available());
        availability.released();
        assert!(availability.available());
    }

    #[test]
    fn a_reused_buffer_only_needs_its_stale_rows() {
        let source = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let mut destination = [0; 9];
        let region = Bounds {
            origin: point(DevicePixels(1), DevicePixels(1)),
            size: size(DevicePixels(2), DevicePixels(2)),
        };
        copy_rows(&source, &mut destination, 3, region);
        assert_eq!(destination, [0, 0, 0, 0, 5, 6, 0, 8, 9]);
    }

    #[test]
    fn unpainted_copy_skips_pixels_freshly_drawn_this_frame() {
        let source: Vec<u32> = (1..=16).collect();
        let pending = StaleParts(smallvec![Bounds {
            origin: point(DevicePixels(0), DevicePixels(0)),
            size: size(DevicePixels(4), DevicePixels(4)),
        }]);

        // Full overwrite copies nothing.
        let mut dest = vec![99; 16];
        copy_unpainted_rows(
            &source,
            &mut dest,
            4,
            &pending,
            &[DamageRegion {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            }],
        );
        assert_eq!(dest, vec![99; 16]);

        // Interior hole preserves freshly painted pixels and copies the surrounding ring.
        let mut dest = vec![99; 16];
        copy_unpainted_rows(
            &source,
            &mut dest,
            4,
            &pending,
            &[DamageRegion {
                left: 1,
                top: 1,
                right: 3,
                bottom: 3,
            }],
        );
        assert_eq!(
            dest,
            vec![
                1, 2, 3, 4, //
                5, 99, 99, 8, //
                9, 99, 99, 12, //
                13, 14, 15, 16,
            ]
        );
    }

    #[test]
    fn changes_far_apart_leave_the_pixels_between_them() {
        let source: Vec<u32> = (1..=16).collect();
        let corner = |left: i32, top: i32| Bounds {
            origin: point(DevicePixels(left), DevicePixels(top)),
            size: size(DevicePixels(1), DevicePixels(2)),
        };
        let mut pending = StaleParts::default();
        for part in [corner(0, 0), corner(3, 2), corner(0, 0)] {
            pending.add(part);
        }

        let mut dest = vec![99; 16];
        copy_unpainted_rows(&source, &mut dest, 4, &pending, &[]);
        assert_eq!(
            dest,
            vec![
                1, 99, 99, 99, //
                5, 99, 99, 99, //
                99, 99, 99, 12, //
                99, 99, 99, 16,
            ]
        );
    }

    #[test]
    fn a_buffer_out_of_use_catches_up_with_everything_that_changed() {
        let source: Vec<u32> = (0..400).collect();
        let mut pending = StaleParts::default();
        let mut changed = Vec::new();
        for index in (0..400).step_by(9) {
            let part = Bounds {
                origin: point(DevicePixels(index % 20), DevicePixels(index / 20)),
                size: size(DevicePixels(1), DevicePixels(1)),
            };
            pending.add(part);
            changed.push(index as usize);
        }
        assert!(pending.0.len() <= MAX_STALE_PARTS);

        let mut dest = vec![0; 400];
        copy_unpainted_rows(&source, &mut dest, 20, &pending, &[]);
        assert!(changed.iter().all(|&index| dest[index] == source[index]));
    }
}
