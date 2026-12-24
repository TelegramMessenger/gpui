//! What a window manager sees of X11 windows. The tests play the window manager, so they only run on
//! a private Xvfb display without one.
use async_process::Command;
use futures::{
    StreamExt as _,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use gpui::{
    App, AppContext as _, Application, AsyncApp, Bounds, Context, Decorations,
    InteractiveElement as _, IntoElement, MouseButton, Render, Styled as _, Tiling, Window,
    WindowBounds, WindowDecorations, WindowHandle, WindowKind, WindowOptions, div, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    sync::{Mutex, PoisonError, mpsc},
    time::Duration,
};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
            PropMode, Window as XWindow, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// What happens in the window.
#[derive(Debug, PartialEq)]
enum Seen {
    Frame(Decorations),
    Press,
    Release,
}

struct Probe(UnboundedSender<Seen>);

impl Render for Probe {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (press, release) = (self.0.clone(), self.0.clone());
        // The window can draw once more after its test has ended.
        let _ = self
            .0
            .unbounded_send(Seen::Frame(window.window_decorations()));
        div()
            .size_full()
            .on_mouse_down(MouseButton::Left, move |_, _, _| {
                press.unbounded_send(Seen::Press).unwrap();
            })
            .on_mouse_up(MouseButton::Left, move |_, _, _| {
                release.unbounded_send(Seen::Release).unwrap();
            })
    }
}

async fn wait_for(expected: Seen, seen: &mut UnboundedReceiver<Seen>) {
    while seen.next().await.expect("the window is open") != expected {}
}

fn x_window(window: &Window) -> XWindow {
    match HasWindowHandle::window_handle(window).unwrap().as_raw() {
        RawWindowHandle::Xcb(handle) => handle.window.get(),
        handle => panic!("not an X11 window: {handle:?}"),
    }
}

struct WindowManager(RustConnection);

impl WindowManager {
    fn connect() -> Self {
        // They press buttons and change the root window.
        assert_eq!(
            std::env::var("GPUI_TEST_ISOLATED_DISPLAY").unwrap(),
            std::env::var("DISPLAY").unwrap()
        );
        Self(RustConnection::connect(None).expect("an X11 display").0)
    }

    /// Lets windows draw their own decorations if the app starts after this.
    fn support_client_decorations(&self) {
        let root = self.root();
        // The server frees the selections when this window goes away with the connection.
        let owner = self.0.generate_id().unwrap();
        let class = WindowClass::INPUT_ONLY;
        self.0
            .create_window(
                0,
                owner,
                root,
                0,
                0,
                1,
                1,
                0,
                class,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        // An older name of the selection has the root window instead of the screen.
        for selection in ["_NET_WM_CM_S0".to_owned(), format!("_NET_WM_CM_S{root}")] {
            self.0
                .set_selection_owner(owner, self.atom(&selection), x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
        }
        self.set_atoms(root, "_NET_SUPPORTED", &["_GTK_FRAME_EXTENTS"]);
    }

    fn root(&self) -> XWindow {
        self.0.setup().roots[0].root
    }

    fn atom(&self, name: &str) -> u32 {
        let cookie = self.0.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    fn set_atoms(&self, window: XWindow, property: &str, atoms: &[&str]) {
        let property = self.atom(property);
        let atoms = atoms.iter().map(|name| self.atom(name));
        let atoms = atoms.collect::<Vec<_>>();
        self.0
            .change_property32(PropMode::REPLACE, window, property, AtomEnum::ATOM, &atoms)
            .unwrap()
            .check()
            .unwrap();
    }

    /// Receives the requests of the windows from now on.
    fn listen(&self) {
        let events = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        self.0
            .change_window_attributes(self.root(), &events)
            .unwrap()
            .check()
            .unwrap();
    }

    /// The number of requests of this kind that the server has received.
    fn requests(&self, kind: &str) -> usize {
        // The reply with the atom comes after the events before it.
        let kind = self.atom(kind);
        std::iter::from_fn(|| self.0.poll_for_event().unwrap())
            .filter(|event| matches!(event, Event::ClientMessage(event) if event.type_ == kind))
            .count()
    }
}

impl Drop for WindowManager {
    fn drop(&mut self) {
        // The next test starts on the same display.
        let supported = self.atom("_NET_SUPPORTED");
        self.0.delete_property(self.root(), supported).unwrap();
        self.0.flush().unwrap();
    }
}

/// The tests share the pointer and the root window of one display.
static DISPLAY: Mutex<()> = Mutex::new(());

/// Runs `test` in an app with one window that has been drawn.
fn run(
    manager: WindowManager,
    test: impl AsyncFnOnce(
        WindowManager,
        WindowHandle<Probe>,
        &mut UnboundedReceiver<Seen>,
        &mut AsyncApp,
    ) + 'static,
) {
    // The test ends the wait by dropping the sender, also when it fails.
    let (_running, finished) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        if finished.recv_timeout(Duration::from_secs(30)) == Err(mpsc::RecvTimeoutError::Timeout) {
            eprintln!("waiting for the X server: timed out");
            std::process::exit(1);
        }
    });

    let platform = crate::current_platform(false);
    Application::with_platform(platform).run(move |cx: &mut App| {
        cx.spawn(async move |cx| {
            let bounds = Bounds::new(Default::default(), size(px(400.), px(300.)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_decorations: Some(WindowDecorations::Client),
                ..Default::default()
            };
            let (send, mut seen) = unbounded();
            let window = cx
                .open_window(options, |_, cx| cx.new(|_| Probe(send)))
                .await
                .unwrap();
            seen.next().await.expect("the window is open");
            test(manager, window, &mut seen, cx).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_drags_windows_only_while_a_button_is_pressed() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    async fn pointer(arguments: &[&str]) {
        let status = Command::new("xdotool").args(arguments).status().await;
        assert!(status.unwrap().success());
    }

    run(
        WindowManager::connect(),
        async |manager, window, seen, cx| {
            manager.listen();
            let drag = |cx: &mut AsyncApp| {
                window
                    .update(cx, |_, window, _| window.start_window_move())
                    .unwrap();
                manager.requests("_NET_WM_MOVERESIZE")
            };

            pointer(&["mousemove", "50", "50", "mousedown", "1"]).await;
            wait_for(Seen::Press, seen).await;
            assert_eq!(drag(cx), 1);
            pointer(&["mouseup", "1"]).await;
            wait_for(Seen::Release, seen).await;
            assert_eq!(drag(cx), 0);
        },
    );
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_draws_windows_again_when_only_two_edges_are_tiled() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    let manager = WindowManager::connect();
    manager.support_client_decorations();
    run(manager, async |manager, window, seen, cx| {
        let window = window.update(cx, |_, window, _| x_window(window)).unwrap();
        for (state, tiling) in [
            (
                "_NET_WM_STATE_MAXIMIZED_VERT",
                Tiling {
                    top: true,
                    bottom: true,
                    ..Default::default()
                },
            ),
            (
                "_NET_WM_STATE_MAXIMIZED_HORZ",
                Tiling {
                    left: true,
                    right: true,
                    ..Default::default()
                },
            ),
        ] {
            manager.set_atoms(window, "_NET_WM_STATE", &[state]);
            wait_for(Seen::Frame(Decorations::Client { tiling }), seen).await;
        }
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_leaves_the_shadow_out_of_restore_bounds() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    let manager = WindowManager::connect();
    manager.support_client_decorations();
    run(manager, async |manager, window, seen, cx| {
        let (id, outer) = window
            .update(cx, |_, window, _| {
                window.set_client_inset(px(10.));
                (x_window(window), window.bounds())
            })
            .unwrap();
        let inner = outer.inset(px(10.));

        for (states, bounds) in [
            (
                &[
                    "_NET_WM_STATE_MAXIMIZED_VERT",
                    "_NET_WM_STATE_MAXIMIZED_HORZ",
                ][..],
                WindowBounds::Maximized as fn(_) -> _,
            ),
            (&["_NET_WM_STATE_FULLSCREEN"], WindowBounds::Fullscreen),
        ] {
            manager.set_atoms(id, "_NET_WM_STATE", states);
            let tiling = Tiling::tiled();
            wait_for(Seen::Frame(Decorations::Client { tiling }), seen).await;
            window
                .update(cx, |_, window, _| {
                    assert_eq!(window.inner_window_bounds(), bounds(inner));
                    // The app draws no shadow while the window manager decorates the window.
                    window.request_decorations(WindowDecorations::Server);
                    assert_eq!(window.inner_window_bounds(), bounds(outer));
                    window.request_decorations(WindowDecorations::Client);
                })
                .unwrap();

            manager.set_atoms(id, "_NET_WM_STATE", &[]);
            let tiling = Tiling::default();
            wait_for(Seen::Frame(Decorations::Client { tiling }), seen).await;
        }
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_rings_the_bell_at_once() {
    use x11rb::protocol::xkb::{self, ConnectionExt as _};

    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(WindowManager::connect(), async |desktop, window, _, cx| {
        let desktop = &desktop.0;
        desktop.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        desktop
            .xkb_select_events(
                xkb::ID::USE_CORE_KBD.into(),
                xkb::EventType::from(0u16),
                xkb::EventType::BELL_NOTIFY,
                xkb::MapPart::from(0u16),
                xkb::MapPart::from(0u16),
                &xkb::SelectEventsAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        window
            .update(cx, |_, window, _| {
                window.play_system_bell();
                // The app can't send anything else while it waits here.
                while !matches!(desktop.wait_for_event().unwrap(), Event::XkbBellNotify(_)) {}
            })
            .unwrap();
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_gives_an_activated_popup_the_keyboard() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(WindowManager::connect(), async |manager, _, _, cx| {
        let options = WindowOptions {
            kind: WindowKind::PopUp,
            ..Default::default()
        };
        let (send, mut seen) = unbounded();
        let popup = cx
            .open_window(options, |_, cx| cx.new(|_| Probe(send)))
            .await
            .unwrap();
        seen.next().await.expect("the pop-up is open");
        let popup = popup
            .update(cx, |_, window, _| {
                window.activate_window();
                x_window(window)
            })
            .unwrap();
        let focus = manager.0.get_input_focus().unwrap().reply().unwrap().focus;
        assert_eq!(focus, popup);
    });
}
