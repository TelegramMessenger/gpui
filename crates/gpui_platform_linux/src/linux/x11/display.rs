use anyhow::Context as _;
use uuid::Uuid;
use x11rb::{
    connection::Connection as _, protocol::xproto::ConnectionExt as _, xcb_ffi::XCBConnection,
};

use super::get_reply;
use gpui::{Bounds, DisplayId, Pixels, PlatformDisplay, Size, px};

#[derive(Debug)]
pub(crate) struct X11Display {
    x_screen_index: usize,
    bounds: Bounds<Pixels>,
}

impl X11Display {
    pub(crate) fn new(
        xcb: &XCBConnection,
        scale_factor: f32,
        x_screen_index: usize,
    ) -> anyhow::Result<Self> {
        let screen = xcb
            .setup()
            .roots
            .get(x_screen_index)
            .with_context(|| format!("No screen found with index {x_screen_index}"))?;
        // The setup keeps the size that the screen had when the connection was made.
        let root = get_reply(
            || "Failed to get the size of the X screen",
            xcb.get_geometry(screen.root),
        )?;
        Ok(Self {
            x_screen_index,
            bounds: Bounds {
                origin: Default::default(),
                size: Size {
                    width: px(root.width as f32 / scale_factor),
                    height: px(root.height as f32 / scale_factor),
                },
            },
        })
    }
}

impl PlatformDisplay for X11Display {
    // An X screen spans every monitor, so it has no single refresh rate.
    fn refresh_interval(&self) -> Option<std::time::Duration> {
        None
    }

    fn id(&self) -> DisplayId {
        DisplayId::new(self.x_screen_index as u64)
    }

    fn uuid(&self) -> anyhow::Result<Uuid> {
        Ok(Uuid::from_u64_pair(
            u64::from_be_bytes(*b"gpui-x11"),
            self.x_screen_index as u64,
        ))
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }
}

#[test]
#[ignore = "requires an X11 server with two screens"]
fn x_screen_uuids_are_stable_and_distinct() -> anyhow::Result<()> {
    let (xcb, _) = XCBConnection::connect(None)?;
    let first = X11Display::new(&xcb, 1.0, 0)?.uuid()?;
    let second = X11Display::new(&xcb, 1.0, 1)?.uuid()?;
    assert_ne!(first, second);
    assert_eq!(second, X11Display::new(&xcb, 2.0, 1)?.uuid()?);
    Ok(())
}
