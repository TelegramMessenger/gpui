#![cfg_attr(not(target_os = "windows"), allow(dead_code, unused_imports))]
#![doc = include_str!("../README.md")]

#[cfg(target_os = "windows")]
mod clipboard;
#[cfg(target_os = "windows")]
mod destination_list;
#[cfg(target_os = "windows")]
mod dialog;
#[cfg(target_os = "windows")]
mod direct_write;
#[cfg(target_os = "windows")]
mod dispatcher;
#[cfg(target_os = "windows")]
mod display;
#[cfg(target_os = "windows")]
mod dropped_content;
#[cfg(target_os = "windows")]
mod graphics;
#[cfg(target_os = "windows")]
mod keyboard;
#[cfg(target_os = "windows")]
mod messages;
#[cfg(target_os = "windows")]
mod platform;
mod saved_bounds;
#[cfg(target_os = "windows")]
mod system_notifications;
#[cfg(target_os = "windows")]
mod system_settings;
mod touchpad_gesture;
#[cfg(target_os = "windows")]
mod util;
#[cfg(target_os = "windows")]
mod vsync;
mod vsync_cadence;
#[cfg(target_os = "windows")]
mod vsync_worker;
#[cfg(target_os = "windows")]
mod wic;
#[cfg(target_os = "windows")]
mod window;
#[cfg(target_os = "windows")]
mod wrapper;

#[cfg(target_os = "windows")]
pub use platform::WindowsPlatform;

// `cfg(test)` here doesn't build `gpui_renderer_d3d11`'s headless renderer; only its features do.
#[cfg(all(
    target_os = "windows",
    feature = "d3d11",
    feature = "headless-renderer"
))]
pub use gpui_renderer_d3d11::D3D11HeadlessRenderer;

/// Returns a new DirectWrite text system, without a [`WindowsPlatform`].
///
/// Code that needs only text shaping, such as tests and benchmarks, can use this without creating
/// a platform and its message window.
#[cfg(target_os = "windows")]
pub fn text_system() -> anyhow::Result<std::sync::Arc<dyn gpui::PlatformTextSystem>> {
    Ok(std::sync::Arc::new(
        direct_write::DirectWriteTextSystem::new()?,
    ))
}

#[cfg(all(target_os = "windows", test))]
mod regression_tests;
