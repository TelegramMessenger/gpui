use std::{
    os::fd::AsFd as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Context as _;
use gpui::{Bounds, DevicePixels, Scene, Size};
use gpui_renderer_cpu::{Canvas, CpuRenderer};
use wayland_client::{
    Proxy,
    protocol::{wl_buffer, wl_shm, wl_surface},
};

use super::client::Globals;
use crate::linux::{CpuSurface, SharedMemory};

const MAX_BUFFERS: usize = 3;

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
    pending: Bounds<DevicePixels>,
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
            pending: Bounds {
                origin: Default::default(),
                size: self.size,
            },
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

        if let Some(latest) = self.presented {
            if latest != slot {
                let (previous, next): (&Buffer, &mut Buffer) = if latest < slot {
                    let (before, after) = self.buffers.split_at_mut(slot);
                    (&before[latest], &mut after[0])
                } else {
                    let (before, after) = self.buffers.split_at_mut(latest);
                    (&after[0], &mut before[slot])
                };
                copy_rows(
                    previous.memory.read_pixels(),
                    next.memory.pixels(),
                    width,
                    next.pending,
                );
            }
        } else {
            renderer.forget();
        }
        let buffer = &mut self.buffers[slot];
        buffer.pending = Bounds::default();
        let canvas = Canvas::new(
            buffer.memory.pixels(),
            self.size.width.into(),
            self.size.height.into(),
        );
        let changed = renderer.draw(scene, canvas, 1);
        for region in changed.iter().copied() {
            let bounds = Bounds::from(region);
            for (index, buffer) in self.buffers.iter_mut().enumerate() {
                if index == slot {
                    continue;
                }
                buffer.pending = if buffer.pending.is_empty() {
                    bounds
                } else {
                    buffer.pending.union(&bounds)
                };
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

    #[test]
    fn the_compositor_must_release_a_submitted_buffer_before_reuse() {
        let availability = BufferAvailability::default();
        assert!(availability.available());
        availability.submit();
        assert!(!availability.available());
        availability.clone().released();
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
}
