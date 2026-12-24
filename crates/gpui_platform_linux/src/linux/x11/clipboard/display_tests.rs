//! The clipboard together with another program on a private X server.

use super::*;
use std::thread;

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
