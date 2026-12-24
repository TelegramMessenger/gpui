//! The clipboard together with another program on a private X server.

use super::*;
use gpui::{ClipboardEntry, ExternalPaths};
use std::{path::PathBuf, thread};

fn display() -> String {
    let display = std::env::var("DISPLAY").unwrap();
    // The test replaces what the user has selected.
    assert_eq!(
        std::env::var("GPUI_TEST_ISOLATED_DISPLAY").unwrap(),
        display
    );
    display
}

#[test]
#[ignore = "requires a private display"]
fn isolated_display_copy_takes_the_selection_together_with_its_data() {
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
