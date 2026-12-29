//! What a window manager sees of X11 windows. The tests play the window manager, so they only run on
//! a private Xvfb display without one.
use async_process::Command;
use futures::{
    StreamExt as _,
    channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
};
use gpui::{
    App, AppContext as _, Application, AsyncApp, Bounds, Context, Decorations, DevicePixels, Empty,
    ExternalDragPayload, ExternalPaths, FileDragPaths, InteractiveElement as _, IntoElement,
    MouseButton, Render, StatefulInteractiveElement as _, Styled as _, Tiling, Window,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowHandle, WindowKind,
    WindowOptions, div, point, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    path::PathBuf,
    sync::{Mutex, PoisonError, mpsc},
    time::Duration,
};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _,
            CreateWindowAux, EventMask, PropMode, Window as XWindow, WindowClass,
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

async fn wait_until(cx: &mut AsyncApp, mut done: impl FnMut(&mut AsyncApp) -> bool) {
    while !done(cx) {
        cx.background_executor()
            .timer(Duration::from_millis(10))
            .await;
    }
}

fn x_window(window: &Window) -> XWindow {
    match HasWindowHandle::window_handle(window).unwrap().as_raw() {
        RawWindowHandle::Xcb(handle) => handle.window.get(),
        handle => panic!("not an X11 window: {handle:?}"),
    }
}

const MAXIMIZED: [&str; 2] = [
    "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ",
];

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

    /// Leaves the display without a compositor.
    fn stop_compositing(&self) {
        self.0
            .set_selection_owner(x11rb::NONE, self.atom("_NET_WM_CM_S0"), x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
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

    fn set_cardinal(&self, window: XWindow, property: &str, values: &[u32]) {
        let property = self.atom(property);
        self.0
            .change_property32(
                PropMode::REPLACE,
                window,
                property,
                AtomEnum::CARDINAL,
                values,
            )
            .unwrap()
            .check()
            .unwrap();
    }

    /// Gives a window other states and bounds, and waits until it has them.
    async fn change(
        &self,
        window: WindowHandle<Probe>,
        states: &[&str],
        bounds: Bounds<i32>,
        cx: &mut AsyncApp,
    ) {
        let id = window.update(cx, |_, window, _| x_window(window)).unwrap();
        self.set_atoms(id, "_NET_WM_STATE", states);
        let place = ConfigureWindowAux::new()
            .x(bounds.origin.x)
            .y(bounds.origin.y)
            .width(bounds.size.width as u32)
            .height(bounds.size.height as u32);
        self.0
            .configure_window(id, &place)
            .unwrap()
            .check()
            .unwrap();
        wait_until(cx, |cx| {
            let bounds = bounds.map(DevicePixels);
            let is_done = window.update(cx, |_, window, _| {
                window.bounds() == bounds.to_pixels(window.scale_factor())
            });
            is_done.unwrap()
        })
        .await;
    }

    fn values(&self, window: XWindow, property: &str) -> Option<Vec<u32>> {
        let property = self.atom(property);
        let reply = self
            .0
            .get_property(false, window, property, AtomEnum::ANY, 0, 64)
            .unwrap()
            .reply()
            .unwrap();
        reply.value32().map(Iterator::collect)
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

/// A window full of one file to drag, which also takes files.
struct FileShelf {
    file: PathBuf,
    dropped: UnboundedSender<(&'static str, PathBuf)>,
}

impl Render for FileShelf {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (files, values) = (self.dropped.clone(), self.dropped.clone());
        div()
            .id("file")
            .size_full()
            .on_drag(self.file.clone(), |_, _, _, cx| cx.new(|_| Empty))
            .external_drag_payload(|file: &PathBuf, _, _| {
                let files = FileDragPaths::new([(file.clone(), false)]);
                Some(ExternalDragPayload::Files(files))
            })
            .on_drop(move |file: &PathBuf, _, _| {
                values.unbounded_send(("value", file.clone())).unwrap();
            })
            .on_drop(move |paths: &ExternalPaths, _, _| {
                let file = paths.paths()[0].clone();
                files.unbounded_send(("file", file)).unwrap();
            })
    }
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_an_element_is_dragged_out_as_a_file() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    async fn pointer(arguments: &[&str]) {
        let status = Command::new("xdotool").args(arguments).status().await;
        assert!(status.unwrap().success());
    }

    run(WindowManager::connect(), async |_, _, _, cx| {
        let (dropped, mut drops) = unbounded();
        let mut shelves = Vec::new();
        for left in [500., 700.] {
            let bounds = Bounds::new(point(px(left), px(400.)), size(px(100.), px(100.)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                kind: WindowKind::PopUp,
                ..Default::default()
            };
            let (file, dropped) = (PathBuf::from("/tmp/a b.txt"), dropped.clone());
            let shelf = cx
                .open_window(options, |_, cx| cx.new(|_| FileShelf { file, dropped }))
                .await
                .unwrap();
            shelves.push(shelf);
        }
        let file = PathBuf::from("/tmp/a b.txt");
        let is_dragged = |cx: &mut AsyncApp| cx.update(|cx| cx.has_active_drag());

        // The second window gets the file, and the first one its own value, also after a detour.
        for (path, drop) in [
            (&["650", "750"][..], "file"),
            (&["650", "750", "650", "550"], "value"),
        ] {
            pointer(&["mousemove", "550", "450", "mousedown", "1"]).await;
            // The element can be drawn anew only after the last drag, and a move before that
            // starts nothing. A person keeps moving, so does the test.
            for x in ["560", "561"].into_iter().cycle() {
                pointer(&["mousemove", x, "460"]).await;
                if is_dragged(cx) {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
            }
            for x in path {
                let is_over_window = *x != "650";
                pointer(&["mousemove", x, "450"]).await;
                wait_until(cx, |cx| is_dragged(cx) == is_over_window).await;
            }
            pointer(&["mouseup", "1"]).await;
            assert_eq!(drops.next().await, Some((drop, file.clone())));
            wait_until(cx, |cx| !is_dragged(cx)).await;
        }
        assert!(drops.try_recv().is_err());
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_decorations_follow_the_compositor() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    let manager = WindowManager::connect();
    manager.support_client_decorations();
    run(manager, async |manager, window, seen, cx| {
        let (id, decorations) = window
            .update(cx, |_, window, _| {
                (x_window(window), window.window_decorations())
            })
            .unwrap();
        let client = Decorations::Client {
            tiling: Tiling::default(),
        };
        assert_eq!(decorations, client);
        // The third number tells the window manager whether to draw decorations.
        let decorated = || manager.values(id, "_MOTIF_WM_HINTS").map(|hints| hints[2]);
        assert_eq!(decorated(), Some(0));

        manager.stop_compositing();
        wait_for(Seen::Frame(Decorations::Server), seen).await;
        assert_eq!(decorated(), Some(1));

        manager.support_client_decorations();
        wait_for(Seen::Frame(client), seen).await;
        assert_eq!(decorated(), Some(0));
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_hidden_windows_keep_the_state_they_open_in() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(WindowManager::connect(), async |manager, _, _, cx| {
        let bounds = Bounds::new(Default::default(), size(px(400.), px(300.)));
        for (show, bounds, states) in [
            (true, WindowBounds::Maximized(bounds), &MAXIMIZED[..]),
            (false, WindowBounds::Maximized(bounds), &MAXIMIZED),
            (
                false,
                WindowBounds::Fullscreen(bounds),
                &["_NET_WM_STATE_FULLSCREEN"],
            ),
            (false, WindowBounds::Windowed(bounds), &[]),
        ] {
            let options = WindowOptions {
                window_bounds: Some(bounds),
                show,
                ..Default::default()
            };
            let window = cx
                .open_window(options, |_, cx| cx.new(|_| Probe(unbounded().0)))
                .await
                .unwrap();
            let id = window
                .update(cx, |_, window, _| {
                    window.activate_window();
                    x_window(window)
                })
                .unwrap();
            // The window manager reads the property when the window is mapped.
            let opened_in = manager.values(id, "_NET_WM_STATE").unwrap_or_default();
            let states = states.iter().map(|name| manager.atom(name));
            assert_eq!(opened_in, states.collect::<Vec<_>>(), "{bounds:?} {show}");
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        }
    });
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

// Openbox maximizes a window again when it leaves fullscreen. In between, the window isn't in either
// state and still has the size of the screen.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_restore_bounds_outlast_fullscreen_of_a_maximized_window() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(WindowManager::connect(), async |manager, window, _, cx| {
        let normal = window.update(cx, |_, window, _| window.bounds()).unwrap();
        for (states, y, height) in [
            (&["_NET_WM_STATE_FULLSCREEN"][..], 0, 768),
            (&[], 20, 768),
            (&MAXIMIZED, 20, 748),
        ] {
            let bounds = Bounds::new(point(0, y), size(1024, height));
            manager.change(window, states, bounds, cx).await;
        }
        let bounds = window.update(cx, |_, window, _| window.window_bounds());
        assert_eq!(bounds.unwrap(), WindowBounds::Maximized(normal));
    });
}

// Fluxbox changes the bounds of a window that becomes fullscreen, and then its state.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_restore_bounds_outlast_fullscreen_bounds_before_the_state() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(WindowManager::connect(), async |manager, window, _, cx| {
        let normal = window.update(cx, |_, window, _| window.bounds()).unwrap();
        let whole = Bounds::new(point(0, 0), size(1024, 768));
        for states in [&[][..], &["_NET_WM_STATE_FULLSCREEN"]] {
            manager.change(window, states, whole, cx).await;
        }
        wait_until(cx, |cx| {
            let is_done = window.update(cx, |_, window, _| window.is_fullscreen());
            is_done.unwrap()
        })
        .await;
        let bounds = window.update(cx, |_, window, _| window.window_bounds());
        assert_eq!(bounds.unwrap(), WindowBounds::Fullscreen(normal));
    });
}

// GNOME reports a window that snaps to a side of the screen as maximized in one direction.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_restore_bounds_outlast_a_snap_to_a_side() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(WindowManager::connect(), async |manager, window, _, cx| {
        let normal = window.update(cx, |_, window, _| window.bounds()).unwrap();
        let half = Bounds::new(point(0, 0), size(512, 768));
        manager.change(window, &MAXIMIZED[..1], half, cx).await;
        let whole = Bounds::new(point(0, 0), size(1024, 768));
        manager.change(window, &MAXIMIZED, whole, cx).await;
        let bounds = window.update(cx, |_, window, _| window.window_bounds());
        assert_eq!(bounds.unwrap(), WindowBounds::Maximized(normal));
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_a_double_click_on_the_title_bar_asks_to_maximize() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(WindowManager::connect(), async |manager, window, _, cx| {
        manager.listen();
        window
            .update(cx, |_, window, _| window.titlebar_double_click())
            .unwrap();
        assert_eq!(manager.requests("_NET_WM_STATE"), 1);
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

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_updates_client_insets_after_window_manager_changes() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    let manager = WindowManager::connect();
    manager.support_client_decorations();
    run(manager, async |manager, window, _, cx| {
        let id = window.update(cx, |_, window, _| x_window(window)).unwrap();
        let scale = window
            .update(cx, |_, window, _| window.scale_factor())
            .unwrap();
        let inset = (10. * scale) as u32;
        let (width, height) = window
            .update(cx, |_, window, _| {
                let size = window.bounds().size.to_device_pixels(scale);
                (size.width.0 as u32, size.height.0 as u32)
            })
            .unwrap();
        window
            .update(cx, |_, window, _| {
                window.set_background_appearance(WindowBackgroundAppearance::Blurred);
                window.set_client_inset(px(10.));
            })
            .unwrap();

        let extents = || manager.values(id, "_GTK_FRAME_EXTENTS");
        let blur = || manager.values(id, "_KDE_NET_WM_BLUR_BEHIND_REGION");
        assert_eq!(extents(), Some(vec![inset; 4]));
        assert_eq!(
            blur(),
            Some(vec![inset, inset, width - 2 * inset, height - 2 * inset])
        );

        manager.set_atoms(id, "_NET_WM_STATE", &["_NET_WM_STATE_FULLSCREEN"]);
        wait_until(cx, |_| extents() == Some(vec![0; 4])).await;
        assert_eq!(blur(), Some(Vec::new()));

        manager.set_atoms(id, "_NET_WM_STATE", &[]);
        wait_until(cx, |_| extents() == Some(vec![inset; 4])).await;
        assert_eq!(
            blur(),
            Some(vec![inset, inset, width - 2 * inset, height - 2 * inset])
        );

        manager.set_cardinal(id, "_GTK_EDGE_CONSTRAINTS", &[1 << 6]);
        wait_until(cx, |_| extents() == Some(vec![0, inset, inset, inset])).await;
        assert_eq!(
            blur(),
            Some(vec![0, inset, width - inset, height - 2 * inset])
        );

        manager.set_cardinal(id, "_GTK_EDGE_CONSTRAINTS", &[1 << 6 | 1 << 0]);
        wait_until(cx, |_| extents() == Some(vec![0, inset, 0, inset])).await;
        assert_eq!(blur(), Some(vec![0, 0, width - inset, height - inset]));

        manager.set_cardinal(id, "_GTK_EDGE_CONSTRAINTS", &[0]);
        wait_until(cx, |_| extents() == Some(vec![inset; 4])).await;
        assert_eq!(
            blur(),
            Some(vec![inset, inset, width - 2 * inset, height - 2 * inset])
        );
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_updates_a_window_when_its_decorations_change() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    let manager = WindowManager::connect();
    manager.support_client_decorations();
    run(manager, async |manager, window, seen, cx| {
        let (id, opaque) = window
            .update(cx, |_, window, _| {
                let size = window.bounds().size.to_device_pixels(window.scale_factor());
                let opaque = vec![0, 0, size.width.0 as u32, size.height.0 as u32];
                (x_window(window), opaque)
            })
            .unwrap();
        let client = Decorations::Client {
            tiling: Tiling::default(),
        };

        for (requested, drawn, region) in [
            (
                WindowDecorations::Server,
                Decorations::Server,
                Some(&opaque),
            ),
            (WindowDecorations::Client, client, None),
            (
                WindowDecorations::Server,
                Decorations::Server,
                Some(&opaque),
            ),
        ] {
            window
                .update(cx, |_, window, _| window.request_decorations(requested))
                .unwrap();
            wait_for(Seen::Frame(drawn), seen).await;
            wait_until(cx, |_| {
                manager.values(id, "_NET_WM_OPAQUE_REGION").as_ref() == region
            })
            .await;
        }

        // Wait until the app is idle, then ask for the same decorations again.
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
        while seen.try_recv().is_ok() {}
        window
            .update(cx, |_, window, _| {
                window.request_decorations(WindowDecorations::Server);
            })
            .unwrap();
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
        assert!(
            seen.try_recv().is_err(),
            "the window drew after the same decorations were requested"
        );
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_tiled_server_window_keeps_size_when_min_size_grows() {
    let _display = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    run(
        WindowManager::connect(),
        async |manager, window, seen, cx| {
            let id = window
                .update(cx, |_, window, _| {
                    assert_eq!(window.window_decorations(), Decorations::Server);
                    assert!(!window.is_tiled());
                    x_window(window)
                })
                .unwrap();

            window
                .update(cx, |_, window, _| {
                    window.set_min_size(Some(size(px(440.), px(340.))));
                })
                .unwrap();
            wait_until(cx, |cx| {
                window
                    .update(cx, |_, window, _| {
                        window.bounds().size == size(px(440.), px(340.))
                    })
                    .unwrap()
            })
            .await;

            window
                .update(cx, |_, window, _| window.set_min_size(None))
                .unwrap();
            manager
                .change(
                    window,
                    &[],
                    Bounds::new(Default::default(), size(400, 300)),
                    cx,
                )
                .await;

            while seen.try_recv().is_ok() {}
            manager.set_cardinal(
                id,
                "_GTK_EDGE_CONSTRAINTS",
                &[(1 << 0) | (1 << 4) | (1 << 6)],
            );
            wait_for(Seen::Frame(Decorations::Server), seen).await;
            let (is_tiled, _) = window
                .update(cx, |_, window, _| {
                    let tiled = window.is_tiled();
                    window.set_min_size(Some(size(px(500.), px(400.))));
                    (tiled, window.bounds().size)
                })
                .unwrap();
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            let geometry = manager.0.get_geometry(id).unwrap().reply().unwrap();
            assert_eq!(
                (geometry.width, geometry.height),
                (400, 300),
                "tiled server-decorated window grew past its tile"
            );
            assert!(is_tiled);

            window
                .update(cx, |_, window, _| window.set_min_size(None))
                .unwrap();
            while seen.try_recv().is_ok() {}
            manager.set_cardinal(id, "_GTK_EDGE_CONSTRAINTS", &[]);
            wait_for(Seen::Frame(Decorations::Server), seen).await;

            for (state, min_w, min_h) in [
                ("_NET_WM_STATE_MAXIMIZED_VERT", 520., 420.),
                ("_NET_WM_STATE_MAXIMIZED_HORZ", 540., 440.),
            ] {
                while seen.try_recv().is_ok() {}
                manager.set_atoms(id, "_NET_WM_STATE", &[state]);
                wait_for(Seen::Frame(Decorations::Server), seen).await;
                let is_tiled = window
                    .update(cx, |_, window, _| {
                        let tiled = window.is_tiled();
                        window.set_min_size(Some(size(px(min_w), px(min_h))));
                        tiled
                    })
                    .unwrap();
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let geometry = manager.0.get_geometry(id).unwrap().reply().unwrap();
                assert_eq!(
                    (geometry.width, geometry.height),
                    (400, 300),
                    "half-snapped server-decorated window grew for {state}"
                );
                assert!(is_tiled, "expected is_tiled for {state}");
                window
                    .update(cx, |_, window, _| window.set_min_size(None))
                    .unwrap();
                while seen.try_recv().is_ok() {}
                manager.set_atoms(id, "_NET_WM_STATE", &[]);
                wait_for(Seen::Frame(Decorations::Server), seen).await;
            }
        },
    );
}
