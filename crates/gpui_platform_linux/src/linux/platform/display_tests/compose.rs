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
    /// The application got an Escape. This is no edit, but its order among them matters.
    Escape,
    EscapeReleased,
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
        let edits = client.edits.clone();
        let field = div().on_key_up(move |event, _, cx| {
            if event.keystroke.key == "escape" && cx.compositor_name() == "Wayland" {
                let _ = edits.unbounded_send(Edit::EscapeReleased);
            }
        });
        field.size_full().track_focus(&self.focus).child(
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

#[cfg(feature = "x11")]
async fn check_dead_key_on_focus(
    handle: gpui::WindowHandle<TextField>,
    edits: &mut mpsc::UnboundedReceiver<Edit>,
    cx: &mut AsyncApp,
) {
    use x11rb::protocol::xproto::{
        ConnectionExt as _, EventMask, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyPressEvent,
    };

    #[derive(Clone, Copy)]
    enum Intercept {
        None,
        MoveFocus,
        Consume,
    }

    let (connection, _) = x11rb::connect(None).unwrap();
    let window = super::x11_window(handle, cx).parse().unwrap();
    for intercept in [Intercept::None, Intercept::MoveFocus, Intercept::Consume] {
        let (field, focus) = handle
            .update(cx, |field, window, cx| {
                window.blur(cx);
                (cx.entity(), field.focus.clone())
            })
            .unwrap();
        assert_eq!(edits.next().await, Some(Edit::Unmark));
        let _focus = cx.update(|cx| {
            cx.observe_keystrokes(move |event, window, cx| {
                if event.keystroke.key == "f8" {
                    window.focus(&focus, cx);
                }
            })
        });
        let _intercept = cx.update(|cx| {
            let mut next = false;
            cx.intercept_keystrokes(move |event, window, cx| {
                if std::mem::replace(&mut next, event.keystroke.key == "f8") {
                    match intercept {
                        Intercept::None => {}
                        Intercept::MoveFocus => field.update(cx, |field, cx| {
                            field.focus = cx.focus_handle();
                            field.client.marked = Rc::default();
                            window.focus(&field.focus, cx);
                            cx.notify();
                        }),
                        Intercept::Consume => cx.stop_propagation(),
                    }
                }
            })
        });

        // Queue F8, dead acute and E together. Releasing F8 before the accent would draw
        // the newly focused field on KeyUp and hide the bug.
        for (response_type, detail) in [
            (KEY_PRESS_EVENT, 74),
            (KEY_PRESS_EVENT, 48),
            (KEY_RELEASE_EVENT, 48),
            (KEY_RELEASE_EVENT, 74),
            (KEY_PRESS_EVENT, 26),
            (KEY_RELEASE_EVENT, 26),
        ] {
            let key = KeyPressEvent {
                response_type,
                detail,
                event: window,
                ..Default::default()
            };
            connection
                .send_event(false, window, EventMask::NO_EVENT, key)
                .unwrap()
                .check()
                .unwrap();
        }
        let text = match intercept {
            Intercept::None => {
                assert_eq!(
                    edits.next().await,
                    Some(Edit::Mark {
                        replacement: None,
                        text: "´".into(),
                        selection: None,
                    })
                );
                "é"
            }
            Intercept::MoveFocus => {
                assert_eq!(edits.next().await, Some(Edit::Unmark));
                "e"
            }
            Intercept::Consume => "e",
        };
        assert_eq!(edits.next().await, Some(Edit::Commit(None, text.into())));
    }
}

pub(super) async fn check(cx: &mut AsyncApp) {
    let (handle, mut edits) = field(cx).await;
    #[cfg(feature = "x11")]
    if cx.update(|cx| cx.compositor_name() == "X11") {
        check_repeat(handle, &mut edits, cx).await;
        check_dead_key_on_focus(handle, &mut edits, cx).await;

        let escapes = Rc::new(Cell::new(0));
        let count = escapes.clone();
        let _subscription = cx.update(|cx| {
            cx.observe_keystrokes(move |event, _, _| {
                if event.keystroke.key == "escape" {
                    count.update(|n| n + 1);
                }
            })
        });
        press_keys(handle, &["dead_acute", "Escape", "e"], cx).await;
        assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
        assert!(matches!(edits.next().await, Some(Edit::Mark { text, .. }) if text.is_empty()));
        assert_eq!(edits.next().await, Some(Edit::Commit(None, "e".into())));
        assert_eq!(escapes.get(), 0);
        press_keys(handle, &["Escape", "x"], cx).await;
        assert_eq!(edits.next().await, Some(Edit::Commit(None, "x".into())));
        assert_eq!(escapes.get(), 1);
    }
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
    if cx.update(|cx| cx.compositor_name() == "Wayland") {
        let (field, mut edits) = field(cx).await;
        let escapes = field
            .update(cx, |field, _, _| field.client.edits.clone())
            .unwrap();
        let _subscription = cx.update(|cx| {
            cx.observe_keystrokes(move |event, _, _| {
                if event.keystroke.key == "escape" {
                    let _ = escapes.unbounded_send(Edit::Escape);
                }
            })
        });
        let mark = |text: &str| Edit::Mark {
            replacement: None,
            text: text.into(),
            selection: None,
        };
        // Escape takes the accent away and goes no further. The next Escape is the application's.
        press_keys(field, &["dead_acute", "Escape", "e", "Escape", "x"], cx).await;
        assert_eq!(
            edits.by_ref().take(6).collect::<Vec<_>>().await,
            [
                mark("´"),
                mark(""),
                Edit::Commit(None, "e".into()),
                Edit::Escape,
                Edit::EscapeReleased,
                Edit::Commit(None, "x".into()),
            ]
        );
        field
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();

        // Without a field there is no accent to take away, so the application gets the Escape.
        let empty = open_window(cx, point(px(40.), px(40.)), |_| gpui::Empty).await;
        press_keys(empty, &["dead_acute", "Escape"], cx).await;
        assert_eq!(edits.next().await, Some(Edit::Escape));
        empty
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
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

#[cfg(feature = "x11")]
async fn check_repeat(
    handle: gpui::WindowHandle<TextField>,
    edits: &mut mpsc::UnboundedReceiver<Edit>,
    cx: &mut AsyncApp,
) {
    use x11rb::{
        connection::Connection as _,
        protocol::xproto::{ConnectionExt as _, GrabMode, GrabStatus},
    };

    let send = async |keys: &[&str]| {
        let status = async_process::Command::new("xdotool")
            .args(keys)
            .status()
            .await
            .unwrap();
        assert!(status.success());
    };
    let (connection, screen) = x11rb::connect(None).unwrap();
    let root = connection.setup().roots[screen].root;
    for grabbed in [false, true] {
        press_keys(handle, &["dead_acute"], cx).await;
        assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
        send(&["keydown", "e"]).await;
        let held = (&mut *edits).take(3).collect::<Vec<_>>().await;
        if grabbed {
            let mode = GrabMode::ASYNC;
            let grab = connection
                .grab_keyboard(false, root, x11rb::CURRENT_TIME, mode, mode)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(grab.status, GrabStatus::SUCCESS);
        }
        send(&["keyup", "e"]).await;
        if grabbed {
            connection
                .ungrab_keyboard(x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
        }
        send(&["key", "Shift_L", "e", "x"]).await;
        for edit in held {
            assert_eq!(edit, Edit::Commit(None, "é".into()));
        }
        let mut next = edits.next().await;
        while next == Some(Edit::Commit(None, "é".into())) {
            next = edits.next().await;
        }
        assert_eq!(next, Some(Edit::Commit(None, "e".into())));
        assert_eq!(edits.next().await, Some(Edit::Commit(None, "x".into())));
    }
}
