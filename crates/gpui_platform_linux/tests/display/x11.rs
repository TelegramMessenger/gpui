use crate::{Empty, area, open_window, pause, run_app, update, wait_until};
use gpui::{
    AsyncApp, ClipboardEntry, ClipboardItem, ClipboardKind, ExternalPaths, GraphicalEnvironment,
    WindowHandle, WindowOptions,
};
use parking_lot::Mutex;
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use x11rb::{
    COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE,
    connection::Connection as _,
    properties::WmSizeHints,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GetPropertyReply, PropMode,
            SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// The window manager or another program.
struct Client(RustConnection);

impl Client {
    fn connect() -> Self {
        Self(RustConnection::connect(None).expect("an X11 display").0)
    }

    fn atom(&self, name: &str) -> u32 {
        let cookie = self.0.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    fn set_window_states(&self, window: Window, states: &[&str]) {
        let property = self.atom("_NET_WM_STATE");
        let states = states.iter().map(|name| self.atom(name));
        let states = states.collect::<Vec<_>>();
        self.0
            .change_property32(PropMode::REPLACE, window, property, AtomEnum::ATOM, &states)
            .unwrap()
            .check()
            .unwrap();
    }

    fn size(&self, window: Window) -> (u16, u16) {
        let geometry = self.0.get_geometry(window).unwrap().reply().unwrap();
        (geometry.width, geometry.height)
    }

    /// Changes the settings that desktops keep for all programs, such as the scale.
    fn set_resources(&self, resources: &str) {
        let root = self.0.setup().roots[0].root;
        let (property, kind) = (AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING);
        self.0
            .change_property8(
                PropMode::REPLACE,
                root,
                property,
                kind,
                resources.as_bytes(),
            )
            .unwrap()
            .check()
            .unwrap();
    }

    /// The smallest and the largest size that the window allows.
    fn size_limits(&self, window: Window) -> [Option<(i32, i32)>; 2] {
        let cookie = WmSizeHints::get_normal_hints(&self.0, window).unwrap();
        let hints = cookie.reply().unwrap().unwrap_or_default();
        [hints.min_size, hints.max_size]
    }

    /// Offers `entries` on the clipboard until another program takes it.
    fn copy(entries: &'static [(&'static str, &'static [u8])]) {
        Self::copy_with(entries, false);
    }

    /// Like `copy`, but the program names its targets and then never answers a request.
    fn copy_and_go_silent(entries: &'static [(&'static str, &'static [u8])]) {
        Self::copy_with(entries, true);
    }

    fn copy_with(entries: &'static [(&'static str, &'static [u8])], is_silent: bool) {
        let client = Self::connect();
        let window = client.0.generate_id().unwrap();
        let root = client.0.setup().roots[0].root;
        client
            .0
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        let clipboard = client.atom("CLIPBOARD");
        client
            .0
            .set_selection_owner(window, clipboard, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        std::thread::spawn(move || client.serve_clipboard(entries, is_silent));
    }

    fn serve_clipboard(&self, entries: &[(&str, &[u8])], is_silent: bool) {
        let targets_atom = self.atom("TARGETS");
        let atoms = entries.iter().map(|(target, _)| self.atom(target));
        let atoms = atoms.collect::<Vec<_>>();
        loop {
            let request = match self.0.wait_for_event() {
                Ok(Event::SelectionRequest(request)) => request,
                Ok(Event::SelectionClear(_)) | Err(_) => return,
                Ok(_) => continue,
            };
            let (requestor, property, target) =
                (request.requestor, request.property, request.target);
            if is_silent && target != targets_atom {
                continue;
            }
            let mode = PropMode::REPLACE;
            let entry = atoms.iter().position(|atom| *atom == target);
            if target == targets_atom {
                self.0
                    .change_property32(mode, requestor, property, AtomEnum::ATOM, &atoms)
                    .unwrap();
            } else if let Some(entry) = entry {
                self.0
                    .change_property8(mode, requestor, property, target, entries[entry].1)
                    .unwrap();
            }
            let is_offered = target == targets_atom || entry.is_some();
            let notification = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor,
                selection: request.selection,
                target,
                property: if is_offered { property } else { NONE },
            };
            self.0
                .send_event(false, requestor, EventMask::NO_EVENT, notification)
                .unwrap();
            self.0.flush().unwrap();
        }
    }
}

fn window_id(window: WindowHandle<Empty>, cx: &mut AsyncApp) -> Window {
    update(window, cx, |window| {
        match window.window_handle().unwrap().as_raw() {
            RawWindowHandle::Xcb(handle) => handle.window.get(),
            handle => panic!("not an X11 window: {handle:?}"),
        }
    })
}

/// The tests share the clipboard and the settings of one display.
static DISPLAY: Mutex<()> = Mutex::new(());

const FULLSCREEN: &[&str] = &["_NET_WM_STATE_FULLSCREEN"];
const MAXIMIZED: &[&str] = &[
    "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ",
];

#[test]
#[ignore = "requires an X11 display"]
fn resizing_keeps_the_size_of_maximized_and_fullscreen_windows() {
    let _display = DISPLAY.lock();
    run_app(GraphicalEnvironment::detect(), async |cx| {
        let window_manager = Client::connect();
        let window = open_window(cx, area(400., 300.), WindowOptions::default()).await;
        let id = window_id(window, cx);
        let scale = update(window, cx, |window| window.scale_factor());
        let device = |width: f32, height: f32| ((width * scale) as u16, (height * scale) as u16);
        wait_until(cx, |_| window_manager.size(id) == device(400., 300.)).await;

        for state in [MAXIMIZED, FULLSCREEN] {
            window_manager.set_window_states(id, state);
            wait_until(cx, |cx| {
                update(window, cx, |window| {
                    window.is_maximized() || window.is_fullscreen()
                })
            })
            .await;
            update(window, cx, |window| window.resize(area(500., 350.)));
            pause(cx, 100).await;
            assert_eq!(window_manager.size(id), device(400., 300.), "{state:?}");

            window_manager.set_window_states(id, &[]);
            wait_until(cx, |cx| {
                update(window, cx, |window| {
                    !window.is_maximized() && !window.is_fullscreen()
                })
            })
            .await;
        }

        update(window, cx, |window| window.resize(area(500., 350.)));
        wait_until(cx, |_| window_manager.size(id) == device(500., 350.)).await;
    });
}

#[test]
#[ignore = "requires an X11 display"]
fn windows_that_cannot_be_resized_allow_only_their_size() {
    let _display = DISPLAY.lock();
    run_app(GraphicalEnvironment::detect(), async |cx| {
        let window_manager = Client::connect();
        let options = WindowOptions {
            is_resizable: false,
            ..Default::default()
        };
        let window = open_window(cx, area(300., 200.), options).await;
        let id = window_id(window, cx);
        let scale = update(window, cx, |window| window.scale_factor());
        let only =
            |width: f32, height: f32| [Some(((width * scale) as i32, (height * scale) as i32)); 2];
        assert_eq!(window_manager.size_limits(id), only(300., 200.));

        update(window, cx, |window| window.resize(area(350., 250.)));
        wait_until(cx, |_| window_manager.size_limits(id) == only(350., 250.)).await;

        // A window manager may refuse fullscreen to a window with a fixed size.
        update(window, cx, |window| window.toggle_fullscreen());
        wait_until(cx, |_| window_manager.size_limits(id) == [None; 2]).await;
        window_manager.set_window_states(id, FULLSCREEN);
        wait_until(cx, |cx| update(window, cx, |window| window.is_fullscreen())).await;
        assert_eq!(window_manager.size_limits(id), [None; 2]);

        window_manager.set_window_states(id, &[]);
        wait_until(cx, |_| window_manager.size_limits(id) == only(350., 250.)).await;
    });
}

#[test]
#[ignore = "requires an X11 display"]
fn windows_that_cannot_be_resized_follow_the_scale_factor() {
    let _display = DISPLAY.lock();
    run_app(GraphicalEnvironment::detect(), async |cx| {
        let desktop = Client::connect();
        let options = WindowOptions {
            is_resizable: false,
            ..Default::default()
        };
        let window = open_window(cx, area(300., 200.), options).await;
        let id = window_id(window, cx);

        for dpi in [192, 96] {
            desktop.set_resources(&format!("Xft.dpi:\t{dpi}\n"));
            // Not every branch follows the settings of the desktop while the app runs.
            pause(cx, 300).await;
            let scale = update(window, cx, |window| window.scale_factor());
            let (width, height) = ((300. * scale) as i32, (200. * scale) as i32);
            assert_eq!(desktop.size_limits(id), [Some((width, height)); 2]);
            assert_eq!(desktop.size(id), (width as u16, height as u16));
        }
    });
}

/// Copies `entries` in another program and pastes in the app.
#[allow(
    deprecated,
    reason = "the replacement does not exist in every branch yet"
)]
fn paste(
    cx: &mut AsyncApp,
    entries: &'static [(&'static str, &'static [u8])],
) -> Vec<ClipboardEntry> {
    Client::copy(entries);
    let item = cx.update(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard));
    item.expect("the clipboard has an item").entries
}

#[test]
#[ignore = "requires an X11 display"]
fn copied_files_are_pasted_as_paths_with_their_text() {
    const FILES: &[u8] = b"file:///tmp/a%20b.txt\r\nfile:///tmp/c.txt\r\n";
    const LINK: &[u8] = b"https://example.invalid/";

    let _display = DISPLAY.lock();
    run_app(GraphicalEnvironment::detect(), async |cx| {
        let paths = ["/tmp/a b.txt", "/tmp/c.txt"].map(PathBuf::from);
        let paths = ClipboardEntry::ExternalPaths(ExternalPaths(paths.into_iter().collect()));
        let text = ClipboardEntry::from("text".to_owned());

        assert_eq!(
            paste(cx, &[("text/uri-list", FILES), ("UTF8_STRING", b"text")]),
            [paths.clone(), text.clone()]
        );
        assert_eq!(paste(cx, &[("text/uri-list", FILES)]), [paths]);
        assert_eq!(
            paste(cx, &[("text/uri-list", LINK), ("UTF8_STRING", b"text")]),
            [text]
        );
    });
}

#[test]
#[ignore = "requires an X11 display"]
fn text_is_pasted_rather_than_an_image_of_it() {
    let _display = DISPLAY.lock();
    run_app(GraphicalEnvironment::detect(), async |cx| {
        assert_eq!(
            paste(cx, &[("image/png", b"image"), ("UTF8_STRING", b"text")]),
            [ClipboardEntry::from("text".to_owned())]
        );
        let image = paste(cx, &[("image/png", b"image"), ("text/html", b"<img>")]);
        assert!(matches!(&image[..], [ClipboardEntry::Image(image)] if image.bytes == b"image"));
    });
}

/// What `target` of the clipboard gives a program with a window of its own, if the owner has it.
fn convert(client: &Client, target: &str) -> Option<GetPropertyReply> {
    let window = client.0.generate_id().unwrap();
    let root = client.0.setup().roots[0].root;
    let class = WindowClass::INPUT_OUTPUT;
    let create = client.0.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        class,
        0,
        &CreateWindowAux::new(),
    );
    create.unwrap().check().unwrap();
    let (clipboard, target) = (client.atom("CLIPBOARD"), client.atom(target));
    let property = client.atom("GPUI_TEST_PASTE");
    let convert = client
        .0
        .convert_selection(window, clipboard, target, property, CURRENT_TIME);
    convert.unwrap().check().unwrap();
    loop {
        if let Event::SelectionNotify(event) = client.0.wait_for_event().unwrap() {
            assert_eq!(event.target, target);
            if event.property == NONE {
                return None;
            }
            break;
        }
    }
    let any = AtomEnum::ANY;
    let cookie = client
        .0
        .get_property(true, window, property, any, 0, u32::MAX);
    Some(cookie.unwrap().reply().unwrap())
}

#[test]
#[ignore = "requires an X11 display"]
fn copied_text_is_offered_to_programs_that_only_know_string_and_text() {
    let _display = DISPLAY.lock();
    run_app(GraphicalEnvironment::detect(), async |cx| {
        let client = Client::connect();
        let targets = ["TEXT", "STRING"].map(|name| client.atom(name));
        for (text, latin1) in [("caf\u{e9}", Some(&b"caf\xe9"[..])), ("Привет", None)] {
            cx.update(|cx| {
                let item = ClipboardItem::new_string(text.into());
                cx.write_clipboard(ClipboardKind::Standard, item)
            });
            let offered = convert(&client, "TARGETS").unwrap();
            let offered = offered.value32().unwrap().collect::<Vec<_>>();
            assert_eq!(
                targets.map(|target| offered.contains(&target)),
                [true, latin1.is_some()]
            );
            let string = convert(&client, "STRING");
            assert_eq!(string.map(|reply| reply.value).as_deref(), latin1);
            let reply = convert(&client, "TEXT").unwrap();
            assert_eq!(reply.type_, client.atom("UTF8_STRING"));
            assert_eq!(reply.value, text.as_bytes());
        }
    });
}

#[test]
#[ignore = "requires an X11 display"]
fn a_program_that_goes_silent_after_naming_its_files_is_waited_for_once() {
    const FILES: &[u8] = b"file:///tmp/a.txt\r\n";

    let _display = DISPLAY.lock();
    run_app(GraphicalEnvironment::detect(), async |cx| {
        Client::copy_and_go_silent(&[("text/uri-list", FILES), ("UTF8_STRING", b"text")]);
        let started = Instant::now();
        let item = cx.update(|cx| cx.read_clipboard(gpui::ClipboardKind::Standard));
        let waited = started.elapsed();
        assert!(item.is_none());
        // Every request waits 4 seconds. The files, and then the text, were asked for in turn.
        assert!(waited < Duration::from_secs(6), "waited {waited:?}");
    });
}
