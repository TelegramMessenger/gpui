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

#[test]
#[ignore = "requires a private display"]
fn isolated_display_invalid_utf8_is_unavailable_but_the_same_string_bytes_are_valid() {
    let _selection = SELECTION.lock();
    let reader = Inner::new(&display()).unwrap();
    let requestor = XContext::new(&display()).unwrap();
    let selection = ClipboardKind::Standard;
    let utf8 = reader.atoms.UTF8_STRING;
    let latin1 = reader.atoms.STRING;
    // GPUI derives STRING from valid UTF-8. Only another owner can answer both
    // requests with these identical Latin-1 bytes.
    let program = Program::new();
    program.take(reader.atoms.CLIPBOARD);
    let owner = thread::spawn(move || {
        for target in [utf8, latin1] {
            let request = program.request();
            assert_eq!(request.target, target);
            program.answer(&request, target, 8, b"caf\xe9");
        }
    });
    let deadline = Instant::now() + LONG_TIMEOUT_DUR;
    assert!(matches!(
        reader.read_single(&requestor, selection, utf8, deadline),
        Err(Error::ContentNotAvailable)
    ));
    let fallback = reader
        .read_single(&requestor, selection, latin1, deadline)
        .unwrap();
    assert_eq!(fallback.format, latin1);
    assert_eq!(fallback.bytes, b"caf\xe9");
    owner.join().unwrap();
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_pastes_compound_text_from_the_primary_selection() {
    let _selection = SELECTION.lock();
    let clipboard = Clipboard::new(&display()).unwrap();
    let preferences = ClipboardImagePreferences::new(&[]);
    let paste = |targets: &[&str], replies: &'static [(&str, &str, &[u8])], expected: &str| {
        let program = Program::new();
        program.take(clipboard.inner.atoms.PRIMARY);
        let offered: Vec<u8> = targets
            .iter()
            .flat_map(|name| program.atom(name).to_ne_bytes())
            .collect();
        let owner = thread::spawn(move || {
            let request = program.request();
            assert_eq!(request.target, program.atom("TARGETS"));
            program.answer(&request, AtomEnum::ATOM.into(), 32, &offered);
            for &(target, kind, bytes) in replies {
                let request = program.request();
                assert_eq!(request.target, program.atom(target));
                program.answer(&request, program.atom(kind), 8, bytes);
            }
        });
        let pasted = clipboard.get_any(ClipboardKind::Primary, &preferences);
        assert_eq!(pasted.unwrap().text().as_deref(), Some(expected));
        owner.join().unwrap();
    };
    paste(
        &["TEXT", "UTF8_STRING"],
        &[("UTF8_STRING", "UTF8_STRING", b"preferred")],
        "preferred",
    );
    paste(
        &["TEXT", "text/plain"],
        &[
            ("TEXT", "COMPOUND_TEXT", b"broken\x1b%G\xff"),
            ("text/plain", "text/plain", b"fallback"),
        ],
        "fallback",
    );
    // A truncated JIS pair must not win over valid plain text.
    paste(
        &["TEXT", "text/plain"],
        &[
            ("TEXT", "COMPOUND_TEXT", b"\x1b$(B!"),
            ("text/plain", "text/plain", b"complete"),
        ],
        "complete",
    );
    paste(
        &["UTF8_STRING", "STRING"],
        &[
            ("UTF8_STRING", "COMPOUND_TEXT", b"wrong target"),
            ("STRING", "STRING", b"caf\xe9"),
        ],
        "café",
    );
    paste(
        &["UTF8_STRING", "TEXT"],
        &[
            ("UTF8_STRING", "UTF8_STRING", b"damaged\xff"),
            ("TEXT", "COMPOUND_TEXT", b"broken\x1b"),
        ],
        "damaged�",
    );
    paste(
        &["TEXT"],
        &[(
            "TEXT",
            "COMPOUND_TEXT",
            b"Primary caf\xe9\r\n\x1b-L\xbf\xe0\xd8\xd2\xd5\xe2\0\x1b%G\xef\xbf\xbd\x1b%@",
        )],
        "Primary café\nПривет\0�",
    );
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_decodes_compound_text_after_the_last_incr_chunk() {
    let _selection = SELECTION.lock();
    let clipboard = Clipboard::new(&display()).unwrap();
    let program = Program::new();
    program.take(clipboard.inner.atoms.PRIMARY);
    let owner = thread::spawn(move || {
        program.offer("TEXT");
        let request = program.request();
        assert_eq!(request.target, program.atom("TEXT"));
        let events = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        program
            .conn
            .change_window_attributes(request.requestor, &events)
            .unwrap();
        let bytes = b"vi\x1b%G\xe1\xbb\x87\x1b%@t";
        let size = (bytes.len() as u32).to_ne_bytes();
        program.answer(&request, program.atom("INCR"), 32, &size);
        let kind = program.atom("COMPOUND_TEXT");
        for chunk in [&bytes[..6], &bytes[6..], &[]] {
            loop {
                if let Event::PropertyNotify(event) = program.conn.wait_for_event().unwrap()
                    && event.atom == request.property
                    && event.state == Property::DELETE
                {
                    break;
                }
            }
            program
                .conn
                .change_property8(
                    PropMode::REPLACE,
                    request.requestor,
                    request.property,
                    kind,
                    chunk,
                )
                .unwrap()
                .check()
                .unwrap();
        }
    });
    let preferences = ClipboardImagePreferences::new(&[]);
    let item = clipboard
        .get_any(ClipboardKind::Primary, &preferences)
        .unwrap();
    assert_eq!(item.text().as_deref(), Some("việt"));
    owner.join().unwrap();
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_limits_the_decoded_size_of_compound_text() {
    let _selection = SELECTION.lock();
    let clipboard = Clipboard::new(&display()).unwrap();
    for (limit, accepted) in [(7, false), (8, true)] {
        let mut reader = XContext::new(&display()).unwrap();
        let program = Program::new();
        program.take(clipboard.inner.atoms.PRIMARY);
        let owner = thread::spawn(move || {
            let request = program.request();
            assert_eq!(request.target, program.atom("TEXT"));
            program.answer(
                &request,
                program.atom("COMPOUND_TEXT"),
                8,
                b"\xe9\xe9\xe9\xe9",
            );
        });
        reader.paste_max_bytes = limit;
        let data = clipboard.inner.read_single(
            &reader,
            ClipboardKind::Primary,
            clipboard.inner.atoms.TEXT,
            Instant::now() + LONG_TIMEOUT_DUR,
        );
        owner.join().unwrap();
        assert_eq!(data.is_ok(), accepted, "limit: {limit}");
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
