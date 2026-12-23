//! Observe the edits delivered to a focused text client, not the keyboard
//! events used to produce them. Ranges in this interface count UTF-16 units.
use super::{driver, input_window, test};
use futures::{StreamExt, channel::mpsc};
use gpui::{
    App, AsyncApp, Bounds, FocusHandle, InputHandler, Pixels, Point, UTF16Selection, Window,
    canvas, div, prelude::*,
};

use std::{cell::RefCell, ops::Range, rc::Rc};

#[derive(Debug, PartialEq)]
pub(crate) enum Edit {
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
    marked: Rc<RefCell<Option<MarkedText>>>,
}

struct MarkedText {
    range: Range<usize>,
    text: String,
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
        self.marked.borrow().as_ref().map(|mark| mark.range.clone())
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
        self.marked.replace(Some(MarkedText {
            range: start..start + text.encode_utf16().count(),
            text: text.into(),
        }));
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
        let _ = self.edits.unbounded_send(Edit::Commit(range, text.into()));
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
        self.marked.take();
        let _ = self.edits.unbounded_send(Edit::Unmark);
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        let marked = self.marked.borrow();
        let mark = marked.as_ref()?;
        if range.start >= mark.range.end || range.end <= mark.range.start {
            return None;
        }
        // Keep the entire marked character when the request splits its surrogate pair.
        if range != mark.range {
            *adjusted = Some(mark.range.clone());
        }
        Some(mark.text.clone())
    }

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

pub(crate) struct TextField {
    focus: FocusHandle,
    client: Client,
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

pub(crate) async fn field(
    cx: &mut AsyncApp,
) -> (gpui::WindowHandle<TextField>, mpsc::UnboundedReceiver<Edit>) {
    let (edits, received) = mpsc::unbounded();
    let handle = input_window(cx, move |focus| TextField {
        focus,
        client: Client {
            edits,
            marked: Rc::default(),
        },
    })
    .await;
    (handle, received)
}

#[test]
async fn composed_character_reaches_the_focused_text_client(cx: &mut AsyncApp) {
    let (handle, mut edits) = field(cx).await;
    driver::compose_acute_e(handle, cx).await;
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
}

#[test]
async fn appkit_reports_the_range_of_each_returned_substring(cx: &mut AsyncApp) {
    use objc2::{msg_send, rc::Retained};
    use objc2_foundation::{NSAttributedString, NSRange, NSString};

    let (handle, _edits) = field(cx).await;
    let view = handle
        .update(cx, |_, window, _| crate::macos::native_view(window))
        .unwrap();
    let text = NSString::from_str("🦀");
    let marked = NSRange::new(3, 2);
    // SAFETY: The view implements NSTextInputClient. Each output pointer is
    // either null or points to a live NSRange for the duration of the call.
    unsafe {
        let _: () = msg_send![&*view, setMarkedText: &*text, selectedRange: NSRange::new(2, 0), replacementRange: NSRange::new(3, 0)];
        for requested in [NSRange::new(3, 1), marked] {
            let mut actual = NSRange::new(0, 0);
            let result: Option<Retained<NSAttributedString>> = msg_send![&*view, attributedSubstringForProposedRange: requested, actualRange: &raw mut actual];
            assert_eq!(result.unwrap().string(), text);
            assert_eq!(actual, marked, "requested {requested:?}");
        }
        let result: Option<Retained<NSAttributedString>> = msg_send![&*view, attributedSubstringForProposedRange: marked, actualRange: std::ptr::null_mut::<NSRange>()];
        assert_eq!(result.unwrap().string(), text);
    }
}

#[test]
async fn appkit_keeps_text_after_a_nul_during_composition_and_commit(cx: &mut AsyncApp) {
    use objc2::msg_send;
    use objc2_foundation::{NSAttributedString, NSRange, NSString};

    let (handle, mut edits) = field(cx).await;
    let view = handle
        .update(cx, |_, window, _| crate::macos::native_view(window))
        .unwrap();
    let text = NSString::from_str("a\0🦀");
    let marked = NSAttributedString::from_nsstring(&text);
    // SAFETY: The retained view implements NSTextInputClient and both strings
    // are alive until the synchronous calls return.
    unsafe {
        let _: () = msg_send![&*view, setMarkedText: &*marked, selectedRange: NSRange::new(4, 0), replacementRange: NSRange::new(1, 0)];
        let _: () = msg_send![&*view, insertText: &*text, replacementRange: NSRange::new(1, 4)];
    }
    assert_eq!(
        edits.next().await,
        Some(Edit::Mark {
            replacement: Some(1..1),
            text: "a\0🦀".into(),
            selection: Some(4..4),
        })
    );
    assert_eq!(
        edits.next().await,
        Some(Edit::Commit(Some(1..5), "a🦀".into()))
    );
}
