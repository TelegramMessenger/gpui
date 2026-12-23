use std::ops::Range;

use gpui::{
    App, Empty, InputHandler, KeyDownEvent, Keystroke, TestAppContext, UTF16Selection, Window,
    WindowHandle, WindowId,
};

use super::*;
use crate::linux::wayland::client::test_client::TestClient;

impl WaylandWindow {
    /// A window that is never drawn, because a test has no GPU.
    pub(in crate::linux::wayland) fn without_renderer(
        id: u64,
        globals: Globals,
        client: WaylandClientStatePtr,
        kind: WindowKind,
        parent: Option<WaylandWindowStatePtr>,
    ) -> Self {
        let bounds = Bounds::new(Point::default(), size(px(800.), px(600.)));
        let params = WindowParams {
            window_bounds: WindowBounds::Windowed(bounds),
            titlebar: None,
            kind,
            is_movable: true,
            app_owns_titlebar_drag: false,
            is_resizable: true,
            is_minimizable: true,
            focus: true,
            show: true,
            icon: None,
            display_id: None,
            app_id: None,
            window_min_size: None,
        };
        let surface = globals.compositor.create_surface(&globals.qh, ());
        let surface_state =
            WaylandSurfaceState::new(&surface, &globals, &params, parent.clone(), None, None)
                .unwrap();
        let frame_ping = globals.frame_ping.clone();
        let state = WaylandWindowState {
            surface_state,
            parent,
            children: FxHashMap::default(),
            surface,
            title: String::new(),
            app_id: None,
            appearance: WindowAppearance::Light,
            kde_blur: None,
            background_effects: None,
            viewport: None,
            fractional_scale: None,
            outputs: FxHashMap::default(),
            display: None,
            globals,
            renderer: None,
            bounds,
            pending_client_resize: None,
            scale: 1.0,
            input_handler: None,
            ime_focus: None,
            decorations: WindowDecorations::Client,
            background_appearance: WindowBackgroundAppearance::Opaque,
            fullscreen: false,
            maximized: false,
            visibility: WindowVisibility::Visible,
            tiling: Tiling::default(),
            window_bounds: bounds,
            client,
            handle: WindowHandle::<Empty>::new(WindowId::from(id)).into(),
            active: false,
            hovered: false,
            redraw_requested: false,
            presentation: PresentationState::Unpresented,
            pending_frame_callback: None,
            in_progress_configure: None,
            deferred_configure: None,
            resize_throttle: false,
            in_progress_window_controls: None,
            window_controls: WindowControls::default(),
            client_inset: None,
            client_corner_radii: Corners::default(),
            accesskit_adapter: None,
        };
        Self(WaylandWindowStatePtr {
            state: Rc::new(RefCell::new(state)),
            callbacks: Rc::new(RefCell::new(Callbacks::default())),
            frame_loop: Rc::new(Cell::new(FrameLoop::Unconfigured)),
            frame_ping,
        })
    }
}

#[test]
fn request_frame_callback_can_register_window_callbacks() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let frames = Rc::new(Cell::new(0));
    let replacement_frames = Rc::new(Cell::new(0));

    window.on_request_frame(Box::new({
        let window = Rc::downgrade(&window);
        let frames = frames.clone();
        let replacement_frames = replacement_frames.clone();
        move |_| {
            let count = frames.get() + 1;
            frames.set(count);
            let window = window.upgrade().expect("window is alive");
            window.on_should_close(Box::new(|| false));
            if count == 2 {
                let replacement_frames = replacement_frames.clone();
                window.on_request_frame(Box::new(move |_| {
                    replacement_frames.set(replacement_frames.get() + 1);
                }));
            }
        }
    }));

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(frames.get(), 1);
    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(frames.get(), 2);

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(frames.get(), 2);
    assert_eq!(replacement_frames.get(), 1);
}

#[test]
fn window_controls_appearance_callback_can_register_window_callbacks() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let calls = Rc::new(Cell::new(0));
    let replacement_calls = Rc::new(Cell::new(0));

    window.on_appearance_changed(Box::new({
        let window = Rc::downgrade(&window);
        let calls = calls.clone();
        let replacement_calls = replacement_calls.clone();
        move || {
            let count = calls.get() + 1;
            calls.set(count);
            let window = window.upgrade().expect("window is alive");
            window.on_should_close(Box::new(|| false));
            if count == 2 {
                let replacement_calls = replacement_calls.clone();
                window.on_appearance_changed(Box::new(move || {
                    replacement_calls.set(replacement_calls.get() + 1);
                }));
            }
        }
    }));

    let maximize = (xdg_toplevel::WmCapabilities::Maximize as u32)
        .to_ne_bytes()
        .to_vec();
    for serial in 1..=3 {
        window
            .0
            .handle_toplevel_event(xdg_toplevel::Event::WmCapabilities {
                capabilities: maximize.clone(),
            });
        window
            .0
            .handle_xdg_surface_event(xdg_surface::Event::Configure { serial });
    }

    assert!(window.window_controls().maximize);
    assert_eq!(calls.get(), 2);
    assert_eq!(replacement_calls.get(), 1);
    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
}

#[test]
fn should_close_callback_can_reregister_itself() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let first_calls = Rc::new(Cell::new(0));
    let second_calls = Rc::new(Cell::new(0));
    let closed = Rc::new(Cell::new(false));

    window.on_close(Box::new({
        let closed = closed.clone();
        move || closed.set(true)
    }));
    window.on_should_close(Box::new({
        let window = Rc::downgrade(&window);
        let first_calls = first_calls.clone();
        let second_calls = second_calls.clone();
        move || {
            let count = first_calls.get() + 1;
            first_calls.set(count);
            if count == 2 {
                let window = window.upgrade().expect("window is alive");
                let second_calls = second_calls.clone();
                window.on_should_close(Box::new(move || {
                    second_calls.set(second_calls.get() + 1);
                    true
                }));
            }
            false
        }
    }));

    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
    assert_eq!(first_calls.get(), 1);
    assert!(!closed.get());

    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
    assert_eq!(first_calls.get(), 2);
    assert!(!closed.get());

    assert!(window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
    assert_eq!(first_calls.get(), 2);
    assert_eq!(second_calls.get(), 1);
    assert!(closed.get());
}

#[test]
fn close_callback_can_register_window_callbacks() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let close_calls = Rc::new(Cell::new(0));

    window.on_close(Box::new({
        let window = Rc::downgrade(&window);
        let close_calls = close_calls.clone();
        move || {
            close_calls.set(close_calls.get() + 1);
            window
                .upgrade()
                .expect("window is alive")
                .on_should_close(Box::new(|| false));
        }
    }));

    window.0.close();
    window.0.close();

    assert_eq!(close_calls.get(), 1);
    assert!(!window.0.handle_toplevel_event(xdg_toplevel::Event::Close));
}

#[test]
fn a_zero_dimension_of_a_configure_leaves_only_that_one_to_the_window() {
    let client = TestClient::connect();
    let window = client.open_window();
    window.set_client_inset(px(10.));
    let configure = |serial, width, height, states: &[xdg_toplevel::State]| {
        window
            .0
            .handle_toplevel_event(xdg_toplevel::Event::Configure {
                width,
                height,
                states: states
                    .iter()
                    .flat_map(|state| (*state as u32).to_ne_bytes())
                    .collect(),
            });
        window
            .0
            .handle_xdg_surface_event(xdg_surface::Event::Configure { serial });
        window.bounds().size
    };

    // A tiling compositor gives a new window its height and asks for a width.
    assert_eq!(configure(1, 0, 1000, &[]), size(px(800.), px(1020.)));
    assert_eq!(configure(2, 500, 0, &[]), size(px(520.), px(1020.)));

    let maximized = [xdg_toplevel::State::Maximized];
    assert_eq!(
        configure(3, 1920, 1080, &maximized),
        size(px(1920.), px(1080.))
    );
    assert_eq!(configure(4, 0, 700, &[]), size(px(520.), px(720.)));
    assert_eq!(configure(5, 0, 0, &[]), size(px(520.), px(720.)));
}

fn send_toplevel_configure(
    window: &WaylandWindow,
    width: i32,
    height: i32,
    states: &[xdg_toplevel::State],
    serial: u32,
) {
    let state_bytes: Vec<u8> = states
        .iter()
        .flat_map(|state| (*state as u32).to_ne_bytes())
        .collect();
    window
        .0
        .handle_toplevel_event(xdg_toplevel::Event::Configure {
            width,
            height,
            states: state_bytes,
        });
    window
        .0
        .handle_xdg_surface_event(xdg_surface::Event::Configure { serial });
}

fn ack_serials(client: &TestClient, xdg_surface: u32) -> Vec<u32> {
    client
        .requests(xdg_surface, xdg_surface::REQ_ACK_CONFIGURE_OPCODE)
        .into_iter()
        .map(|arguments| arguments[0])
        .collect()
}

fn last_ack(client: &TestClient, xdg_surface: u32) -> Option<u32> {
    client
        .last_request(xdg_surface, xdg_surface::REQ_ACK_CONFIGURE_OPCODE)
        .map(|arguments| arguments[0])
}

fn last_geometry(client: &TestClient, xdg_surface: u32) -> Option<Vec<u32>> {
    client.last_request(xdg_surface, xdg_surface::REQ_SET_WINDOW_GEOMETRY_OPCODE)
}

#[test]
fn throttled_resize_configure_applies_and_acks_on_next_frame() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let xdg_surface = window
        .0
        .xdg_surface()
        .expect("an xdg_surface")
        .id()
        .protocol_id();
    let observed_frames = Rc::new(RefCell::new(Vec::new()));

    window.on_request_frame(Box::new({
        let window = Rc::downgrade(&window);
        let observed_frames = observed_frames.clone();
        move |options| {
            let window = window.upgrade().expect("window is alive");
            observed_frames
                .borrow_mut()
                .push((window.content_size(), options.force_render));
        }
    }));

    send_toplevel_configure(&window, 800, 600, &[], 1);
    assert_eq!(window.content_size(), size(px(800.), px(600.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(1));
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 800, 600])
    );

    send_toplevel_configure(&window, 900, 700, &[xdg_toplevel::State::Resizing], 2);
    assert_eq!(window.content_size(), size(px(900.), px(700.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(2));
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 900, 700])
    );

    send_toplevel_configure(&window, 1000, 800, &[xdg_toplevel::State::Resizing], 3);
    assert_eq!(window.content_size(), size(px(900.), px(700.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(2));
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 900, 700])
    );

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(window.content_size(), size(px(1000.), px(800.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(3));
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 1000, 800])
    );
    assert_eq!(
        observed_frames.borrow().last().copied(),
        Some((size(px(1000.), px(800.)), true))
    );

    send_toplevel_configure(&window, 1050, 820, &[xdg_toplevel::State::Resizing], 4);
    send_toplevel_configure(&window, 1100, 840, &[xdg_toplevel::State::Resizing], 5);
    assert_eq!(window.content_size(), size(px(1000.), px(800.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(3));

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(window.content_size(), size(px(1100.), px(840.)));
    assert_eq!(ack_serials(&client, xdg_surface), vec![1, 2, 3, 5]);
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 1100, 840])
    );
}

#[test]
fn non_throttled_configure_cancels_deferred_resize_configure() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let xdg_surface = window
        .0
        .xdg_surface()
        .expect("an xdg_surface")
        .id()
        .protocol_id();

    send_toplevel_configure(&window, 800, 600, &[], 1);
    send_toplevel_configure(&window, 900, 700, &[xdg_toplevel::State::Resizing], 2);
    send_toplevel_configure(&window, 1000, 800, &[xdg_toplevel::State::Resizing], 3);
    assert_eq!(window.content_size(), size(px(900.), px(700.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(2));

    send_toplevel_configure(&window, 950, 750, &[xdg_toplevel::State::Activated], 4);
    assert_eq!(window.content_size(), size(px(950.), px(750.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(4));
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 950, 750])
    );

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert_eq!(window.content_size(), size(px(950.), px(750.)));
    assert_eq!(ack_serials(&client, xdg_surface), vec![1, 2, 4]);
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 950, 750])
    );
}

#[test]
fn throttled_resize_configure_defers_state_mutations_until_frame() {
    let client = TestClient::connect();
    let window = Rc::new(client.open_window());
    let xdg_surface = window
        .0
        .xdg_surface()
        .expect("an xdg_surface")
        .id()
        .protocol_id();

    send_toplevel_configure(&window, 800, 600, &[], 1);
    send_toplevel_configure(&window, 900, 700, &[xdg_toplevel::State::Resizing], 2);

    send_toplevel_configure(
        &window,
        950,
        750,
        &[
            xdg_toplevel::State::Resizing,
            xdg_toplevel::State::TiledLeft,
        ],
        3,
    );
    assert!(!window.is_maximized());
    assert_eq!(
        window.window_decorations(),
        Decorations::Client {
            tiling: Tiling::default(),
        }
    );
    assert_eq!(window.content_size(), size(px(900.), px(700.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(2));

    send_toplevel_configure(
        &window,
        1000,
        800,
        &[
            xdg_toplevel::State::Resizing,
            xdg_toplevel::State::Maximized,
        ],
        4,
    );
    assert!(!window.is_maximized());
    assert_eq!(
        window.window_decorations(),
        Decorations::Client {
            tiling: Tiling::default(),
        }
    );
    assert_eq!(window.content_size(), size(px(900.), px(700.)));
    assert_eq!(last_ack(&client, xdg_surface), Some(2));

    window.0.frame(None, FrameRequestSource::NativeCallback);
    assert!(window.is_maximized());
    assert_eq!(
        window.window_decorations(),
        Decorations::Client {
            tiling: Tiling::tiled(),
        }
    );
    assert_eq!(window.content_size(), size(px(1000.), px(800.)));
    assert_eq!(ack_serials(&client, xdg_surface), vec![1, 2, 4]);
    assert_eq!(
        last_geometry(&client, xdg_surface),
        Some(vec![0, 0, 1000, 800])
    );
}

fn key_down(key: &str) -> PlatformInput {
    PlatformInput::KeyDown(KeyDownEvent {
        keystroke: Keystroke {
            key: key.into(),
            key_char: Some(key.into()),
            ..Default::default()
        },
        is_held: false,
        prefer_character_input: false,
    })
}

/// Runs `on_call` once, at the first call of any method.
struct ReplacedInputHandler {
    on_call: Option<Box<dyn FnOnce()>>,
}

impl ReplacedInputHandler {
    fn called(&mut self) {
        if let Some(on_call) = self.on_call.take() {
            on_call();
        }
    }
}

impl InputHandler for ReplacedInputHandler {
    fn accepts_text_input(&mut self, _: &mut Window, _: &mut App) -> bool {
        self.called();
        true
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        self.called();
        None
    }

    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        self.called();
        None
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        self.called();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }
}

#[gpui::test]
fn input_handler_calls_keep_a_replacement(cx: &mut TestAppContext) {
    let test_window = cx.add_window(|_, _| Empty);
    let mut handler = |on_call: Option<Box<dyn FnOnce()>>| {
        test_window
            .update(cx, |_, window, cx| {
                PlatformInputHandler::new(
                    window.to_async(cx),
                    Box::new(ReplacedInputHandler { on_call }),
                )
            })
            .unwrap()
    };
    let client = TestClient::connect();
    let cases: [(&str, fn(&WaylandWindowStatePtr)); 7] = [
        ("key", |window| window.handle_input(key_down("a"))),
        ("input method", |window| {
            window.handle_ime(ImeInput::InsertText("a".into()))
        }),
        ("accepts_ime", |window| {
            window.accepts_ime();
        }),
        ("surrounding_text", |window| {
            window.surrounding_text();
        }),
        ("is_marked", |window| {
            window.is_marked();
        }),
        ("get_ime_area", |window| {
            window.get_ime_area();
        }),
        ("update_ime_enabled", |window| {
            window.set_focused(true);
            window.update_ime_enabled();
        }),
    ];

    let mut overwritten = Vec::new();
    for (name, call) in cases {
        let mut window = client.open_window();
        let state = Rc::downgrade(&window.0.state);
        let replaced = Rc::new(Cell::new(false));
        let replacement_called = Rc::new(Cell::new(false));
        let replacement = handler(Some(Box::new({
            let replacement_called = replacement_called.clone();
            move || replacement_called.set(true)
        })));
        window.set_input_handler(handler(Some(Box::new({
            let replaced = replaced.clone();
            move || {
                state.upgrade().unwrap().borrow_mut().input_handler = Some(replacement);
                replaced.set(true);
            }
        }))));

        call(&window.0);
        assert!(replaced.get(), "{name} did not call the handler");
        window.0.handle_input(key_down("b"));
        if !replacement_called.get() {
            overwritten.push(name);
        }
    }
    assert!(overwritten.is_empty(), "{overwritten:?}");
}
