//! What a window manager and a panel see of a window, over a second X11 client.
use super::{Probe, file_drop::drag_offer, open_window, x11_window};
use futures::{StreamExt as _, channel::mpsc, channel::oneshot};
use gpui::{
    AsyncApp, Pixels, Window, WindowBackgroundAppearance, WindowHandle, WindowOptions,
    WindowVisibility, point, prelude::*, px, size,
};
use std::time::Duration;
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
            CreateWindowAux, EventMask, InputFocus, PropMode, Window as XWindow, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

struct WindowManager {
    connection: RustConnection,
    screen: usize,
    previous: std::cell::OnceCell<Option<Vec<u32>>>,
}

impl WindowManager {
    fn connect() -> Self {
        let (connection, screen) = x11rb::connect(None).unwrap();
        Self {
            connection,
            screen,
            previous: Default::default(),
        }
    }

    fn root(&self) -> XWindow {
        self.connection.setup().roots[self.screen].root
    }

    fn atom(&self, name: &str) -> Atom {
        let cookie = self.connection.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    fn values(&self, window: XWindow, property: &str) -> Option<Vec<u32>> {
        let property = self.atom(property);
        let cookie = self
            .connection
            .get_property(false, window, property, AtomEnum::ANY, 0, 64);
        let reply = cookie.unwrap().reply().unwrap();
        reply.value32().map(Iterator::collect)
    }

    fn set(&self, window: XWindow, property: &str, kind: AtomEnum, values: &[u32]) {
        let property = self.atom(property);
        self.connection
            .change_property32(PropMode::REPLACE, window, property, kind, values)
            .unwrap()
            .check()
            .unwrap();
    }

    fn announce(&self, name: &str) -> XWindow {
        self.previous
            .get_or_init(|| self.values(self.root(), "_NET_SUPPORTING_WM_CHECK"));
        let window = self.connection.generate_id().unwrap();
        self.connection
            .create_window(
                0,
                window,
                self.root(),
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        self.set(
            window,
            "_NET_SUPPORTING_WM_CHECK",
            AtomEnum::WINDOW,
            &[window],
        );
        self.connection
            .change_property8(
                PropMode::REPLACE,
                window,
                self.atom("_NET_WM_NAME"),
                self.atom("UTF8_STRING"),
                name.as_bytes(),
            )
            .unwrap()
            .check()
            .unwrap();
        self.set(
            self.root(),
            "_NET_SUPPORTING_WM_CHECK",
            AtomEnum::WINDOW,
            &[window],
        );
        window
    }

    fn retire(&self, window: XWindow) {
        if self.values(self.root(), "_NET_SUPPORTING_WM_CHECK") == Some(vec![window]) {
            match self.previous.get().cloned().flatten() {
                Some(previous) => self.set(
                    self.root(),
                    "_NET_SUPPORTING_WM_CHECK",
                    AtomEnum::WINDOW,
                    &previous,
                ),
                None => self.delete(self.root(), "_NET_SUPPORTING_WM_CHECK"),
            }
        }
        self.connection
            .destroy_window(window)
            .unwrap()
            .check()
            .unwrap();
    }

    fn delete(&self, window: XWindow, property: &str) {
        let property = self.atom(property);
        self.connection
            .delete_property(window, property)
            .unwrap()
            .check()
            .unwrap();
    }

    /// Reads what clients send to the window manager from now on.
    fn listen(&self) {
        let events = EventMask::SUBSTRUCTURE_NOTIFY;
        self.connection
            .change_window_attributes(
                self.root(),
                &ChangeWindowAttributesAux::new().event_mask(events),
            )
            .unwrap()
            .check()
            .unwrap();
    }

    async fn message(self, kind: Atom, cx: &AsyncApp) -> (XWindow, [u32; 5]) {
        cx.background_executor()
            .spawn(async move {
                loop {
                    if let Event::ClientMessage(event) = self.connection.wait_for_event().unwrap()
                        && event.type_ == kind
                    {
                        break (event.window, event.data.as_data32());
                    }
                }
            })
            .await
    }
}

fn window_id<V: Render + 'static>(handle: WindowHandle<V>, cx: &mut AsyncApp) -> XWindow {
    x11_window(handle, cx).parse().unwrap()
}

async fn wait_until(cx: &mut AsyncApp, mut done: impl FnMut(&mut AsyncApp) -> bool) {
    while !done(cx) {
        cx.background_executor()
            .timer(Duration::from_millis(10))
            .await;
    }
}

pub(super) async fn check(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    check_ping(handle, cx).await;

    check_work_area(handle, cx).await;

    check_blur_region(handle, cx).await;

    check_forbidden_functions(cx).await;

    check_focus_under_the_pointer(handle, cx).await;

    check_activating_the_app(handle, cx).await;

    check_other_desktop(cx).await;

    check_windows_follow_the_shown_desktop(cx).await;

    check_only_known_window_managers_share_desktops(cx).await;
}

async fn check_ping(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    let id = window_id(handle, cx);
    let manager = WindowManager::connect();
    let (protocols, ping) = (manager.atom("WM_PROTOCOLS"), manager.atom("_NET_WM_PING"));
    let supported = manager.values(id, "WM_PROTOCOLS").unwrap();
    assert!(supported.contains(&ping));
    let host = manager
        .connection
        .get_property(
            false,
            id,
            AtomEnum::WM_CLIENT_MACHINE,
            AtomEnum::STRING,
            0,
            64,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert!(!host.value.is_empty());

    manager.listen();
    let root = manager.root();
    let data = [ping, 1234, id, 0, 0];
    manager
        .connection
        .send_event(
            false,
            id,
            EventMask::NO_EVENT,
            ClientMessageEvent::new(32, id, protocols, data),
        )
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(manager.message(protocols, cx).await, (root, data));
}

/// Sets the properties that a window manager with a panel sets.
async fn check_work_area(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    let reported = |cx: &mut AsyncApp| {
        let area = handle.update(cx, |_, window, cx| {
            let area = window.display(cx).unwrap().visible_bounds();
            area.to_device_pixels(window.scale_factor())
        });
        let area = area.unwrap();
        [
            area.origin.x,
            area.origin.y,
            area.size.width,
            area.size.height,
        ]
        .map(|value| value.0 as u32)
    };
    let manager = WindowManager::connect();
    let root = manager.root();
    let set = |property, values: &[u32]| manager.set(root, property, AtomEnum::CARDINAL, values);

    let whole = reported(cx);
    let [_, _, width, height] = whole;
    set("_NET_CURRENT_DESKTOP", &[1]);
    let below_a_panel = [0, 32, width, height - 32];
    set("_NET_WORKAREA", &[whole, below_a_panel].concat());
    assert_eq!(reported(cx), below_a_panel);
    set("_NET_CURRENT_DESKTOP", &[0]);
    assert_eq!(reported(cx), whole);

    for property in ["_NET_CURRENT_DESKTOP", "_NET_WORKAREA"] {
        manager.delete(root, property);
    }
}

async fn check_blur_region(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    let id = window_id(handle, cx);
    let manager = WindowManager::connect();
    let region = || manager.values(id, "_KDE_NET_WM_BLUR_BEHIND_REGION");
    let inside = |window: &Window, inset: Pixels| {
        let size = window.bounds().size.to_device_pixels(window.scale_factor());
        let inset = (f32::from(inset) * window.scale_factor()) as i32;
        let size = size.map(|length| length.0 - 2 * inset);
        let region = [inset, inset, size.width, size.height];
        Some(region.map(|value| value as u32).to_vec())
    };

    assert_eq!(region(), None);
    let original = handle
        .update(cx, |_, window, _| {
            window.set_background_appearance(WindowBackgroundAppearance::Blurred);
            assert_eq!(region(), Some(Vec::new()));
            window.set_client_inset(px(10.));
            assert_eq!(region(), inside(window, px(10.)));
            let original = window.bounds().size;
            window.resize(original + size(px(20.), px(30.)));
            original
        })
        .unwrap();
    let before = region();
    wait_until(cx, |_| region() != before).await;
    handle
        .update(cx, |_, window, _| {
            assert_ne!(window.bounds().size, original);
            assert_eq!(region(), inside(window, px(10.)));
            window.set_client_inset(px(0.));
            assert_eq!(region(), Some(Vec::new()));
            window.set_background_appearance(WindowBackgroundAppearance::Opaque);
            assert_eq!(region(), None);
            window.resize(original);
        })
        .unwrap();
    let size = |cx: &mut AsyncApp| handle.update(cx, |_, window, _| window.bounds().size);
    wait_until(cx, |cx| size(cx).unwrap() == original).await;
}

/// The window manager learns that a window can't be moved or minimized.
async fn check_forbidden_functions(cx: &mut AsyncApp) {
    let options = WindowOptions {
        is_movable: false,
        is_minimizable: false,
        ..Default::default()
    };
    let handle = cx
        .open_window(options, |_, cx| cx.new(|_| gpui::EmptyView))
        .await
        .unwrap();
    let hints = WindowManager::connect().values(window_id(handle, cx), "_MOTIF_WM_HINTS");
    assert_eq!(hints, Some(vec![3, 0b11_0010, 1, 0, 0]));
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

/// When no window has the focus, the one under the pointer gets a `FocusIn` too.
async fn check_focus_under_the_pointer(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    let id = window_id(handle, cx);
    let manager = WindowManager::connect();
    let focus = |window: XWindow| {
        manager
            .connection
            .set_input_focus(InputFocus::NONE, window, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
    };
    manager
        .connection
        .warp_pointer(x11rb::NONE, id, 0, 0, 0, 0, 20, 20)
        .unwrap()
        .check()
        .unwrap();
    let (changes, mut changed) = mpsc::unbounded();
    let _subscription = handle
        .update(cx, |_, window, cx| {
            cx.observe_window_activation(window, move |_, window, _| {
                let _ = changes.unbounded_send(window.is_window_active());
            })
        })
        .unwrap();
    let is_active = |cx: &mut AsyncApp| handle.update(cx, |_, window, _| window.is_window_active());

    focus(id);
    wait_until(cx, |cx| is_active(cx).unwrap()).await;
    while changed.try_recv().is_ok() {}
    // Every window gets the events of both changes, so they are all handled once the second one is.
    focus(InputFocus::POINTER_ROOT.into());
    assert_eq!(changed.next().await, Some(false));
    let other = open_window(cx, point(px(440.), px(40.)), |_| gpui::EmptyView).await;
    focus(window_id(other, cx));
    let other_is_active =
        |cx: &mut AsyncApp| other.update(cx, |_, window, _| window.is_window_active());
    wait_until(cx, |cx| other_is_active(cx).unwrap()).await;
    assert!(changed.try_recv().is_err(), "the pointer is not the focus");
    other
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

/// The window manager is asked for the app's topmost window, or for the one that got files.
async fn check_activating_the_app(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    let below = open_window(cx, point(px(440.), px(40.)), |_| gpui::EmptyView).await;
    let ids = [window_id(below, cx), window_id(handle, cx)];
    let manager = WindowManager::connect();
    let root = manager.root();
    manager.set(root, "_NET_CLIENT_LIST_STACKING", AtomEnum::WINDOW, &ids);
    manager
        .connection
        .set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    wait_until(cx, |cx| cx.update(|cx| cx.active_window()).is_none()).await;

    manager.listen();
    cx.update(|cx| cx.activate(false));
    let activate = manager.atom("_NET_ACTIVE_WINDOW");
    let (window, _) = manager.message(activate, cx).await;
    assert_eq!(window, ids[1]);

    let manager = WindowManager::connect();
    manager.listen();
    let target = ids[0];
    let drag = async move { drag_offer(target, "text/uri-list", b"file:///tmp/file") };
    cx.background_executor().spawn(drag).await;
    let (window, _) = manager.message(activate, cx).await;
    assert_eq!(window, target);

    WindowManager::connect().delete(root, "_NET_CLIENT_LIST_STACKING");
    below
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

async fn check_other_desktop(cx: &mut AsyncApp) {
    use WindowVisibility::{Hidden, Visible};

    let handle = open_window(cx, point(px(440.), px(40.)), |_| gpui::EmptyView).await;
    let id = window_id(handle, cx);
    let manager = WindowManager::connect();
    let root = manager.root();
    let (send, mut changes) = mpsc::unbounded();
    let _subscription = handle
        .update(cx, |_, window, _| {
            window.observe_window_visibility(move |state, _, _| {
                let _ = send.unbounded_send(state);
            })
        })
        .unwrap();
    let window_manager = manager.announce("Mutter");
    let put = |window, property, desktop: Option<u32>| match desktop {
        Some(desktop) => manager.set(window, property, AtomEnum::CARDINAL, &[desktop]),
        None => manager.delete(window, property),
    };
    let shown = |desktop| put(root, "_NET_CURRENT_DESKTOP", desktop);
    let placed = |desktop| put(id, "_NET_WM_DESKTOP", desktop);

    shown(Some(0));
    placed(Some(0));
    shown(Some(1));
    assert_eq!(
        changes.next().await,
        Some(Hidden),
        "another desktop is shown"
    );
    shown(Some(0));
    assert_eq!(changes.next().await, Some(Visible), "the desktop is back");
    placed(Some(2));
    assert_eq!(changes.next().await, Some(Hidden), "the window moved away");
    placed(Some(u32::MAX));
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "the window is on every desktop"
    );
    shown(Some(3));
    placed(Some(3));
    shown(Some(4));
    assert_eq!(changes.next().await, Some(Hidden));

    let (send, next_frame) = oneshot::channel();
    handle
        .update(cx, |_, window, _| {
            window.on_next_frame(move |window, _| {
                let _ = send.send(window.visibility());
            });
        })
        .unwrap();
    shown(Some(3));
    assert_eq!(changes.next().await, Some(Visible));
    assert_eq!(
        next_frame.await.unwrap(),
        Visible,
        "received a frame on another desktop"
    );
    shown(Some(5));
    assert_eq!(changes.next().await, Some(Hidden));
    placed(None);
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "the window manager forgot the window"
    );
    placed(Some(6));
    assert_eq!(changes.next().await, Some(Hidden));
    shown(None);
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "the window manager forgot the desktop"
    );
    shown(Some(4));
    assert_eq!(changes.next().await, Some(Hidden));
    manager
        .connection
        .change_property8(
            PropMode::REPLACE,
            id,
            manager.atom("_NET_WM_DESKTOP"),
            AtomEnum::CARDINAL,
            &[6],
        )
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "a desktop in the wrong format"
    );
    placed(Some(6));
    assert_eq!(changes.next().await, Some(Hidden));
    manager.set(id, "_NET_WM_DESKTOP", AtomEnum::ATOM, &[6]);
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "a desktop of the wrong type"
    );

    placed(Some(0));
    shown(Some(0));
    let (send, next_frame) = oneshot::channel();
    handle
        .update(cx, |_, window, _| {
            window.on_next_frame(move |window, _| {
                let _ = send.send(window.visibility());
            });
        })
        .unwrap();
    shown(Some(1));
    shown(Some(0));
    assert_eq!(
        next_frame.await.unwrap(),
        Visible,
        "no frame after a quick switch back"
    );
    while changes.try_recv().is_ok() {}
    assert!(changes.try_recv().is_err());

    manager.delete(id, "_NET_WM_DESKTOP");
    manager.retire(window_manager);
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

fn watch_visibility(
    handle: WindowHandle<gpui::EmptyView>,
    cx: &mut AsyncApp,
) -> (
    gpui::Subscription,
    mpsc::UnboundedReceiver<WindowVisibility>,
) {
    let (send, changes) = mpsc::unbounded();
    let subscription = handle
        .update(cx, |_, window, _| {
            window.observe_window_visibility(move |state, _, _| {
                let _ = send.unbounded_send(state);
            })
        })
        .unwrap();
    (subscription, changes)
}

async fn check_windows_follow_the_shown_desktop(cx: &mut AsyncApp) {
    use WindowVisibility::{Hidden, Visible};

    let first = open_window(cx, point(px(440.), px(40.)), |_| gpui::EmptyView).await;
    let second = open_window(cx, point(px(440.), px(320.)), |_| gpui::EmptyView).await;
    let (first_id, second_id) = (window_id(first, cx), window_id(second, cx));
    let (_first_subscription, mut first_changes) = watch_visibility(first, cx);
    let (_second_subscription, _second_changes) = watch_visibility(second, cx);
    let manager = WindowManager::connect();
    let root = manager.root();
    let window_manager = manager.announce("GNOME Shell");
    let put = |window, property, desktop: u32| {
        manager.set(window, property, AtomEnum::CARDINAL, &[desktop]);
    };
    let shown = |desktop| put(root, "_NET_CURRENT_DESKTOP", desktop);
    let placed = |window, desktop| put(window, "_NET_WM_DESKTOP", desktop);

    shown(1);
    placed(first_id, 0);
    placed(second_id, 1);
    assert_eq!(first_changes.next().await, Some(Hidden));

    for (window_first, desktop, expected) in [
        (true, 0, Visible),
        (false, 1, Hidden),
        (false, 0, Visible),
        (true, 1, Hidden),
    ] {
        manager.connection.grab_server().unwrap().check().unwrap();
        if window_first {
            placed(second_id, desktop);
            shown(desktop);
        } else {
            shown(desktop);
            placed(second_id, desktop);
        }
        manager.connection.ungrab_server().unwrap().check().unwrap();
        assert_eq!(
            first_changes.next().await,
            Some(expected),
            "the window that stayed on desktop 0 after the other one and the desktop moved"
        );
    }
    manager.delete(root, "_NET_CURRENT_DESKTOP");
    manager.retire(window_manager);
    for (window, id) in [(first, first_id), (second, second_id)] {
        manager.delete(id, "_NET_WM_DESKTOP");
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}

async fn check_only_known_window_managers_share_desktops(cx: &mut AsyncApp) {
    use WindowVisibility::{Hidden, Visible};

    let handle = open_window(cx, point(px(440.), px(40.)), |_| gpui::EmptyView).await;
    let id = window_id(handle, cx);
    let manager = WindowManager::connect();
    let root = manager.root();
    let (_subscription, mut changes) = watch_visibility(handle, cx);
    let put = |window, property, desktop: u32| {
        manager.set(window, property, AtomEnum::CARDINAL, &[desktop]);
    };

    let unknown = manager.announce("i3");
    put(root, "_NET_CURRENT_DESKTOP", 1);
    put(id, "_NET_WM_DESKTOP", 0);
    let known = manager.announce("Mutter (Muffin)");
    assert_eq!(changes.next().await, Some(Hidden), "a known manager");
    manager.retire(unknown);
    let other = manager.announce("i3");
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "another manager starts"
    );
    manager.retire(known);
    manager.retire(other);

    let known = manager.announce("KWin");
    assert_eq!(changes.next().await, Some(Hidden));
    manager
        .connection
        .destroy_window(known)
        .unwrap()
        .check()
        .unwrap();
    put(root, "_NET_CURRENT_DESKTOP", 2);
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "a check window that is gone"
    );

    let known = manager.announce("KWin");
    assert_eq!(changes.next().await, Some(Hidden));
    manager.set(known, "_NET_SUPPORTING_WM_CHECK", AtomEnum::WINDOW, &[0]);
    put(root, "_NET_CURRENT_DESKTOP", 3);
    assert_eq!(
        changes.next().await,
        Some(Visible),
        "a check window that does not name itself"
    );

    manager.delete(root, "_NET_CURRENT_DESKTOP");
    manager.delete(id, "_NET_WM_DESKTOP");
    manager.retire(known);
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}
