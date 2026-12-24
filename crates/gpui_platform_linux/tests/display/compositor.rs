use std::{
    collections::HashMap,
    io::{self, Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering},
    },
};

/// A Wayland compositor for one window. It shows nothing and leaves configuring the window after
/// its first commit to the test.
pub(crate) struct Compositor {
    socket_path: PathBuf,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    socket: Option<UnixStream>,
    interfaces: HashMap<u32, &'static str>,
    window: WindowObjects,
    was_committed: bool,
    attached_buffer: u32,
    requests: Vec<Request>,
}

#[derive(Clone, Copy, Default)]
struct WindowObjects {
    surface: u32,
    xdg_surface: u32,
    toplevel: u32,
}

/// What the app asked for its window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Request {
    /// A picture of the window, which makes it visible.
    ShowBuffer,
    MaxSize(i32, i32),
    MinSize(i32, i32),
    Fullscreen,
}

#[derive(Clone, Copy)]
#[repr(u32)]
pub(crate) enum WindowState {
    Maximized = 1,
    Fullscreen = 2,
    TiledLeft = 5,
}

const GLOBALS: [(&str, u32); 5] = [
    ("wl_compositor", 6),
    ("wl_shm", 1),
    ("wl_seat", 7),
    ("wl_output", 4),
    ("xdg_wm_base", 6),
];

const DISPLAY: u32 = 1;

impl Compositor {
    pub(crate) fn start() -> Self {
        static NEXT_ID: AtomicU32 = AtomicU32::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("gpui-test-wayland-{}-{id}", std::process::id());
        let socket_path = std::env::temp_dir().join(name);
        let listener = UnixListener::bind(&socket_path).expect("a socket for the compositor");
        let state = Arc::new(Mutex::new(State::default()));
        std::thread::spawn({
            let state = state.clone();
            move || {
                let socket = listener.accept()?.0;
                serve(socket, &state)
            }
        });
        Self { socket_path, state }
    }

    pub(crate) fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("the compositor works")
    }

    /// Gives the window a size, or lets it choose one, and tells it its states.
    pub(crate) fn configure(&self, size: Option<(u32, u32)>, states: &[WindowState]) {
        let (width, height) = size.unwrap_or_default();
        let states = states.iter().map(|state| *state as u32);
        let states = states.collect::<Vec<_>>();
        let mut arguments = vec![width, height, states.len() as u32 * 4];
        arguments.extend(states);
        let mut state = self.state();
        let window = state.window;
        state.send(window.toplevel, 0, &arguments).unwrap();
        state.send(window.xdg_surface, 0, &[1]).unwrap();
    }

    /// The requests since the last call.
    pub(crate) fn take_requests(&self) -> Vec<Request> {
        std::mem::take(&mut self.state().requests)
    }

    pub(crate) fn requests(&self) -> Vec<Request> {
        self.state().requests.clone()
    }

    /// The smallest and the largest size that the app allowed for the window.
    pub(crate) fn size_limits(&self) -> [Option<(i32, i32)>; 2] {
        let requests = self.requests();
        let last =
            |size_of: fn(&Request) -> Option<(i32, i32)>| requests.iter().rev().find_map(size_of);
        [
            last(|request| match *request {
                Request::MinSize(width, height) => Some((width, height)),
                _ => None,
            }),
            last(|request| match *request {
                Request::MaxSize(width, height) => Some((width, height)),
                _ => None,
            }),
        ]
    }

    pub(crate) fn is_window_visible(&self) -> bool {
        self.requests().contains(&Request::ShowBuffer)
    }

    pub(crate) fn has_window_committed(&self) -> bool {
        self.state().was_committed
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        std::fs::remove_file(&self.socket_path).ok();
    }
}

fn serve(mut socket: UnixStream, state: &Mutex<State>) -> io::Result<()> {
    state.lock().unwrap().socket = Some(socket.try_clone()?);
    loop {
        // File descriptors that come with a request are dropped by plain reads.
        let object = read_word(&mut socket)?;
        let size_and_opcode = read_word(&mut socket)?;
        let mut arguments = vec![0; (size_and_opcode >> 16) as usize - 8];
        socket.read_exact(&mut arguments)?;
        let arguments = arguments
            .chunks_exact(4)
            .map(|word| u32::from_ne_bytes([word[0], word[1], word[2], word[3]]))
            .collect::<Vec<_>>();
        let opcode = size_and_opcode & 0xffff;
        state.lock().unwrap().handle(object, opcode, &arguments)?;
    }
}

impl State {
    fn handle(&mut self, object: u32, opcode: u32, arguments: &[u32]) -> io::Result<()> {
        if object == DISPLAY {
            let new_object = arguments[0];
            if opcode == 0 {
                return self.finish_callback(new_object);
            }
            self.interfaces.insert(new_object, "wl_registry");
            for (name, (interface, version)) in GLOBALS.into_iter().enumerate() {
                let mut global = vec![name as u32];
                global.extend(words_of(interface));
                global.push(version);
                self.send(new_object, 0, &global)?;
            }
            return Ok(());
        }
        let Some(&interface) = self.interfaces.get(&object) else {
            return Ok(());
        };
        let (first, last) = (arguments.first().copied(), arguments.last().copied());
        let (first, last) = (first.unwrap_or_default(), last.unwrap_or_default());
        match (interface, opcode) {
            ("wl_registry", 0) => {
                let interface = GLOBALS[first as usize].0;
                self.interfaces.insert(last, interface);
                match interface {
                    // The two formats that every compositor has.
                    "wl_shm" => {
                        self.send(last, 0, &[0])?;
                        self.send(last, 0, &[1])?;
                    }
                    "wl_output" => {
                        let mut geometry = vec![0, 0, 0, 0, 0];
                        geometry.extend(words_of("test"));
                        geometry.extend(words_of("test"));
                        geometry.push(0);
                        self.send(last, 0, &geometry)?;
                        self.send(last, 1, &[1, 1920, 1080, 60_000])?;
                        self.send(last, 3, &[1])?;
                        self.send(last, 2, &[])?;
                    }
                    _ => {}
                }
            }
            ("wl_compositor", 0) => {
                self.interfaces.insert(first, "wl_surface");
            }
            ("wl_shm", 0) => {
                self.interfaces.insert(first, "wl_shm_pool");
            }
            ("wl_surface", 1) => self.attached_buffer = first,
            ("wl_surface", 3) => return self.finish_callback(first),
            ("wl_surface", 6) => return self.commit(object),
            ("xdg_wm_base", 2) => {
                self.interfaces.insert(first, "xdg_surface");
                self.window.surface = last;
                self.window.xdg_surface = first;
            }
            ("xdg_surface", 1) => {
                self.interfaces.insert(first, "xdg_toplevel");
                self.window.toplevel = first;
            }
            ("xdg_toplevel", 7) => {
                let request = Request::MaxSize(first as i32, last as i32);
                self.requests.push(request);
            }
            ("xdg_toplevel", 8) => {
                let request = Request::MinSize(first as i32, last as i32);
                self.requests.push(request);
            }
            ("xdg_toplevel", 11) => self.requests.push(Request::Fullscreen),
            _ => {}
        }
        Ok(())
    }

    fn commit(&mut self, surface: u32) -> io::Result<()> {
        let buffer = std::mem::take(&mut self.attached_buffer);
        if surface == self.window.surface {
            self.was_committed = true;
            if buffer != 0 {
                self.requests.push(Request::ShowBuffer);
            }
        }
        if buffer != 0 {
            self.send(buffer, 0, &[])?;
        }
        Ok(())
    }

    fn finish_callback(&mut self, callback: u32) -> io::Result<()> {
        self.send(callback, 0, &[0])?;
        self.send(DISPLAY, 1, &[callback])
    }

    fn send(&mut self, object: u32, opcode: u32, arguments: &[u32]) -> io::Result<()> {
        let size = (arguments.len() as u32 + 2) * 4;
        let message = [object, (size << 16) | opcode]
            .iter()
            .chain(arguments)
            .flat_map(|word| word.to_ne_bytes())
            .collect::<Vec<_>>();
        self.socket
            .as_mut()
            .expect("a client is connected")
            .write_all(&message)
    }
}

/// A string in a message: its length with the final NUL, then its bytes padded to whole words.
fn words_of(text: &str) -> Vec<u32> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    let mut words = vec![bytes.len() as u32];
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    let text = bytes.chunks_exact(4);
    words.extend(text.map(|word| u32::from_ne_bytes([word[0], word[1], word[2], word[3]])));
    words
}

fn read_word(socket: &mut UnixStream) -> io::Result<u32> {
    let mut word = [0; 4];
    socket.read_exact(&mut word)?;
    Ok(u32::from_ne_bytes(word))
}
