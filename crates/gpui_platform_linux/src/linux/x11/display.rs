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

use super::{XcbAtoms, get_reply, monitor_showing};
use gpui::{Bounds, DisplayId, Pixels, PlatformDisplay, point, px, size};
use gpui_util::ResultExt as _;
use x11rb::protocol::xproto;

/// A monitor, or a whole X screen when the server lists no monitors for it.
#[derive(Debug)]
pub(crate) struct X11Display {
    xcb: Rc<XCBConnection>,
    x_screen_index: usize,
    /// `NONE` for a whole screen.
    monitor_name: Atom,
    /// The area in device pixels of the root window.
    root_bounds: Bounds<i32>,
    /// What panels leave free on the screen, if the window manager tells.
    work_area: Option<Bounds<Pixels>>,
    scale_factor: f32,
}

impl X11Display {
    /// The displays of an X screen, of which there is at least one. The primary one is first.
    pub(crate) fn on_screen(
        xcb: &Rc<XCBConnection>,
        atoms: &XcbAtoms,
        scale_factor: f32,
        x_screen_index: usize,
    ) -> anyhow::Result<Vec<Self>> {
        let root = xcb
            .setup()
            .roots
            .get(x_screen_index)
            .with_context(|| format!("No screen found with index {x_screen_index}"))?
            .root;
        let work_area = work_area(xcb, atoms, root, scale_factor);
        let display = |monitor_name, root_bounds| Self {
            xcb: xcb.clone(),
            x_screen_index,
            monitor_name,
            root_bounds,
            work_area,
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
        atoms: &XcbAtoms,
        scale_factor: f32,
        x_screen_index: usize,
    ) -> anyhow::Result<Self> {
        let displays = Self::on_screen(xcb, atoms, scale_factor, x_screen_index)?;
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

    fn visible_bounds(&self) -> Bounds<Pixels> {
        visible_part(self.bounds(), self.work_area)
    }
}

/// Monitors on different X screens can have the same name.
fn monitor_uuid(mut name: Vec<u8>, x_screen_index: usize) -> Uuid {
    if x_screen_index > 0 {
        name.extend(x_screen_index.to_be_bytes());
    }
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, &name)
}

/// What panels leave free of a monitor.
fn visible_part(monitor: Bounds<Pixels>, work_area: Option<Bounds<Pixels>>) -> Bounds<Pixels> {
    work_area
        .map(|area| area.intersect(&monitor))
        .filter(|area| !area.is_empty())
        .unwrap_or(monitor)
}

/// The work area that the window manager reports for the current desktop.
fn work_area(
    xcb: &XCBConnection,
    atoms: &XcbAtoms,
    root: xproto::Window,
    scale_factor: f32,
) -> Option<Bounds<Pixels>> {
    let read = |property, offset, length| {
        let reply = get_reply(
            || "Failed to get the work area",
            xproto::get_property(
                xcb,
                false,
                root,
                property,
                xproto::AtomEnum::CARDINAL,
                offset,
                length,
            ),
        )
        .log_err()?;
        Some(reply.value32()?.collect::<Vec<_>>())
    };
    let desktop = read(atoms._NET_CURRENT_DESKTOP, 0, 1)?;
    // There is an area of four numbers for each desktop.
    let offset = desktop.first().copied()?.checked_mul(4)?;
    let area = read(atoms._NET_WORKAREA, offset, 4)?;
    let &[x, y, width, height] = area.as_slice() else {
        return None;
    };
    let logical = |value| px(value as f32 / scale_factor);
    Some(Bounds {
        origin: point(logical(x), logical(y)),
        size: size(logical(width), logical(height)),
    })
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

    #[test]
    fn the_work_area_stays_on_the_screen() {
        let bounds =
            |x, y, width, height| Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
        let screen = bounds(0., 0., 1920., 1080.);
        let visible = |work_area| visible_part(screen, work_area);
        let below_a_panel = bounds(0., 32., 1920., 1048.);

        assert_eq!(visible(None), screen);
        assert_eq!(visible(Some(below_a_panel)), below_a_panel);
        // A window manager that quit may have left its property on a screen of another size.
        assert_eq!(visible(Some(bounds(0., 32., 2560., 1408.))), below_a_panel);
        assert_eq!(visible(Some(bounds(2000., 0., 100., 100.))), screen);
        assert_eq!(visible(Some(bounds(0., 0., 0., 0.))), screen);
    }
}
