//! Draw to X11 windows without the rest of the platform. Only run on a private Xvfb display.
use gpui::{DevicePixels, Scene, Size, size};
use gpui_renderer_wgpu::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};
use raw_window_handle as rwh;
use std::{num::NonZeroU32, ptr::NonNull, sync::Arc};
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{
        ColormapAlloc, ConnectionExt as _, CreateWindowAux, ImageFormat, Visualid, Window,
        WindowClass,
    },
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};

#[derive(Clone, Debug)]
struct TestWindow {
    xcb: Arc<XCBConnection>,
    id: Window,
    visual: Visualid,
}

impl TestWindow {
    fn open(depth: u8, width: u16) -> Self {
        let (xcb, screen) = XCBConnection::connect(None).unwrap();
        let screen = &xcb.setup().roots[screen];
        let (root, visuals) = (screen.root, &screen.allowed_depths);
        let visuals = visuals.iter().find(|it| it.depth == depth);
        let visual = visuals.unwrap().visuals[0].visual_id;
        let colormap = xcb.generate_id().unwrap();
        xcb.create_colormap(ColormapAlloc::NONE, colormap, root, visual)
            .unwrap();
        let id = xcb.generate_id().unwrap();
        let attributes = CreateWindowAux::new().border_pixel(0).colormap(colormap);
        let class = WindowClass::INPUT_OUTPUT;
        xcb.create_window(
            depth,
            id,
            root,
            0,
            0,
            width,
            64,
            0,
            class,
            visual,
            &attributes,
        )
        .unwrap();
        xcb.map_window(id).unwrap();
        xcb.sync().unwrap();
        let xcb = Arc::new(xcb);
        Self { xcb, id, visual }
    }

    fn first_pixel(&self) -> u32 {
        let format = ImageFormat::Z_PIXMAP;
        let image = self.xcb.get_image(format, self.id, 0, 0, 1, 1, !0);
        let pixel = image.unwrap().reply().unwrap().data;
        u32::from_ne_bytes(pixel.try_into().unwrap())
    }
}

impl rwh::HasWindowHandle for TestWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let mut handle = rwh::XcbWindowHandle::new(NonZeroU32::new(self.id).unwrap());
        handle.visual_id = NonZeroU32::new(self.visual);
        // SAFETY: The connection that `self` holds keeps the window open.
        Ok(unsafe { rwh::WindowHandle::borrow_raw(handle.into()) })
    }
}

impl rwh::HasDisplayHandle for TestWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        let xcb = as_raw_xcb_connection::AsRawXcbConnection::as_raw_xcb_connection(&*self.xcb);
        let handle = rwh::XcbDisplayHandle::new(NonNull::new(xcb.cast()), 0);
        // SAFETY: `self` holds the connection.
        Ok(unsafe { rwh::DisplayHandle::borrow_raw(handle.into()) })
    }
}

fn surface_size(width: i32) -> Size<DevicePixels> {
    size(DevicePixels(width), DevicePixels(64))
}

fn config(width: i32, transparent: bool) -> WgpuSurfaceConfig {
    WgpuSurfaceConfig {
        size: surface_size(width),
        transparent,
        preferred_present_mode: None,
    }
}

/// Returns whether one of several frames was presented.
fn draw(renderer: &mut WgpuRenderer) -> bool {
    let presented = [(); 5].map(|()| renderer.draw(&Scene::default()));
    presented.contains(&true)
}

// Size hints ask window managers for a smaller window, but not all of them follow the hints.
#[test]
#[ignore = "requires a private X server"]
fn isolated_display_draws_windows_that_are_wider_than_a_texture() {
    let window = TestWindow::open(32, u16::MAX / 2);
    let mut renderer =
        WgpuRenderer::new(GpuContext::default(), &window, config(64, true), None).unwrap();
    assert!(renderer.max_texture_size() < 32767);
    renderer.update_drawable_size(surface_size(32767));
    assert!(draw(&mut renderer));
}

// The window has an alpha channel, so a compositor shows what is behind its transparent pixels.
#[test]
#[ignore = "requires a private X server"]
fn isolated_display_shows_nothing_behind_opaque_windows() {
    let window = TestWindow::open(32, 64);
    let mut renderer =
        WgpuRenderer::new(GpuContext::default(), &window, config(64, false), None).unwrap();
    for (transparent, expected) in [(false, 0xff00_0000), (true, 0), (false, 0xff00_0000)] {
        renderer.update_transparency(transparent);
        // The app paints nothing here, as in the corners of a rounded root element.
        assert!(draw(&mut renderer));
        assert_eq!(window.first_pixel(), expected, "transparent: {transparent}");
    }
}

/// Moves the renderer of a transparent window to another one, like an app does on Android, and
/// draws.
fn draw_to_replacement(depth: u8, width: i32) -> bool {
    let context = GpuContext::default();
    let window = TestWindow::open(32, 64);
    let mut renderer = WgpuRenderer::new(context.clone(), &window, config(64, true), None).unwrap();
    assert!(draw(&mut renderer));

    let replacement = TestWindow::open(depth, 64);
    let instance = context.borrow().as_ref().unwrap().instance.clone();
    renderer
        .replace_surface(&replacement, config(width, true), &instance)
        .unwrap();
    draw(&mut renderer)
}

#[test]
#[ignore = "requires a private X server"]
fn isolated_display_draws_to_replacements_of_impossible_sizes() {
    for width in [-1, 100_000] {
        assert!(draw_to_replacement(32, width), "with a width of {width}");
    }
}
