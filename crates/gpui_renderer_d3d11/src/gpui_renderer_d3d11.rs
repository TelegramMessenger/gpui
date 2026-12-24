#![cfg(target_os = "windows")]
#![doc = include_str!("../README.md")]

mod directx_atlas;
mod directx_devices;
mod directx_renderer;
#[cfg(any(test, feature = "headless-renderer"))]
mod headless;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;

use directx_devices::{DirectXDevices, try_to_recover_from_device_lost};
pub use directx_renderer::{D3D11Renderer, set_shader_cache_directory};
#[cfg(any(test, feature = "headless-renderer"))]
pub use headless::D3D11HeadlessRenderer;

/// How long a window waits for another recovery if the last one didn't help it.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Text rendering preferences used by the D3D11 glyph shaders.
#[derive(Clone, Copy)]
pub struct FontRenderingParams {
    pub gamma_ratios: [f32; 4],
    pub grayscale_enhanced_contrast: f32,
    pub subpixel_enhanced_contrast: f32,
    pub is_bgr: bool,
}

/// Shared D3D11 devices for windows in one graphics session.
#[derive(Clone)]
pub struct D3D11Session {
    devices: DirectXDevices,
    disable_direct_composition: bool,
    invalidate_devices: Arc<AtomicBool>,
}

impl D3D11Session {
    /// Creates the device set shared by the windows of a platform instance.
    pub fn new(disable_direct_composition: bool) -> Result<Self> {
        Ok(Self {
            devices: DirectXDevices::new().context("Creating DirectX devices")?,
            disable_direct_composition,
            invalidate_devices: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether windows need a DirectComposition presentation target.
    pub fn uses_direct_composition(&self) -> bool {
        !self.disable_direct_composition
    }

    /// Creates the renderer for a window with the platform's font preferences.
    pub fn create_renderer(
        &self,
        hwnd: HWND,
        font_params: FontRenderingParams,
    ) -> Result<D3D11Renderer> {
        D3D11Renderer::new(
            hwnd,
            &self.devices,
            self.disable_direct_composition,
            font_params,
            self.invalidate_devices.clone(),
        )
        .context("Creating DirectX renderer")
    }

    /// Rebuilds one window's resources using the recovered session's devices, requesting
    /// another recovery if that fails.
    pub fn recover_renderer(&self, renderer: &mut D3D11Renderer) {
        if let Err(error) = renderer.handle_device_lost(&self.devices) {
            log::error!("Failed to recover renderer, invalidating devices: {error:?}");
            // These devices may be lost as well.
            self.invalidate_devices.store(true, Ordering::Release);
        }
    }

    /// True for snapshots of the same session, including after device replacement.
    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.invalidate_devices, &other.invalidate_devices)
    }

    /// Returns a check for the frame thread. On device loss the callback receives
    /// the replacement session snapshot to install before drawing again. A check that
    /// fails to replace the devices can be repeated.
    pub fn device_monitor(
        &self,
        on_recovered: impl Fn(&D3D11Session) + Send + 'static,
    ) -> impl FnMut() -> Result<()> + Send + 'static {
        let mut monitor = DeviceMonitor::new(self.clone());
        move || {
            if !monitor.needs_new_devices(Instant::now()) {
                return Ok(());
            }

            // Recreating the device too soon after loss can leave windows blank.
            std::thread::sleep(Duration::from_millis(350));
            let create = || {
                try_to_recover_from_device_lost(|| {
                    DirectXDevices::new()
                        .context("Failed to recreate new DirectX devices after device lost")
                })
            };
            monitor.recover(create, &on_recovered, Instant::now)
        }
    }

    fn replace_devices(&mut self, create: impl FnOnce() -> Result<DirectXDevices>) -> Result<()> {
        self.devices = create()?;
        // Until the windows get the new devices, only resizes on the old ones can fail.
        self.invalidate_devices.store(false, Ordering::Release);
        Ok(())
    }
}

struct DeviceMonitor {
    session: D3D11Session,
    retry_at: Option<Instant>,
}

impl DeviceMonitor {
    fn new(session: D3D11Session) -> Self {
        Self {
            session,
            retry_at: None,
        }
    }

    /// Whether the devices are lost, or a window couldn't use them since they were created.
    fn needs_new_devices(&self, now: Instant) -> bool {
        // SAFETY: the device is a live COM object.
        if let Err(error) = unsafe { self.session.devices.device.GetDeviceRemovedReason() } {
            log::error!("DirectX device lost detected: {error:?}");
            return true;
        }
        self.session.invalidate_devices.load(Ordering::Acquire)
            && self.retry_at.is_none_or(|retry_at| now >= retry_at)
    }

    /// Replaces the devices and hands them to the windows. If a window still can't use
    /// them, it waits before the next attempt, which interrupts the windows that work.
    fn recover(
        &mut self,
        create: impl FnOnce() -> Result<DirectXDevices>,
        on_recovered: impl FnOnce(&D3D11Session),
        now: impl FnOnce() -> Instant,
    ) -> Result<()> {
        let result = self.session.replace_devices(create);
        if result.is_ok() {
            log::info!("DirectX devices successfully recreated.");
            on_recovered(&self.session);
        }
        let still_requested = self.session.invalidate_devices.load(Ordering::Acquire);
        self.retry_at = still_requested.then(|| now() + RETRY_INTERVAL);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_devices_answers_the_requests_made_about_the_old_ones() -> Result<()> {
        let mut session = D3D11Session::new(true)?;
        let requested = session.invalidate_devices.clone();
        session.replace_devices(|| {
            // A window failed to resize its swap chain on the lost device.
            requested.store(true, Ordering::Release);
            DirectXDevices::new()
        })?;
        assert!(!requested.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn a_request_for_devices_lasts_until_they_are_replaced() -> Result<()> {
        let now = Instant::now();
        let mut monitor = DeviceMonitor::new(D3D11Session::new(true)?);
        assert!(!monitor.needs_new_devices(now));
        request_devices(&monitor.session);
        assert!(monitor.needs_new_devices(now));

        let failed = monitor.recover(|| anyhow::bail!("no adapter"), |_| {}, || now);
        assert!(failed.is_err());
        let later = now + RETRY_INTERVAL;
        assert!(monitor.needs_new_devices(later));
        monitor.recover(DirectXDevices::new, |_| {}, || later)?;
        assert!(!monitor.needs_new_devices(later + RETRY_INTERVAL));
        Ok(())
    }

    #[test]
    fn a_window_that_never_recovers_does_not_interrupt_the_others_all_the_time() -> Result<()> {
        let now = Instant::now();
        let mut monitor = DeviceMonitor::new(D3D11Session::new(true)?);
        monitor.recover(DirectXDevices::new, request_devices, || now)?;
        assert!(!monitor.needs_new_devices(now));
        assert!(monitor.needs_new_devices(now + RETRY_INTERVAL));
        Ok(())
    }

    #[test]
    fn a_recovery_that_helped_does_not_delay_the_next_one() -> Result<()> {
        let now = Instant::now();
        let mut monitor = DeviceMonitor::new(D3D11Session::new(true)?);
        monitor.recover(DirectXDevices::new, |_| {}, || now)?;
        request_devices(&monitor.session);
        assert!(monitor.needs_new_devices(now));
        Ok(())
    }

    /// What a window does that can't use the devices.
    fn request_devices(session: &D3D11Session) {
        session.invalidate_devices.store(true, Ordering::Release);
    }
}
