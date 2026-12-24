//! The clipboard together with another program on a private X server.

use super::*;
use gpui::{ClipboardEntry, ExternalPaths};
use std::{
    path::{Path, PathBuf},
    thread,
};

/// The tests share the selection of one display.
static SELECTION: Mutex<()> = Mutex::new(());

/// Another program with a window.
struct Program {
    conn: RustConnection,
    window: u32,
}

impl Program {
    fn new() -> Self {
        let XContext { conn, win_id, .. } = XContext::new(&display()).unwrap();
        Self {
            conn,
            window: win_id,
        }
    }

    fn atom(&self, name: &str) -> Atom {
        let cookie = self.conn.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    /// Selects or copies something that others can paste.
    fn take(&self, selection: Atom) {
        self.conn
            .set_selection_owner(self.window, selection, Time::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
    }

    /// The next request for the selection.
    fn request(&self) -> SelectionRequestEvent {
        loop {
            if let Event::SelectionRequest(request) = self.conn.wait_for_event().unwrap() {
                return request;
            }
        }
    }

    /// Writes the answer, whose elements are bytes or atoms.
    fn answer(&self, request: &SelectionRequestEvent, kind: Atom, format: u8, value: &[u8]) {
        let (requestor, property) = (request.requestor, request.property);
        let length = value.len() as u32 / u32::from(format / 8);
        self.conn
            .change_property(
                PropMode::REPLACE,
                requestor,
                property,
                kind,
                format,
                length,
                value,
            )
            .unwrap();
        let notification = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor,
            selection: request.selection,
            target: request.target,
            property,
        };
        // Wait for the server, so that a program that quits now can't take its answer along.
        self.conn
            .send_event(false, requestor, EventMask::NO_EVENT, notification)
            .unwrap()
            .check()
            .unwrap();
    }

    /// Answers the next request with the only target of the selection.
    fn offer(&self, target: &str) {
        let request = self.request();
        assert_eq!(request.target, self.atom("TARGETS"));
        let value = self.atom(target).to_ne_bytes();
        self.answer(&request, AtomEnum::ATOM.into(), 32, &value);
    }
}

fn display() -> String {
    let display = std::env::var("DISPLAY").unwrap();
    // The tests replace what the user has selected.
    assert_eq!(
        std::env::var("GPUI_TEST_ISOLATED_DISPLAY").unwrap(),
        display
    );
    display
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_copy_takes_the_selection_together_with_its_data() {
    let _selection = SELECTION.lock();
    let clipboard = Clipboard::new(&display()).unwrap();
    let item = ClipboardItem::new_string("new".into());
    // Another program selects something. The primary selection needs no app.
    let other = XContext::new(&display()).unwrap();
    let atom = AtomEnum::PRIMARY.into();
    let select = other
        .conn
        .set_selection_owner(other.win_id, atom, Time::CURRENT_TIME);
    select.unwrap().check().unwrap();
    assert!(!clipboard.is_owner(ClipboardKind::Primary));
    thread::scope(|scope| {
        // The previous copy is still being read for another program.
        let data = &clipboard.inner.primary.data;
        let previous = data.read();
        let copy = scope.spawn(|| {
            let copied = clipboard.set(&item, ClipboardKind::Primary, WaitConfig::None);
            copied.unwrap();
        });
        // No one else can read once the copy waits to write.
        while data.try_read().is_some() {
            thread::yield_now();
        }
        assert!(
            !clipboard.is_owner(ClipboardKind::Primary),
            "another program would get the previous copy"
        );
        drop(previous);
        copy.join().unwrap();
    });
    assert!(clipboard.is_owner(ClipboardKind::Primary));
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_offers_copied_files_to_other_programs() {
    let _selection = SELECTION.lock();
    let [app, other] = [(); 2].map(|()| Clipboard::new(&display()).unwrap());
    let paths = ["/tmp/one.txt", "/tmp/two words.txt"].map(PathBuf::from);
    let files = ClipboardEntry::ExternalPaths(ExternalPaths(paths.into_iter().collect()));
    let copy = |item: ClipboardItem, selection| {
        app.set(&item, selection, WaitConfig::None).unwrap();
    };
    let reader = XContext::new(&display()).unwrap();
    let read = |selection, target: &str| {
        let target = reader.conn.intern_atom(false, target.as_bytes());
        let target = target.unwrap().reply().unwrap().atom;
        let deadline = Instant::now() + LONG_TIMEOUT_DUR;
        let data = other
            .inner
            .read_single(&reader, selection, target, deadline)
            .ok()?;
        Some(String::from_utf8(data.bytes).unwrap())
    };

    copy(files.clone().into(), ClipboardKind::Standard);
    for (target, expected) in [
        (
            "text/uri-list",
            "file:///tmp/one.txt\r\nfile:///tmp/two%20words.txt\r\n",
        ),
        (
            "x-special/gnome-copied-files",
            "copy\nfile:///tmp/one.txt\nfile:///tmp/two%20words.txt",
        ),
        ("UTF8_STRING", "/tmp/one.txt\n/tmp/two words.txt"),
    ] {
        let data = read(ClipboardKind::Standard, target);
        assert_eq!(data.as_deref(), Some(expected), "{target}");
    }
    // Pasting in the same application gives the files, too.
    for clipboard in [&app, &other] {
        let item = clipboard.get_any(ClipboardKind::Standard, &Default::default());
        assert_eq!(item.unwrap().entries().first(), Some(&files));
    }

    // A selection is only text.
    copy(files.into(), ClipboardKind::Primary);
    assert_eq!(read(ClipboardKind::Primary, "text/uri-list"), None);
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_paste_does_not_wait_for_a_program_that_quit() {
    let _selection = SELECTION.lock();
    let clipboard = Clipboard::new(&display()).unwrap();
    for offered in [None, Some("UTF8_STRING"), Some("text/uri-list")] {
        let program = Program::new();
        program.take(clipboard.inner.atoms.CLIPBOARD);
        let owner = thread::spawn(move || {
            if let Some(target) = offered {
                program.offer(target);
            }
            program.request();
        });
        let start = Instant::now();
        let preferences = ClipboardImagePreferences::new(&[]);
        let pasted = clipboard.get_any(ClipboardKind::Standard, &preferences);
        assert!(pasted.is_err(), "{offered:?}: {pasted:?}");
        let waited = start.elapsed();
        assert!(waited < LONG_TIMEOUT_DUR / 2, "{offered:?}: {waited:?}");
        owner.join().unwrap();
    }
}

/// Pastes from a clipboard manager that takes over from a program after it named its target.
fn paste_after_takeover(
    clipboard: &Clipboard,
    kind: ClipboardKind,
    target: &'static str,
    value: &'static [u8],
) -> ClipboardItem {
    let selection = clipboard.inner.atom_of(kind);
    let (program, manager) = (Program::new(), Program::new());
    program.take(selection);
    let events = x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
        .event_mask(EventMask::STRUCTURE_NOTIFY);
    manager
        .conn
        .change_window_attributes(program.window, &events)
        .unwrap()
        .check()
        .unwrap();
    let owners = thread::spawn(move || {
        let targets = program.request();
        manager.take(selection);
        let offered = program.atom(target).to_ne_bytes();
        program.answer(&targets, AtomEnum::ATOM.into(), 32, &offered);
        drop(program);

        // The paste hears of the end of the program before it gets its data.
        let (mut request, mut program_quit) = (None, false);
        while request.is_none() || !program_quit {
            match manager.conn.wait_for_event().unwrap() {
                Event::SelectionRequest(event) => request = Some(event),
                Event::DestroyNotify(_) => program_quit = true,
                _ => {}
            }
        }
        manager.answer(&request.unwrap(), manager.atom(target), 8, value);
    });
    let preferences = ClipboardImagePreferences::new(&[]);
    let item = clipboard.get_any(kind, &preferences).unwrap();
    owners.join().unwrap();
    item
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_paste_from_a_program_that_took_the_selection_over() {
    let _selection = SELECTION.lock();
    let clipboard = Clipboard::new(&display()).unwrap();
    let text = paste_after_takeover(&clipboard, ClipboardKind::Primary, "UTF8_STRING", b"saved");
    assert_eq!(text.text().as_deref(), Some("saved"));

    let uri = b"file:///tmp/saved\r\n";
    let files = paste_after_takeover(&clipboard, ClipboardKind::Standard, "text/uri-list", uri);
    let [ClipboardEntry::ExternalPaths(paths)] = files.entries() else {
        panic!("expected files, got {files:?}");
    };
    assert_eq!(paths.paths(), [Path::new("/tmp/saved")]);
}
