use std::ops::Deref;

/// The surface of a window. Each configuration of it makes a swapchain.
///
/// A window that isn't visible before its first frame can still change its size and transparency
/// until then. So its surface stays without a configuration, and the first frame makes the only
/// swapchain.
pub(super) struct WindowSurface {
    surface: wgpu::Surface<'static>,
    waits_for_first_frame: bool,
}

impl From<wgpu::Surface<'static>> for WindowSurface {
    fn from(surface: wgpu::Surface<'static>) -> Self {
        Self {
            waits_for_first_frame: surface.get_configuration().is_none(),
            surface,
        }
    }
}

impl WindowSurface {
    /// Applies a changed configuration, unless the first frame is still going to do that.
    pub(super) fn configure(&self, device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) {
        if !self.waits_for_first_frame {
            self.surface.configure(device, config);
        }
    }

    pub(super) fn prepare_frame(
        &mut self,
        device: &wgpu::Device,
        config: &wgpu::SurfaceConfiguration,
    ) {
        if std::mem::take(&mut self.waits_for_first_frame) {
            self.surface.configure(device, config);
        }
    }
}

impl Deref for WindowSurface {
    type Target = wgpu::Surface<'static>;

    fn deref(&self) -> &Self::Target {
        &self.surface
    }
}

/// Whether a window stays invisible until its first frame. An X11 window shows up without one, and
/// would stay empty for longer if its first frame had to make the swapchain.
#[cfg(not(target_family = "wasm"))]
pub(super) fn appears_with_first_frame(window: raw_window_handle::RawWindowHandle) -> bool {
    matches!(window, raw_window_handle::RawWindowHandle::Wayland(_))
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use raw_window_handle::{
        DisplayHandle, HandleError, HasDisplayHandle, RawWindowHandle, WaylandWindowHandle,
        WebWindowHandle, XcbWindowHandle,
    };

    #[test]
    fn only_wayland_windows_appear_with_their_first_frame() {
        let wayland = WaylandWindowHandle::new(std::ptr::NonNull::dangling());
        assert!(appears_with_first_frame(RawWindowHandle::Wayland(wayland)));
        let xcb = XcbWindowHandle::new(std::num::NonZeroU32::MIN);
        assert!(!appears_with_first_frame(RawWindowHandle::Xcb(xcb)));
    }

    #[test]
    fn a_new_surface_is_configured_once() -> anyhow::Result<()> {
        #[derive(Debug)]
        struct NoDisplay;
        impl HasDisplayHandle for NoDisplay {
            fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
                Ok(DisplayHandle::web())
            }
        }

        // The surfaces of this backend need no window.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::NOOP,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions {
                noop: wgpu::NoopBackendOptions::enabled(),
                ..Default::default()
            },
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: Some(Box::new(NoDisplay)),
        });
        let window = RawWindowHandle::Web(WebWindowHandle::new(1));
        let surface = super::super::create_surface(&instance, window)?;
        let (device, _queue) = gpui::block_on(async {
            let adapter = instance.request_adapter(&Default::default()).await?;
            anyhow::Ok(adapter.request_device(&Default::default()).await?)
        })?;
        // No device can draw to them, so only the last configuration tells what happened.
        device.on_uncaptured_error(std::sync::Arc::new(|_| {}));
        let config = |size| wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: wgpu::TextureFormat::Bgra8Unorm,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size,
            height: size,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: Vec::new(),
        };
        let configured = |surface: &WindowSurface| Some(surface.get_configuration()?.width);

        let mut surface = WindowSurface::from(surface);
        surface.configure(&device, &config(8));
        assert_eq!(configured(&surface), None);
        surface.prepare_frame(&device, &config(16));
        assert_eq!(configured(&surface), Some(16));

        // From then on, each change applies at once, and a frame changes nothing.
        surface.configure(&device, &config(32));
        assert_eq!(configured(&surface), Some(32));
        surface.prepare_frame(&device, &config(64));
        assert_eq!(configured(&surface), Some(32));
        Ok(())
    }
}
