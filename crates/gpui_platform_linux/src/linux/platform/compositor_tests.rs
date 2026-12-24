//! Tests with a small Wayland compositor that speaks the wire protocol, without a display server.
use super::LinuxPlatform;
use crate::linux::{DisplayConnection, LinuxCommon, WaylandConnection};
use gpui::{
    App, Bounds, Empty, GraphicalEnvironment, InputHandler, Pixels, Platform as _,
    PlatformInputHandler, PlatformWindow, Point, TestAppContext, UTF16Selection, Window,
    WindowBounds, WindowHandle, WindowKind, WindowParams, WindowingModes, px, size,
};
use std::{
    any::Any,
    cell::RefCell,
    fs,
    io::{Read as _, Write as _},
    ops::Range,
    os::unix::{fs::PermissionsExt as _, net::UnixStream},
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};
use wayland_client::protocol::{wl_display, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm};
use wayland_protocols::{
    wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3},
    xdg::{
        activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1},
        shell::client::xdg_wm_base,
    },
};

const DISPLAY: u32 = 1;

/// Its arguments are the words of the message, so a string takes several of them.
struct Request {
    object: u32,
    opcode: u16,
    arguments: Vec<u32>,
}

/// The compositor announces globals, answers round trips and writes every request down. The rest is
/// up to the test, which also decides when the client handles its events.
struct Compositor {
    event_loop: calloop::EventLoop<'static, ()>,
    socket: UnixStream,
    globals: Vec<(&'static str, u32)>,
    requests: Arc<Mutex<Vec<Request>>>,
    pings: u32,
}

/// Is set in the process of a single test.
const CHILD: &str = "GPUI_TEST_CHILD";

/// Runs a test again in a process of its own, and returns whether this is that process. NVIDIA's
/// Vulkan driver can crash when two threads of a process open windows at the same time.
fn is_own_process(test: &str, configure: impl FnOnce(&mut std::process::Command)) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let mut command = gpui_util::new_std_command(std::env::current_exe().unwrap());
    command
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(CHILD, "1");
    configure(&mut command);
    #[expect(
        clippy::disallowed_methods,
        reason = "the test has nothing else to do while its process runs"
    )]
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let passed = output.status.success() && stdout.contains("1 passed");
    assert!(passed, "{}\n{stdout}\n{stderr}", output.status);
    false
}

impl Compositor {
    /// Connects a client to a compositor that has these globals beside the ones that every window
    /// needs.
    fn start(
        event_loop: calloop::EventLoop<'static, ()>,
        common: Rc<RefCell<LinuxCommon>>,
        more_globals: &[(&'static str, u32)],
    ) -> (Self, WaylandConnection) {
        let mut globals = vec![
            ("wl_compositor", 6),
            ("wl_shm", 1),
            ("wl_seat", 7),
            ("wl_output", 4),
            ("xdg_wm_base", 6),
        ];
        globals.extend(more_globals);
        let (client, socket) = UnixStream::pair().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        std::thread::spawn({
            let (socket, globals) = (socket.try_clone().unwrap(), globals.clone());
            let requests = requests.clone();
            move || serve(socket, &globals, &requests)
        });
        let environment = GraphicalEnvironment::default();
        let handle = event_loop.handle();
        let client =
            WaylandConnection::attach(handle, common, &environment, Some(client), None).unwrap();
        let compositor = Self {
            event_loop,
            socket,
            globals,
            requests,
            pings: 0,
        };
        (compositor, client)
    }

    fn requests(&mut self, object: u32, opcode: u16) -> Vec<Vec<u32>> {
        self.wait_for_requests();
        self.recorded(object, opcode)
    }

    fn recorded(&self, object: u32, opcode: u16) -> Vec<Vec<u32>> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| (request.object, request.opcode) == (object, opcode))
            .map(|request| request.arguments.clone())
            .collect()
    }

    /// The client answers a ping after everything that it has asked for.
    fn wait_for_requests(&mut self) {
        self.pings += 1;
        let (wm_base, ping) = (self.bound("xdg_wm_base"), [self.pings]);
        self.emit(wm_base, xdg_wm_base::EVT_PING_OPCODE, &ping);
        for _ in 0..500 {
            let pongs = self.recorded(wm_base, xdg_wm_base::REQ_PONG_OPCODE);
            if pongs.last().is_some_and(|pong| *pong == ping) {
                return;
            }
            self.event_loop
                .dispatch(Duration::from_millis(10), &mut ())
                .unwrap();
        }
        panic!("timed out waiting for the client");
    }

    fn last_request(&mut self, object: u32, opcode: u16) -> Vec<u32> {
        self.requests(object, opcode).pop().unwrap()
    }

    /// The client's object for a global.
    fn bound(&self, interface: &str) -> u32 {
        let name = self.globals.iter().position(|global| global.0 == interface);
        let name = name.unwrap() as u32;
        let registry = self.recorded(DISPLAY, wl_display::REQ_GET_REGISTRY_OPCODE)[0][0];
        let binds = self.recorded(registry, wl_registry::REQ_BIND_OPCODE);
        let bind = binds.iter().find(|arguments| arguments[0] == name);
        *bind.unwrap().last().unwrap()
    }

    /// The surface of each window, in the order in which they were opened.
    fn surfaces(&mut self) -> Vec<u32> {
        let wm_base = self.bound("xdg_wm_base");
        self.requests(wm_base, xdg_wm_base::REQ_GET_XDG_SURFACE_OPCODE)
            .iter()
            .map(|arguments| arguments[1])
            .collect()
    }

    /// Sends an event and lets the client handle it.
    fn emit(&mut self, object: u32, opcode: u16, arguments: &[u32]) {
        send(&mut self.socket, object, opcode, arguments).unwrap();
        self.event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
    }
}

/// Keeps the parts of a client without an app, which a test doesn't use.
fn connect(more_globals: &[(&'static str, u32)]) -> (Compositor, WaylandConnection, Box<dyn Any>) {
    let event_loop = calloop::EventLoop::try_new().unwrap();
    let (common, main, power) = LinuxCommon::new(event_loop.get_signal());
    let common = Rc::new(RefCell::new(common));
    let (compositor, client) = Compositor::start(event_loop, common, more_globals);
    (compositor, client, Box::new((main, power)))
}

fn open_window(client: &WaylandConnection, id: u64, kind: WindowKind) -> Box<dyn PlatformWindow> {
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
    let handle = WindowHandle::<Empty>::new(id.into());
    client.open_window(handle.into(), params).unwrap()
}

fn serve(
    mut socket: UnixStream,
    globals: &[(&str, u32)],
    requests: &Mutex<Vec<Request>>,
) -> std::io::Result<()> {
    let mut registries = Vec::new();
    loop {
        let mut header = [0; 8];
        socket.read_exact(&mut header)?;
        let [object, size_and_opcode] = [&header[..4], &header[4..]].map(word);
        let mut arguments = vec![0; (size_and_opcode >> 16) as usize - header.len()];
        socket.read_exact(&mut arguments)?;
        let arguments: Vec<u32> = arguments.chunks_exact(4).map(word).collect();
        let opcode = size_and_opcode as u16;
        // The client may go on as soon as it gets an answer.
        requests.lock().unwrap().push(Request {
            object,
            opcode,
            arguments: arguments.clone(),
        });
        match (object, opcode) {
            (DISPLAY, wl_display::REQ_SYNC_OPCODE) => send(&mut socket, arguments[0], 0, &[0])?,
            (DISPLAY, wl_display::REQ_GET_REGISTRY_OPCODE) => {
                registries.push(arguments[0]);
                for (name, (interface, version)) in globals.iter().enumerate() {
                    let mut global = vec![name as u32];
                    global.extend(string_arguments(interface));
                    global.push(*version);
                    send(&mut socket, arguments[0], 0, &global)?;
                }
            }
            (registry, wl_registry::REQ_BIND_OPCODE)
                if registries.contains(&registry)
                    && globals[arguments[0] as usize].0 == "wl_shm" =>
            {
                let shm = arguments[arguments.len() - 1];
                for format in [wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888] {
                    let format = [format.into()];
                    send(&mut socket, shm, wl_shm::EVT_FORMAT_OPCODE, &format)?;
                }
            }
            _ => {}
        }
    }
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// A string is its length, with a zero byte at the end, and its bytes.
fn string_arguments(text: &str) -> Vec<u32> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize((text.len() + 1).next_multiple_of(4), 0);
    let mut arguments = vec![text.len() as u32 + 1];
    arguments.extend(bytes.chunks_exact(4).map(word));
    arguments
}

fn send(
    socket: &mut UnixStream,
    object: u32,
    opcode: u16,
    arguments: &[u32],
) -> std::io::Result<()> {
    let size = 8 + arguments.len() as u32 * 4;
    let mut message = vec![object, size << 16 | u32::from(opcode)];
    message.extend(arguments);
    let message: Vec<u8> = message.iter().flat_map(|word| word.to_ne_bytes()).collect();
    socket.write_all(&message)
}

/// Collects the text that it is given.
struct TextField(Rc<RefCell<String>>);

impl InputHandler for TextField {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        None
    }

    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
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
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        self.0.borrow_mut().push_str(text);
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

// GNOME ends the composition of a window that loses the focus, and sends its text in between the
// events for the keyboard and those for the text input.
#[gpui::test]
fn composed_text_stays_in_its_window(cx: &mut TestAppContext) {
    if !is_own_process("composed_text_stays_in_its_window", |_| {}) {
        return;
    }
    let (mut compositor, client, _unused) = connect(&[("zwp_text_input_manager_v3", 1)]);
    let mut open_field = |id| {
        let mut window = open_window(&client, id, WindowKind::Normal);
        let text = Rc::<RefCell<String>>::default();
        let field = Box::new(TextField(text.clone()));
        let handler = cx.add_window(|_, _| Empty).update(cx, |_, window, cx| {
            PlatformInputHandler::new(window.to_async(cx), field)
        });
        window.set_input_handler(handler.unwrap());
        (window, text)
    };
    let (_first, first_text) = open_field(1);
    let (_second, second_text) = open_field(2);
    let surfaces = compositor.surfaces();

    let (seat, manager) = (
        compositor.bound("wl_seat"),
        compositor.bound("zwp_text_input_manager_v3"),
    );
    let capabilities = [wl_seat::Capability::Keyboard.bits()];
    compositor.emit(seat, wl_seat::EVT_CAPABILITIES_OPCODE, &capabilities);
    let keyboard = compositor.last_request(seat, wl_seat::REQ_GET_KEYBOARD_OPCODE)[0];
    let get_text_input = zwp_text_input_manager_v3::REQ_GET_TEXT_INPUT_OPCODE;
    let text_input = compositor.last_request(manager, get_text_input)[0];

    // No pressed keys.
    let enter = |surface: u32| [1, surface, 0];
    compositor.emit(keyboard, wl_keyboard::EVT_ENTER_OPCODE, &enter(surfaces[0]));
    let (enters, leaves) = (
        zwp_text_input_v3::EVT_ENTER_OPCODE,
        zwp_text_input_v3::EVT_LEAVE_OPCODE,
    );
    compositor.emit(text_input, enters, &surfaces[..1]);
    let commit = |compositor: &mut Compositor, text: &str| {
        let commits = compositor.requests(text_input, zwp_text_input_v3::REQ_COMMIT_OPCODE);
        let commit_string = zwp_text_input_v3::EVT_COMMIT_STRING_OPCODE;
        compositor.emit(text_input, commit_string, &string_arguments(text));
        let done = [commits.len() as u32];
        compositor.emit(text_input, zwp_text_input_v3::EVT_DONE_OPCODE, &done);
        [first_text.take(), second_text.take()]
    };
    assert_eq!(commit(&mut compositor, "한"), ["한", ""]);

    // The other window of the app gets the keyboard, and then the text input.
    let leave = |surface: u32| [2, surface];
    compositor.emit(keyboard, wl_keyboard::EVT_LEAVE_OPCODE, &leave(surfaces[0]));
    compositor.emit(keyboard, wl_keyboard::EVT_ENTER_OPCODE, &enter(surfaces[1]));
    assert_eq!(commit(&mut compositor, "글"), ["글", ""]);
    compositor.emit(text_input, leaves, &surfaces[..1]);
    compositor.emit(text_input, enters, &surfaces[1..]);
    assert_eq!(commit(&mut compositor, "안"), ["", "안"]);

    // A window of another app gets the keyboard.
    compositor.emit(keyboard, wl_keyboard::EVT_LEAVE_OPCODE, &leave(surfaces[1]));
    assert_eq!(commit(&mut compositor, "녕"), ["", "녕"]);
}

/// Names the file in which the launcher of the test's process notes what it got.
const OPENED: &str = "GPUI_TEST_OPENED_FILE";

#[test]
fn a_program_that_opens_a_file_can_take_the_focus() {
    opened_program_can_take_the_focus("xdg-open", "a_program_that_opens_a_file_can_take_the_focus");
}

#[test]
fn a_program_that_opens_a_file_without_xdg_open_can_take_the_focus() {
    opened_program_can_take_the_focus(
        "gio",
        "a_program_that_opens_a_file_without_xdg_open_can_take_the_focus",
    );
}

/// Opens files where `launcher` is the only program. Launchers are found in the environment, so
/// the process of each test has its own.
fn opened_program_can_take_the_focus(launcher: &str, test: &str) {
    if let Some(opened) = std::env::var_os(OPENED) {
        open_files(Path::new(&opened));
        return;
    }
    let directory =
        std::env::temp_dir().join(format!("gpui-focus-{launcher}-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let script = format!(
        "#!/bin/sh\nfor file; do :; done\n\
         printf '%s %s' \"$XDG_ACTIVATION_TOKEN\" \"$file\" >\"${OPENED}.part\"\n\
         /bin/mv \"${OPENED}.part\" \"${OPENED}\"\n"
    );
    let launcher = directory.join(launcher);
    fs::write(&launcher, script).unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
    is_own_process(test, |command| {
        command
            .env(OPENED, directory.join("opened"))
            .env("PATH", &directory);
    });
    fs::remove_dir_all(&directory).unwrap();
}

fn open_files(opened: &Path) {
    let platform = LinuxPlatform::new(WindowingModes::HEADLESS);
    let event_loop = platform.event_loop.take().unwrap();
    let common = platform.common.clone();
    let globals = [("xdg_activation_v1", 1)];
    let (mut compositor, client) = Compositor::start(event_loop, common, &globals);
    let _window = open_window(&client, 1, WindowKind::Normal);
    let surface = compositor.surfaces()[0];
    platform
        .connection
        .replace(DisplayConnection::Wayland(client));
    let launched = |compositor: &mut Compositor| {
        for _ in 0..1500 {
            if let Ok(launched) = fs::read_to_string(opened) {
                fs::remove_file(opened).unwrap();
                return launched;
            }
            compositor
                .event_loop
                .dispatch(Duration::from_millis(10), &mut ())
                .unwrap();
        }
        panic!("timed out waiting for the launcher");
    };

    // Without a press, there is no token to ask for.
    platform.open_with_system(Path::new("log.txt"));
    assert_eq!(launched(&mut compositor), " log.txt");

    let (seat, activation) = (
        compositor.bound("wl_seat"),
        compositor.bound("xdg_activation_v1"),
    );
    let capabilities = [wl_seat::Capability::Pointer.bits()];
    compositor.emit(seat, wl_seat::EVT_CAPABILITIES_OPCODE, &capabilities);
    let pointer = compositor.last_request(seat, wl_seat::REQ_GET_POINTER_OPCODE)[0];
    let enter = [1, surface, 30 << 8, 40 << 8];
    compositor.emit(pointer, wl_pointer::EVT_ENTER_OPCODE, &enter);
    let press = [2, 0, 0x110, wl_pointer::ButtonState::Pressed.into()];
    compositor.emit(pointer, wl_pointer::EVT_BUTTON_OPCODE, &press);
    platform.open_with_system(Path::new("report.pdf"));
    let get_token = xdg_activation_v1::REQ_GET_ACTIVATION_TOKEN_OPCODE;
    let token = compositor.last_request(activation, get_token)[0];
    for (opcode, arguments) in [
        (
            xdg_activation_token_v1::REQ_SET_SERIAL_OPCODE,
            vec![2, seat],
        ),
        (
            xdg_activation_token_v1::REQ_SET_SURFACE_OPCODE,
            vec![surface],
        ),
        (xdg_activation_token_v1::REQ_COMMIT_OPCODE, vec![]),
    ] {
        assert_eq!(compositor.requests(token, opcode), [arguments]);
    }
    let done = string_arguments("focus");
    compositor.emit(token, xdg_activation_token_v1::EVT_DONE_OPCODE, &done);
    assert_eq!(launched(&mut compositor), "focus report.pdf");
}
