//! Input from a real X server. Only run by linux-window-tests.sh on a private Xvfb display.
use super::*;
use gpui::{Empty, GraphicalEnvironment, WindowBounds, WindowHandle, WindowKind};
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use std::{any::Any, cell::Cell, process::Command};

/// A client without an app, so a test decides when it handles its events.
struct Display {
    event_loop: calloop::EventLoop<'static, ()>,
    client: X11Connection,
    _receivers: Box<dyn Any>,
}

struct TestWindow {
    _window: Box<dyn PlatformWindow>,
    id: xproto::Window,
    is_hovered: Rc<Cell<bool>>,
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
            _receivers: Box::new((main, power)),
        }
    }

    /// Shows a window at the top left of the screen.
    fn open_window(&mut self, id: u64) -> TestWindow {
        let params = WindowParams {
            window_bounds: WindowBounds::Windowed(Bounds::new(
                Point::default(),
                gpui::size(px(100.), px(100.)),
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
        let mut window = self.client.open_window(handle.into(), params).unwrap();
        let RawWindowHandle::Xcb(raw) = window.window_handle().unwrap().as_raw() else {
            panic!("expected an XCB window");
        };
        let id = raw.window.get();
        let is_hovered = Rc::new(Cell::new(false));
        window.on_hover_status_change(Box::new({
            let is_hovered = is_hovered.clone();
            move |value| is_hovered.set(value)
        }));
        window.map_window().unwrap();
        self.wait_until("the window is visible", || window.visibility().is_visible());
        TestWindow {
            _window: window,
            id,
            is_hovered,
        }
    }

    /// Handles events until `done`, for five seconds at most.
    fn wait_until(&mut self, what: &str, done: impl Fn() -> bool) {
        let xcb_connection = self.client.0.0.borrow().xcb_connection.clone();
        for _ in 0..500 {
            // Events that were read along with a reply don't wake the event loop.
            self.client.process_x11_events(&xcb_connection).unwrap();
            if done() {
                return;
            }
            self.event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut ())
                .unwrap();
        }
        panic!("timed out waiting until {what}");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test has nothing else to do while xdotool runs"
)]
fn xdotool(args: &[&str]) {
    let status = Command::new("xdotool").args(args).status().unwrap();
    assert!(status.success());
}

// Reading the compose table would delay the first window, so it waits for a key that can use it.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_first_key_can_be_a_dead_key() {
    let mut display = Display::connect();
    let window = display.open_window(1);
    let state = display.client.0.0.clone();
    assert!(state.borrow().compose_state.is_none());

    xdotool(&["windowfocus", &window.id.to_string(), "key", "dead_acute"]);
    display.wait_until("the accent is pending", || {
        state.borrow().pre_edit_text.as_deref() == Some("´")
    });
    xdotool(&["key", "e"]);
    display.wait_until("the accent is used", || {
        state.borrow().pre_edit_text.is_none()
    });
    let state = state.borrow();
    let compose = state.compose_state.as_ref().expect("compose state");
    assert_eq!(compose.utf8().as_deref(), Some("é"));
}

// `hide_cursor_until_mouse_moves` hides the cursor while the user types.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_keeps_the_cursor_hidden_while_scrolling() {
    let mut display = Display::connect();
    let window = display.open_window(1);
    xdotool(&["mousemove", "50", "50"]);
    display.wait_until("the pointer enters", || window.is_hovered.get());
    display.client.hide_cursor_until_mouse_moves();
    assert!(!display.client.is_cursor_visible());

    // The first two axes are those of the pointer. A wheel or a touchpad has more, which xdotool
    // can't move.
    for (axis, is_visible) in [(3, false), (0, true)] {
        let motion = xinput::MotionEvent {
            event: window.id,
            button_mask: vec![0],
            valuator_mask: vec![1 << axis],
            axisvalues: vec![xinput::Fp3232::default()],
            ..Default::default()
        };
        display.client.handle_event(Event::XinputMotion(motion));
        let state = display.client.is_cursor_visible();
        assert_eq!(state, is_visible, "axis {axis}");
    }
}
