//! Draw to X11 windows without the rest of the platform. Only run on a private Xvfb display.
use gpui::{DevicePixels, Scene, Size, size};
use gpui_renderer_wgpu::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};
use raw_window_handle as rwh;
use std::{
    io,
    num::NonZeroU32,
    ptr::NonNull,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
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

    /// Vulkan presents on a thread of its own, so the pixel can arrive after `draw` returns.
    #[track_caller]
    fn assert_first_pixel(&self, expected: u32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && self.first_pixel() != expected {
            std::thread::yield_now();
        }
        assert_eq!(self.first_pixel(), expected);
    }
}

impl rwh::HasWindowHandle for TestWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let mut handle = rwh::XcbWindowHandle::new(
            NonZeroU32::new(self.id).ok_or(rwh::HandleError::Unavailable)?,
        );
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
    let presented = [(); 5].map(|()| renderer.draw(&Scene::default()).is_presented());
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
        window.assert_first_pixel(expected);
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

#[test]
#[ignore = "requires a private X server"]
fn isolated_display_moves_a_window_from_a_lost_gpu_to_a_new_one() {
    let context = GpuContext::default();
    let window = TestWindow::open(32, 64);
    let mut renderer = WgpuRenderer::new(context.clone(), &window, config(64, true), None).unwrap();
    assert!(draw(&mut renderer));
    let atlas = renderer.sprite_atlas().clone();

    let errors = context.borrow().as_ref().unwrap().errors().clone();
    errors.simulate_device_loss();
    assert!(renderer.device_lost());
    // The GPU gets time to come back, but the event loop doesn't wait for it.
    let error = renderer.recover(&window).unwrap_err();
    let error = error.downcast::<io::Error>().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(!draw(&mut renderer));
    renderer.update_drawable_size(surface_size(48));
    renderer.update_transparency(false);

    // Another window was the first to find a GPU.
    let recovered = GpuContext::default();
    let other = TestWindow::open(32, 64);
    WgpuRenderer::new(recovered.clone(), &other, config(64, true), None).unwrap();
    context.replace(recovered.take());
    renderer.recover(&window).unwrap();
    assert!(!renderer.device_lost());
    assert_eq!(renderer.viewport_size(), surface_size(48));
    assert!(Rc::ptr_eq(renderer.sprite_atlas(), &atlas));
    assert!(draw(&mut renderer));
    window.assert_first_pixel(0xff00_0000);
}

// On a machine without a GPU, only a software renderer can take over.
#[test]
#[ignore = "requires a private X server"]
fn isolated_display_draws_again_if_no_gpu_comes_back() {
    let context = GpuContext::default();
    let window = TestWindow::open(32, 64);
    let mut renderer =
        WgpuRenderer::new(context.clone(), &window, config(64, false), None).unwrap();
    assert!(draw(&mut renderer));
    let atlas = renderer.sprite_atlas().clone();
    let errors = context.borrow().as_ref().unwrap().errors().clone();
    errors.simulate_device_loss();

    let started = Instant::now();
    while renderer.device_lost() && started.elapsed() < Duration::from_secs(30) {
        // The error says that it is too early for another attempt, or that there is no GPU.
        _ = renderer.recover(&window);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!renderer.device_lost());
    assert!(Rc::ptr_eq(renderer.sprite_atlas(), &atlas));
    assert!(draw(&mut renderer));
    window.assert_first_pixel(0xff00_0000);
}

#[test]
#[ignore = "requires a private X server"]
fn isolated_display_draws_again_after_a_lost_surface() {
    let window = TestWindow::open(32, 64);
    let mut renderer =
        WgpuRenderer::new(GpuContext::default(), &window, config(64, true), None).unwrap();
    assert!(draw(&mut renderer));

    // The driver loses the surface of a window that is gone.
    window.xcb.destroy_window(window.id).unwrap();
    window.xcb.sync().unwrap();
    let replacement = TestWindow::open(32, 64);
    let mut presented = false;
    for _ in 0..20 {
        // What a window does for each frame.
        if renderer.device_lost() {
            renderer.recover(&replacement).unwrap();
        }
        presented = renderer.draw(&Scene::default()).is_presented();
    }
    assert!(presented);
}

#[test]
#[ignore = "requires a private X server"]
fn isolated_display_draws_again_after_a_surface_was_released() {
    let context = GpuContext::default();
    let window = TestWindow::open(32, 64);
    let mut renderer = WgpuRenderer::new(context, &window, config(64, true), None).unwrap();
    assert!(draw(&mut renderer));
    let atlas = renderer.sprite_atlas().clone();
    for (width, transparent, expected) in [(48, false, 0xff00_0000), (64, true, 0)] {
        renderer.unconfigure_surface();
        assert!(!draw(&mut renderer));
        assert!(!renderer.shows(&Scene::default()));
        renderer.update_drawable_size(surface_size(width));
        renderer.update_transparency(transparent);

        let gone = TestWindow {
            id: 0,
            ..window.clone()
        };
        assert!(!renderer.restore_surface(&gone));
        assert!(!draw(&mut renderer));
        for _ in 0..2 {
            assert!(renderer.restore_surface(&window));
            assert!(draw(&mut renderer));
        }
        assert_eq!(renderer.viewport_size(), surface_size(width));
        assert!(Rc::ptr_eq(renderer.sprite_atlas(), &atlas));
        window.assert_first_pixel(expected);
    }
}

#[test]
#[ignore = "requires a private X server"]
fn isolated_display_frees_the_memory_of_a_released_surface_without_another_frame() {
    let context = GpuContext::default();
    let window = TestWindow::open(24, 2000);
    let mut renderer =
        WgpuRenderer::new(context.clone(), &window, config(2000, false), None).unwrap();
    assert!(draw(&mut renderer));
    let device = context.borrow().as_ref().unwrap().device.clone();
    let allocated = || {
        device
            .generate_allocator_report()
            .unwrap()
            .total_allocated_bytes
    };
    let shown = allocated();
    renderer.unconfigure_surface();
    // The depth texture has two bytes for each pixel.
    let expected = shown - 2 * 2000 * 64;
    let deadline = Instant::now() + Duration::from_secs(10);
    while allocated() > expected {
        assert!(
            Instant::now() < deadline,
            "{} of {shown} bytes left",
            allocated()
        );
        std::thread::yield_now();
    }
}
