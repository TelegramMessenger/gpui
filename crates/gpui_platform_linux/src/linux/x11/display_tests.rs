//! Only run by linux-window-tests.sh on a private Xvfb display.
use super::X11Connection;
use crate::linux::{LinuxCommon, renderer::RendererKind};
use gpui::{
    Bounds, Empty, GraphicalEnvironment, PlatformWindow, Point, WindowBounds, WindowHandle,
    WindowKind, WindowParams, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    any::Any,
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
use x11rb::{
    connection::Connection as _,
    protocol::{
        sync::ConnectionExt as _,
        xproto::{
            Atom, AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask,
            Window,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// A client without an app, so a test decides when it draws and when it handles its events.
struct Display {
    event_loop: calloop::EventLoop<'static, ()>,
    client: X11Connection,
    /// A second connection, which acts as the window manager.
    manager: Rc<RustConnection>,
    _receivers: Box<dyn Any>,
}

impl Display {
    fn connect() -> Self {
        assert_eq!(
            std::env::var("GPUI_TEST_ISOLATED_DISPLAY").unwrap(),
            std::env::var("DISPLAY").unwrap()
        );
        let event_loop = calloop::EventLoop::try_new().unwrap();
        let (common, main, power) = LinuxCommon::new(event_loop.get_signal());
        let client = X11Connection::attach(
            event_loop.handle(),
            Rc::new(RefCell::new(common)),
            &GraphicalEnvironment::detect(),
        )
        .unwrap();
        Self {
            event_loop,
            client,
            manager: Rc::new(x11rb::connect(None).unwrap().0),
            _receivers: Box::new((main, power)),
        }
    }

    fn require(&self, kind: RendererKind) {
        let mut state = self.client.0.borrow_mut();
        state.renderer_context.require(kind);
    }

    fn open_window(&self, id: u64) -> (Box<dyn PlatformWindow>, Window) {
        let params = WindowParams {
            window_bounds: WindowBounds::Windowed(Bounds::new(
                Point::default(),
                size(px(100.), px(100.)),
            )),
            titlebar: None,
            kind: WindowKind::Normal,
            is_movable: true,
            app_owns_titlebar_drag: false,
            is_resizable: true,
            is_minimizable: true,
            focus: false,
            show: true,
            icon: None,
            display_id: None,
            app_id: None,
            window_min_size: None,
        };
        let handle = WindowHandle::<Empty>::new(id.into());
        let window = self.client.open_window(handle.into(), params).unwrap();
        let RawWindowHandle::Xcb(raw) = window.window_handle().unwrap().as_raw() else {
            panic!("expected an XCB window");
        };
        (window, raw.window.get())
    }

    fn atom(&self, name: &str) -> Atom {
        let cookie = self.manager.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    fn message(&self, window: Window, protocol: &str, data: [u32; 3]) -> ClientMessageEvent {
        let [first, second, third] = data;
        let data = [self.atom(protocol), first, second, third, 0];
        ClientMessageEvent::new(32, window, self.atom("WM_PROTOCOLS"), data)
    }

    fn send(&self, message: ClientMessageEvent) {
        self.manager
            .send_event(false, message.window, EventMask::NO_EVENT, message)
            .unwrap();
    }

    /// Handles events until `done`, for five seconds at most.
    fn wait_until(&mut self, done: impl Fn() -> bool) {
        self.manager.sync().unwrap();
        for _ in 0..500 {
            if done() {
                break;
            }
            self.event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut ())
                .unwrap();
        }
    }
}

// The GPU driver waits for the end of a frame in a thread of its own. This thread must not take the
// window's events, since a hidden window has no refresh loop that would find them later.
#[test]
#[ignore = "requires a private display"]
fn isolated_display_keeps_events_during_frames() {
    let mut display = Display::connect();
    let (window, id) = display.open_window(1);
    let closes = Rc::new(Cell::new(0));
    window.on_should_close(Box::new({
        let closes = closes.clone();
        move || {
            closes.set(closes.get() + 1);
            false
        }
    }));
    let close = display.message(id, "WM_DELETE_WINDOW", [0; 3]);
    for frame in 1..=500 {
        window.draw(&gpui::Scene::default());
        display.send(close);
        display.wait_until(|| closes.get() == frame);
        assert_eq!(closes.get(), frame, "no event after frame {frame}");
    }

    // A closed window leaves an event on the renderer's connection. They must not add up.
    for id in 2..7 {
        let (closed, _) = display.open_window(id);
        closed.draw(&gpui::Scene::default());
    }
    let renderer = display.client.0.borrow().renderer_connection.clone();
    renderer.sync().unwrap();
    let left = std::iter::from_fn(|| renderer.poll_for_event().unwrap()).count();
    assert!(left <= 1, "{left} events of closed windows are left");
}

// While a window is resized, a window manager with a compositor shows each new size once the window
// answers. The window's content must have that size by then.
#[test]
#[ignore = "requires a private display"]
fn isolated_display_answers_resize_requests_after_the_frame() {
    let mut display = Display::connect();
    let (mut window, id) = display.open_window(1);
    window.map_window().unwrap();
    let counter = {
        let name = display.atom("_NET_WM_SYNC_REQUEST_COUNTER");
        let kind = AtomEnum::CARDINAL;
        let cookie = display.manager.get_property(false, id, name, kind, 0, 1);
        let property = cookie.unwrap().reply().unwrap();
        property.value32().unwrap().next().unwrap()
    };
    let manager = display.manager.clone();
    let answer = move || {
        let cookie = manager.sync_query_counter(counter).unwrap();
        cookie.reply().unwrap().counter_value.lo
    };
    let configure = |display: &Display, number, change: &ConfigureWindowAux| {
        display.send(display.message(id, "_NET_WM_SYNC_REQUEST", [0, number, 0]));
        display.manager.configure_window(id, change).unwrap();
    };

    let resized = Rc::new(Cell::new(false));
    let (at_frame, at_move) = (Rc::new(Cell::new(None)), Rc::new(Cell::new(None)));
    window.on_resize(Box::new({
        let resized = resized.clone();
        move |_, _| resized.set(true)
    }));
    window.on_request_frame(Box::new({
        let (resized, at_frame, answer) = (resized.clone(), at_frame.clone(), answer.clone());
        move |_| {
            if resized.take() {
                at_frame.set(Some(answer()));
            }
        }
    }));
    window.on_moved(Box::new({
        let (at_move, answer) = (at_move.clone(), answer.clone());
        move || at_move.set(Some(answer()))
    }));

    display.wait_until(|| window.visibility().is_visible());
    configure(&display, 1, &ConfigureWindowAux::new().width(120));
    display.wait_until(|| at_frame.get().is_some());
    assert_eq!(at_frame.take(), Some(0), "answered before the frame");
    assert_eq!(answer(), 1, "no answer after the frame");

    configure(&display, 2, &ConfigureWindowAux::new().x(20));
    display.wait_until(|| at_move.get().is_some());
    assert_eq!(at_move.take(), Some(2), "a move waits for a frame");

    // Neither a window that hides before its frame nor a hidden one draws the new size.
    configure(&display, 3, &ConfigureWindowAux::new().width(140));
    display.manager.unmap_window(id).unwrap();
    display.wait_until(|| resized.get());
    assert_eq!(answer(), 3, "a window that was hidden doesn't answer");
    resized.set(false);
    configure(&display, 4, &ConfigureWindowAux::new().width(160));
    display.wait_until(|| resized.get());
    assert_eq!(answer(), 4, "a hidden window doesn't answer");
    assert_eq!(at_frame.get(), None);
}

// Drivers take much longer to make a swapchain than to draw a frame, and each new size of the window
// that they draw into needs one.
#[test]
#[ignore = "requires a private display"]
fn isolated_display_keeps_the_surface_while_an_edge_is_dragged() {
    let mut display = Display::connect();
    display.require(RendererKind::Wgpu);
    let (mut window, id) = display.open_window(1);
    let is_software = window.gpu_specs().unwrap().is_software_emulated;
    window.map_window().unwrap();
    let resized = Rc::new(Cell::new(false));
    window.on_resize(Box::new({
        let resized = resized.clone();
        move |_, _| resized.set(true)
    }));
    display.wait_until(|| window.visibility().is_visible());

    let manager = display.manager.clone();
    let surface = move || {
        let children = manager.query_tree(id).unwrap().reply().unwrap().children;
        let [child] = children[..] else {
            panic!("expected one window for the surface: {children:?}");
        };
        let geometry = manager.get_geometry(child).unwrap().reply().unwrap();
        (geometry.width, geometry.height)
    };
    assert_eq!(surface(), (100, 100));

    let resize = |display: &mut Display, width| {
        let size = ConfigureWindowAux::new().width(width);
        display.manager.configure_window(id, &size).unwrap();
        display.wait_until(|| resized.get());
        assert!(resized.take(), "no resize to {width}");
        window.draw(&gpui::Scene::default());
        surface()
    };
    // A window that gets one new size, for example a maximized one, has a surface of that size.
    assert_eq!(resize(&mut display, 120), (120, 100));
    for width in (121..=200).chain((90..200).rev()) {
        // A software adapter copies the frame it kept, which is as large as its surface.
        let kept = if is_software { width as u16 } else { 256 };
        assert_eq!(resize(&mut display, width), (kept, 100));
    }

    let surface_size = Cell::new((0, 0));
    display.wait_until(|| {
        window.draw(&gpui::Scene::default());
        surface_size.set(surface());
        surface_size.get() == (90, 100)
    });
    assert_eq!(surface_size.get(), (90, 100), "too large after the drag");
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_needs_no_other_window_to_draw_on_the_processor() {
    let display = Display::connect();
    display.require(RendererKind::Cpu);
    let (_window, id) = display.open_window(1);
    let tree = display.manager.query_tree(id).unwrap().reply().unwrap();
    assert!(tree.children.is_empty(), "{:?}", tree.children);
}
