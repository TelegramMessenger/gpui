//! Observe the edits delivered to a focused text client, not the keyboard
//! events used to produce them. Ranges in this interface count UTF-16 units.
#[cfg(feature = "x11")]
#[path = "cursor_leave.rs"]
mod cursor_leave;

use super::{open_window, press_keys};
use futures::{StreamExt, channel::mpsc};
use gpui::{
    App, AsyncApp, Bounds, Empty, FocusHandle, InputHandler, Pixels, Point, UTF16Selection, Window,
    WindowKind, WindowOptions, canvas, div, point, prelude::*, px,
};

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};

#[derive(Debug, PartialEq)]
pub(super) enum Edit {
    Mark {
        replacement: Option<Range<usize>>,
        text: String,
        selection: Option<Range<usize>>,
    },
    Commit(Option<Range<usize>>, String),
    Unmark,
}

#[derive(Clone)]
struct Client {
    edits: mpsc::UnboundedSender<Edit>,
    marked: Rc<RefCell<Option<Range<usize>>>>,
    commits: Rc<Cell<usize>>,
}

impl InputHandler for Client {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        self.marked.borrow().clone()
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        replacement: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
        let start = replacement.as_ref().map_or(0, |range| range.start);
        self.marked
            .replace(Some(start..start + text.encode_utf16().count()));
        let _ = self.edits.unbounded_send(Edit::Mark {
            replacement,
            text: text.into(),
            selection,
        });
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        self.marked.take();
        self.commits.set(self.commits.get() + 1);
        let _ = self.edits.unbounded_send(Edit::Commit(range, text.into()));
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
        self.marked.take();
        let _ = self.edits.unbounded_send(Edit::Unmark);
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

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let end = point(px(10.) * self.commits.get(), px(20.));
        Some(Bounds::from_corners(Point::default(), end))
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

pub(super) struct TextField {
    focus: FocusHandle,
    client: Client,
}

impl TextField {
    /// Moves the caret as far as this many commits do, but without an edit.
    #[cfg(feature = "x11")]
    pub(super) fn move_caret(&self, commits: usize) {
        self.client.commits.update(|count| count + commits);
    }
}

impl Render for TextField {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus.clone();
        let client = self.client.clone();
        div().size_full().track_focus(&self.focus).child(
            canvas(
                |_, _, _| (),
                move |_, _, window, cx| {
                    window.handle_input(&focus, client, cx);
                },
            )
            .size_full(),
        )
    }
}

pub(super) async fn field(
    cx: &mut AsyncApp,
) -> (gpui::WindowHandle<TextField>, mpsc::UnboundedReceiver<Edit>) {
    let (edits, received) = mpsc::unbounded();
    let handle = open_window(cx, point(px(40.), px(40.)), move |focus| TextField {
        focus,
        client: Client {
            edits,
            marked: Rc::default(),
            commits: Rc::default(),
        },
    })
    .await;
    (handle, received)
}

// Closing a window with a shortcut leaves its composition unfinished.
async fn check_closed_window(cx: &mut AsyncApp) {
    let (closed, mut edits) = field(cx).await;
    press_keys(closed, &["dead_acute"], cx).await;
    assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
    closed
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();

    let (handle, mut edits) = field(cx).await;
    press_keys(handle, &["e"], cx).await;
    assert_eq!(edits.next().await, Some(Edit::Commit(None, "e".into())));
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

// A shortcut can move the focus to another field while the accent waits for its letter.
async fn check_another_field(cx: &mut AsyncApp) {
    let (handle, mut edits) = field(cx).await;
    press_keys(handle, &["dead_acute"], cx).await;
    assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
    handle
        .update(cx, |field, window, cx| {
            field.focus = cx.focus_handle();
            field.client.marked = Rc::default();
            window.focus(&field.focus, cx);
            cx.notify();
        })
        .unwrap();
    assert_eq!(edits.next().await, Some(Edit::Unmark));

    press_keys(handle, &["e"], cx).await;
    assert_eq!(edits.next().await, Some(Edit::Commit(None, "e".into())));
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

pub(super) async fn check(cx: &mut AsyncApp) {
    let (handle, mut edits) = field(cx).await;
    press_keys(handle, &["dead_acute", "e"], cx).await;
    {
        let edit = edits.next().await.unwrap();
        let Edit::Mark {
            text,
            replacement: None,
            ..
        } = edit
        else {
            panic!("expected an acute accent preedit, got {edit:?}");
        };
        assert_eq!(text, "´");
    }
    assert_eq!(edits.next().await, Some(Edit::Commit(None, "é".into())));
    assert!(
        handle
            .update(cx, |field, _, _| field.client.marked.borrow().is_none())
            .unwrap()
    );

    // A shortcut on a dead key doesn't put its accent on the next letter.
    press_keys(handle, &["ctrl+dead_acute", "e"], cx).await;
    assert_eq!(edits.next().await, Some(Edit::Commit(None, "e".into())));

    if cx.update(|cx| cx.compositor_name() == "X11") {
        check_closed_window(cx).await;
        check_another_field(cx).await;
        let id = super::x11_window(handle, cx);
        let status = async_process::Command::new("xdotool")
            .args(["mousemove", "--window", &id, "60", "60"])
            // A wheel notch is a button press on X11, and it doesn't end the composition.
            .args(["key", "dead_acute", "click", "4", "key", "e"])
            .args(["key", "dead_acute"])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
        assert_eq!(edits.next().await, Some(Edit::Commit(None, "é".into())));
        assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
        assert!(!cx.update(|cx| cx.is_cursor_visible()));
        let status = async_process::Command::new("xdotool")
            .args(["mousemove", "--window", &id, "80", "80", "click", "1"])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert_eq!(edits.next().await, Some(Edit::Commit(None, "´".into())));
        assert!(cx.update(|cx| cx.is_cursor_visible()));

        // A popup gets the click, but the accent is in the window with the keyboard focus.
        let popup = WindowOptions {
            kind: WindowKind::PopUp,
            focus: false,
            ..Default::default()
        };
        let popup = cx
            .update(|cx| cx.open_window(popup, |_, cx| cx.new(|_| Empty)))
            .await
            .unwrap();
        press_keys(handle, &["dead_acute"], cx).await;
        assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
        let id = super::x11_window(popup, cx);
        let status = async_process::Command::new("xdotool")
            .args(["mousemove", "--window", &id, "20", "20", "click", "1"])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert_eq!(edits.next().await, Some(Edit::Commit(None, "´".into())));
        popup
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();

        // The accent goes with the focus, also when a dialog of the window takes it.
        press_keys(handle, &["dead_acute"], cx).await;
        assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
        let dialog = WindowOptions {
            kind: WindowKind::Dialog,
            ..Default::default()
        };
        let dialog = cx
            .update(|cx| cx.open_window(dialog, |_, cx| cx.new(|_| Empty)))
            .await
            .unwrap();
        press_keys(dialog, &["a"], cx).await;
        assert_eq!(
            edits.next().await,
            Some(Edit::Commit(Some(0..1), "".into()))
        );
        dialog
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}
