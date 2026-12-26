#[cfg(any(feature = "wayland", feature = "x11"))]
mod a11y;
#[cfg(any(feature = "wayland", feature = "x11"))]
mod copied_files;
mod dispatcher;
mod display_connection;
#[cfg(any(feature = "wayland", feature = "x11"))]
mod dropped_content;
#[cfg(any(feature = "wayland", feature = "x11"))]
mod finger_scroll;
mod keyboard;
mod platform;
#[cfg(all(test, any(feature = "wayland", feature = "x11")))]
mod platform_open_tests;
#[cfg(test)]
mod platform_restart_tests;
#[cfg(any(feature = "wayland", feature = "x11"))]
mod power;
mod recent_documents;
#[cfg(any(feature = "x11", feature = "wayland"))]
mod renderer;
#[cfg(any(feature = "x11", feature = "wayland"))]
mod shared_memory;
mod system_notifications;
#[cfg(feature = "text-system")]
mod text_system;
mod url_scheme;
#[cfg(feature = "wayland")]
mod wayland;
#[cfg(any(feature = "wayland", feature = "x11"))]
mod window;
#[cfg(all(test, feature = "x11"))]
mod window_bounds_tests;
#[cfg(feature = "x11")]
mod x11;

#[cfg(any(feature = "wayland", feature = "x11"))]
mod xdg_desktop_portal;

#[cfg(any(feature = "wayland", feature = "x11"))]
pub(crate) use a11y::LinuxA11yAdapter;
pub(crate) use dispatcher::*;
pub(crate) use display_connection::{Backend, DisplayConnection, fallback_backend, select_backend};
pub(crate) use keyboard::*;
pub(crate) use platform::*;
#[cfg(any(feature = "x11", feature = "wayland"))]
pub(crate) use renderer::*;
#[cfg(any(feature = "x11", feature = "wayland"))]
pub(crate) use shared_memory::*;
#[cfg(feature = "text-system")]
pub(crate) use text_system::*;
#[cfg(feature = "wayland")]
pub(crate) use wayland::*;
#[cfg(feature = "x11")]
pub(crate) use x11::*;

#[cfg(any(feature = "wayland", feature = "x11"))]
mod gpu_recovery;

use std::rc::Rc;

use gpui::WindowingModes;

/// The scales that a window takes from the desktop or the compositor.
#[cfg(any(feature = "wayland", feature = "x11"))]
const SCALE_RANGE: std::ops::RangeInclusive<f32> = 0.25..=16.0;

/// The largest width or height of a window. The X server takes 16 bits of it.
#[cfg(any(feature = "wayland", feature = "x11"))]
const MAX_EXTENT: i32 = u16::MAX as i32;

/// The scale that a desktop or compositor says, if a window can use it.
#[cfg(any(feature = "wayland", feature = "x11"))]
pub(crate) fn usable_scale(scale: f32) -> Option<f32> {
    SCALE_RANGE.contains(&scale).then_some(scale)
}

/// The whole scale of a wl_output, which is at least 1.
#[cfg(feature = "wayland")]
pub(crate) fn usable_whole_scale(scale: i32) -> Option<i32> {
    usable_scale(scale as f32).filter(|scale| *scale >= 1.0)?;
    Some(scale)
}

/// A width or height that a window can have.
#[cfg(feature = "wayland")]
pub(crate) fn usable_extent(length: i32) -> Option<i32> {
    (1..=MAX_EXTENT).contains(&length).then_some(length)
}

/// Returns the default platform implementation for the current OS.
///
/// A windowed platform connects to the display server the process environment names, or starts
/// headless when it names none, and can switch between those modes later. A headless platform
/// stays headless.
pub fn current_platform(headless: bool) -> Rc<dyn gpui::Platform> {
    if headless || std::env::var_os("GPUI_HEADLESS").is_some() {
        linux_platform(WindowingModes::HEADLESS)
    } else {
        linux_platform(WindowingModes::all())
    }
}

/// Returns a platform for `gpui::VisualTestAppContext`, already connected to a display server.
///
/// # Panics
///
/// Panics if the process environment names no supported display server or it can't be reached.
#[cfg(feature = "test-support")]
pub fn visual_test_platform() -> Rc<dyn gpui::Platform> {
    Rc::new(LinuxPlatform::connected_for_visual_test())
}

/// Returns a platform that may switch among `allowed_modes`.
///
/// It starts windowed in the process's own environment, or headless if that names no allowed
/// display server. Set another initial mode with [`gpui::Application::with_windowing`].
pub fn linux_platform(allowed_modes: WindowingModes) -> Rc<dyn gpui::Platform> {
    Rc::new(LinuxPlatform::new(allowed_modes))
}
