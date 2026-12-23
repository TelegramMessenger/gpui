use anyhow::Context as _;
use std::rc::Rc;
use uuid::Uuid;
use x11rb::{
    connection::Connection as _,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{Atom, ConnectionExt as _},
    },
    xcb_ffi::XCBConnection,
};

use super::{get_reply, monitor_showing};
use gpui::{Bounds, DisplayId, Pixels, PlatformDisplay, point, px, size};

/// A monitor, or a whole X screen when the server lists no monitors for it.
#[derive(Debug)]
pub(crate) struct X11Display {
    xcb: Rc<XCBConnection>,
    x_screen_index: usize,
    /// `NONE` for a whole screen.
    monitor_name: Atom,
    /// The area in device pixels of the root window.
    root_bounds: Bounds<i32>,
    scale_factor: f32,
}

impl X11Display {
    /// The displays of an X screen, of which there is at least one. The primary one is first.
    pub(crate) fn on_screen(
        xcb: &Rc<XCBConnection>,
        scale_factor: f32,
        x_screen_index: usize,
    ) -> anyhow::Result<Vec<Self>> {
        let root = xcb
            .setup()
            .roots
            .get(x_screen_index)
            .with_context(|| format!("No screen found with index {x_screen_index}"))?
            .root;
        let display = |monitor_name, root_bounds| Self {
            xcb: xcb.clone(),
            x_screen_index,
            monitor_name,
            root_bounds,
            scale_factor,
        };

        // The server lists the primary monitor first. Before RandR 1.5 it can't list them.
        let monitors = get_reply(
            || "Failed to get the active monitors",
            xcb.randr_get_monitors(root, true),
        )
        .map(|reply| reply.monitors)
        .unwrap_or_default();
        if monitors.is_empty() {
            // The setup keeps the size that the screen had when the connection was made.
            let root = get_reply(
                || "Failed to get the size of the X screen",
                xcb.get_geometry(root),
            )?;
            let size = size(root.width.into(), root.height.into());
            return Ok(vec![display(x11rb::NONE, Bounds::new(point(0, 0), size))]);
        }
        let displays = monitors.iter().map(|monitor| {
            let origin = point(monitor.x.into(), monitor.y.into());
            let size = size(monitor.width.into(), monitor.height.into());
            display(monitor.name, Bounds::new(origin, size))
        });
        Ok(displays.collect())
    }

    /// The display that shows most of a window, or the primary one when the window is on none.
    pub(crate) fn showing(
        window: Bounds<i32>,
        xcb: &Rc<XCBConnection>,
        scale_factor: f32,
        x_screen_index: usize,
    ) -> anyhow::Result<Self> {
        let displays = Self::on_screen(xcb, scale_factor, x_screen_index)?;
        monitor_showing(window, displays, |display| display.root_bounds)
            .context("The X screen has no display")
    }

    /// The X screen of the display with the given ID.
    pub(crate) fn screen_index(id: DisplayId) -> usize {
        (u64::from(id) >> 32) as usize
    }
}

impl PlatformDisplay for X11Display {
    fn refresh_interval(&self) -> Option<std::time::Duration> {
        None
    }

    fn id(&self) -> DisplayId {
        DisplayId::new((self.x_screen_index as u64) << 32 | u64::from(self.monitor_name))
    }

    fn uuid(&self) -> anyhow::Result<Uuid> {
        if self.monitor_name == x11rb::NONE {
            return Ok(Uuid::nil());
        }
        let reply = get_reply(
            || "Failed to get the name of a monitor",
            self.xcb.get_atom_name(self.monitor_name),
        )?;
        Ok(monitor_uuid(reply.name, self.x_screen_index))
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.root_bounds
            .map(|value| px(value as f32 / self.scale_factor))
    }
}

/// Monitors on different X screens can have the same name.
fn monitor_uuid(mut name: Vec<u8>, x_screen_index: usize) -> Uuid {
    if x_screen_index > 0 {
        name.extend(x_screen_index.to_be_bytes());
    }
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, &name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitors_with_the_same_name_on_two_x_screens_differ() {
        let uuid = |x_screen_index| monitor_uuid(b"DP-1".to_vec(), x_screen_index);
        assert_eq!(uuid(0), Uuid::new_v5(&Uuid::NAMESPACE_DNS, b"DP-1"));
        assert_ne!(uuid(0), uuid(1));
        assert_ne!(uuid(1), uuid(2));
    }
}
