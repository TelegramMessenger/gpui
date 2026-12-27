use std::sync::{Arc, atomic::AtomicBool};

use anyhow::Context as _;
use gpui::{DevicePixels, Scene, WindowBackgroundAppearance, size};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW},
    },
    core::w,
};

use super::{DirectXDevices, Result, get_device, get_dxgi_factory};
use crate::{D3D11Renderer, FontRenderingParams};

/// A hidden top-level window.
pub(crate) struct TestWindow(HWND);

impl TestWindow {
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: STATIC is a system class. The test owns this window.
        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("GPUI test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                160,
                120,
                None,
                None,
                None,
                None,
            )?
        };
        Ok(Self(window))
    }

    pub(crate) fn renderer(&self, devices: &DirectXDevices) -> Result<D3D11Renderer> {
        let font_params = FontRenderingParams {
            gamma_ratios: [0.0; 4],
            grayscale_enhanced_contrast: 0.0,
            subpixel_enhanced_contrast: 0.0,
            is_bgr: false,
        };
        let is_lost = Arc::new(AtomicBool::new(false));
        D3D11Renderer::new(self.0, devices, true, font_params, is_lost)
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        // SAFETY: This test owns the HWND on the thread that created it.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

#[test]
fn a_minimized_warp_window_stays_bufferless_during_device_recovery() -> Result<()> {
    fn warp_devices() -> Result<DirectXDevices> {
        let dxgi_factory = get_dxgi_factory(false)?;
        // SAFETY: The live factory returns the software adapter without changing system GPU state.
        let adapter = unsafe { dxgi_factory.EnumWarpAdapter()? };
        let mut context = None;
        let device = get_device(&adapter, Some(&mut context), None, false)?;
        Ok(DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context: context.context("WARP device has no immediate context")?,
            shaders: Arc::default(),
        })
    }

    let window = TestWindow::new()?;
    let mut renderer = window.renderer(&warp_devices()?)?;
    assert!(renderer.gpu_specs()?.is_software_emulated);
    let target = size(DevicePixels(128), DevicePixels(96));
    renderer.try_resize(target)?;
    assert!(renderer.render_target().is_some());
    renderer.release_window_buffers()?;
    assert!(renderer.render_target().is_none());
    // Replace only this renderer's healthy WARP device to exercise the recovery path.
    renderer.handle_device_lost(&warp_devices()?)?;
    assert!(renderer.render_target().is_none());

    renderer.try_resize(target)?;
    renderer.mark_drawable();
    renderer.render(&Scene::default(), [1.0; 4])?;
    let image = renderer.read_render_target(WindowBackgroundAppearance::Opaque)?;
    assert_eq!(image.size(), target);
    assert_eq!(image.pixels()[0], [255; 4]);
    Ok(())
}

#[test]
fn release_window_buffers_shrinks_grown_pipeline_buffers() -> Result<()> {
    fn warp_devices() -> Result<DirectXDevices> {
        let dxgi_factory = get_dxgi_factory(false)?;
        // SAFETY: The live factory returns the software adapter without changing system GPU state.
        let adapter = unsafe { dxgi_factory.EnumWarpAdapter()? };
        let mut context = None;
        let device = get_device(&adapter, Some(&mut context), None, false)?;
        Ok(DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context: context.context("WARP device has no immediate context")?,
            shaders: Arc::default(),
        })
    }

    let window = TestWindow::new()?;
    let mut renderer = window.renderer(&warp_devices()?)?;
    let initial = renderer.pipeline_buffer_capacities();
    renderer.grow_quad_buffer_for_test(4096)?;
    assert!(renderer.pipeline_buffer_capacities()[1] >= 4096);
    renderer.release_window_buffers()?;
    assert_eq!(renderer.pipeline_buffer_capacities(), initial);
    Ok(())
}
