//! Observe the edits delivered to a focused text client, not the keyboard
//! events used to produce them. Ranges in this interface count UTF-16 units.
use super::{driver, input_window, test};
use crate::macos::native_view;
use futures::{StreamExt, channel::mpsc};
use gpui::{
    App, AsyncApp, Bounds, FocusHandle, InputHandler, Keystroke, Pixels, Point, UTF16Selection,
    Window, canvas, div, prelude::*,
};
use objc2::{
    msg_send,
    rc::{Retained, Weak, autoreleasepool},
    runtime::{AnyObject, Bool, ClassBuilder, Sel},
    sel,
};
use objc2_app_kit::NSEventModifierFlags;
use objc2_foundation::{NSAttributedString, NSNotFound, NSRange, NSString};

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
    adjusted_text: Option<(Range<usize>, String)>,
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
        window: &mut Window,
        cx: &mut App,
    ) {
        self.marked.take();
        let _ = self.edits.unbounded_send(Edit::Commit(range, text.into()));
        if let Some(field) = window.root::<TextField>().flatten()
            && field.read(cx).after_commit.is_some()
        {
            field.update(cx, |field, cx| {
                match field.after_commit.take().unwrap() {
                    AfterCommit::Focus(client) => {
                        field.client = client;
                        field.focus = cx.focus_handle();
                        field.focus.focus(window, cx);
                    }
                    AfterCommit::Blur => window.blur(cx),
                }
                cx.notify();
            });
            window.draw(cx).clear(cx);
        }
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
        if let Some((adjusted_range, text)) = &self.adjusted_text {
            *adjusted = Some(adjusted_range.clone());
            return Some(text.clone());
        }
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

enum AfterCommit {
    Focus(Client),
    Blur,
}

pub(crate) struct TextField {
    focus: FocusHandle,
    client: Client,
    after_commit: Option<AfterCommit>,
    /// The keystroke of the last key down the view received.
    last_keystroke: Rc<RefCell<Option<Keystroke>>>,
    /// A keystroke the view handles itself, as an application shortcut would.
    handled_keystroke: Rc<RefCell<Option<Keystroke>>>,
}

impl Render for TextField {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus.clone();
        let client = self.client.clone();
        let last_keystroke = self.last_keystroke.clone();
        let handled_keystroke = self.handled_keystroke.clone();
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(move |event: &gpui::KeyDownEvent, _, cx| {
                last_keystroke.replace(Some(event.keystroke.clone()));
                if handled_keystroke.borrow().as_ref() == Some(&event.keystroke) {
                    cx.stop_propagation();
                }
            })
            .child(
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
    field_with_adjusted_text(cx, None).await
}

async fn field_with_adjusted_text(
    cx: &mut AsyncApp,
    adjusted_text: Option<(Range<usize>, String)>,
) -> (gpui::WindowHandle<TextField>, mpsc::UnboundedReceiver<Edit>) {
    let (edits, received) = mpsc::unbounded();
    let handle = input_window(cx, move |focus| TextField {
        focus,
        after_commit: None,
        client: Client {
            edits,
            marked: Rc::default(),
            adjusted_text,
        },
        last_keystroke: Rc::default(),
        handled_keystroke: Rc::default(),
    })
    .await;
    (handle, received)
}

#[test]
async fn composition_follows_focus_when_a_commit_redraws_the_window(cx: &mut AsyncApp) {
    let (handle, _first) = field(cx).await;
    let (edits, mut second) = mpsc::unbounded();
    handle
        .update(cx, |field, _, _| {
            field.after_commit = Some(AfterCommit::Focus(Client {
                edits,
                marked: Rc::default(),
                adjusted_text: None,
            }));
        })
        .unwrap();
    driver::compose_acute_e(handle, cx).await;
    driver::compose_acute_e(handle, cx).await;
    assert!(matches!(second.try_recv(), Ok(Edit::Mark { .. })));
    assert_eq!(second.try_recv().unwrap(), Edit::Commit(None, "é".into()));
}

#[test]
async fn composition_stops_when_a_commit_blurs_and_redraws_the_window(cx: &mut AsyncApp) {
    let (handle, mut edits) = field(cx).await;
    handle
        .update(cx, |field, _, _| {
            field.after_commit = Some(AfterCommit::Blur)
        })
        .unwrap();
    driver::compose_acute_e(handle, cx).await;
    assert!(matches!(edits.try_recv(), Ok(Edit::Mark { .. })));
    assert_eq!(edits.try_recv().unwrap(), Edit::Commit(None, "é".into()));
    driver::compose_acute_e(handle, cx).await;
    assert!(edits.try_recv().is_err());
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
    let (handle, _edits) = field(cx).await;
    let view = handle
        .update(cx, |_, window, _| native_view(window))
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
async fn attributed_substring_is_autoreleased(cx: &mut AsyncApp) {
    let (handle, _edits) = field(cx).await;
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let substring = autoreleasepool(|_| {
        let text = NSString::from_str("hello");
        let mut actual_range = NSRange::new(0, 0);
        // SAFETY: GPUI's NSView implements these NSTextInputClient methods, and
        // `actual_range` outlives the synchronous call.
        let substring: Retained<AnyObject> = unsafe {
            let _: () = msg_send![&*view, setMarkedText: &*text, selectedRange: NSRange::new(5, 0), replacementRange: NSRange::new(0, 0)];
            msg_send![&*view, attributedSubstringForProposedRange: NSRange::new(0, 5), actualRange: &mut actual_range]
        };
        Weak::from_retained(&substring)
    });
    assert!(substring.load().is_none(), "the substring leaked");
}

thread_local! {
    static INPUT_CONTEXT_CALLS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

/// Records the calls of the view and keeps them from AppKit, which would answer according to the
/// keyboard layout of the machine.
fn record_input_context_calls(view: &AnyObject) {
    extern "C" fn handle_event(_: &AnyObject, _: Sel, _: *mut AnyObject) -> Bool {
        INPUT_CONTEXT_CALLS.with_borrow_mut(|calls| calls.push("handle key"));
        Bool::YES
    }
    extern "C" fn discard_marked_text(_: &AnyObject, _: Sel) {
        INPUT_CONTEXT_CALLS.with_borrow_mut(|calls| calls.push("discard"));
    }
    // SAFETY: The functions have the signatures of the methods that they override, and the new
    // class has the same layout as the object's own one.
    unsafe {
        let context: Retained<AnyObject> = msg_send![view, inputContext];
        let mut class = ClassBuilder::new(c"RecordingInputContext", context.class()).unwrap();
        class.add_method(
            sel!(handleEvent:),
            handle_event as extern "C" fn(_, _, _) -> _,
        );
        class.add_method(
            sel!(discardMarkedText),
            discard_marked_text as extern "C" fn(_, _),
        );
        AnyObject::set_class(&context, class.register());
    }
}

#[test]
async fn a_composition_ends_with_its_field_or_text(cx: &mut AsyncApp) {
    let (handle, _edits) = field(cx).await;
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    record_input_context_calls(&view);
    let compose = || {
        let accent = NSString::from_str("´");
        let current = NSRange::new(NSNotFound as usize, 0);
        // SAFETY: The view implements NSTextInputClient, and the text outlives the call.
        unsafe {
            let _: () = msg_send![&*view, setMarkedText: &*accent, selectedRange: NSRange::new(1, 0), replacementRange: current];
        }
    };
    let none = NSEventModifierFlags::empty();

    compose();
    driver::press_key(handle, 14, "e", none, cx).await;
    assert_eq!(INPUT_CONTEXT_CALLS.take(), ["handle key"]);

    // For example, a shortcut sends the message and clears the field.
    handle
        .update(cx, |field, _, _| field.client.marked.take())
        .unwrap();
    driver::press_key(handle, 14, "e", none, cx).await;
    assert_eq!(INPUT_CONTEXT_CALLS.take(), ["discard", "handle key"]);

    compose();
    let (edits, _next_edits) = mpsc::unbounded();
    handle
        .update(cx, |field, window, cx| {
            field.client = Client {
                edits,
                marked: Rc::default(),
                adjusted_text: None,
            };
            field.focus = cx.focus_handle();
            field.focus.focus(window, cx);
            cx.notify();
        })
        .unwrap();
    cx.update_window(handle.into(), |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
    driver::press_key(handle, 14, "e", none, cx).await;
    assert_eq!(INPUT_CONTEXT_CALLS.take(), ["discard", "handle key"]);

    driver::press_key(handle, 14, "e", none, cx).await;
    assert_eq!(INPUT_CONTEXT_CALLS.take(), ["handle key"]);
}

#[test]
async fn attributed_substring_handles_null_actual_range_and_overflow(cx: &mut AsyncApp) {
    let (handle, _edits) = field_with_adjusted_text(cx, Some((1..4, "ell".into()))).await;
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    autoreleasepool(|_| {
        // SAFETY: GPUI's NSView implements this NSTextInputClient method, and
        // AppKit documents `actualRange` as nullable.
        let substring: Option<Retained<NSAttributedString>> = unsafe {
            msg_send![
                &*view,
                attributedSubstringForProposedRange: NSRange::new(0, 5),
                actualRange: std::ptr::null_mut::<NSRange>()
            ]
        };
        let substring = substring.expect("expected attributed substring");
        assert_eq!(substring.string().to_string(), "ell");

        let mut actual_range = NSRange::new(0, 0);
        // SAFETY: GPUI's NSView implements this NSTextInputClient method, and
        // `actual_range` outlives the synchronous call.
        let substring: Option<Retained<NSAttributedString>> = unsafe {
            msg_send![
                &*view,
                attributedSubstringForProposedRange: NSRange::new(0, 5),
                actualRange: &mut actual_range
            ]
        };
        let substring = substring.expect("expected attributed substring");
        assert_eq!(substring.string().to_string(), "ell");
        assert_eq!(actual_range, NSRange::new(1, 3));

        let mut untouched_range = NSRange::new(99, 7);
        // SAFETY: GPUI's NSView implements this NSTextInputClient method, and
        // `untouched_range` outlives the synchronous call.
        let overflow: Option<Retained<NSAttributedString>> = unsafe {
            msg_send![
                &*view,
                attributedSubstringForProposedRange: NSRange::new(usize::MAX, 1),
                actualRange: &mut untouched_range
            ]
        };
        assert!(overflow.is_none());
        assert_eq!(untouched_range, NSRange::new(99, 7));
    });
}

/// Some layouts type characters with Control+Option, such as the comma on the
/// Russian and Ukrainian layouts. Native text views insert the characters
/// AppKit reports for a press that no shortcut handles.
#[test]
async fn control_option_character_reaches_the_focused_text_client(cx: &mut AsyncApp) {
    use objc2_app_kit::NSEventModifierFlags;
    // The key labelled `,` on a US keyboard, as the Ukrainian layout reports it.
    const COMMA_KEY: u16 = 43;
    let (handle, mut edits) = field(cx).await;

    let control = NSEventModifierFlags::Control;
    driver::press_layout_key(handle, COMMA_KEY, ",", "б", control, cx).await;
    assert!(
        edits.try_recv().is_err(),
        "a Control press without Option is a shortcut, not text"
    );

    let control_option = NSEventModifierFlags::Control | NSEventModifierFlags::Option;
    driver::press_layout_key(handle, COMMA_KEY, ",", "б", control_option, cx).await;
    assert_eq!(edits.try_recv().ok(), Some(Edit::Commit(None, ",".into())));
    assert!(edits.try_recv().is_err(), "the comma is inserted once");

    // A shortcut the application handles takes the press instead. GPUI names
    // the key after the active layout, so bind the keystroke it reported.
    let shortcut = handle
        .update(cx, |field, _, _| {
            let shortcut = field.last_keystroke.borrow().clone();
            field.handled_keystroke.replace(shortcut.clone());
            shortcut.expect("the view saw the Control+Option press")
        })
        .unwrap();
    driver::press_layout_key(handle, COMMA_KEY, ",", "б", control_option, cx).await;
    assert!(
        edits.try_recv().is_err(),
        "the application handled {shortcut:?}"
    );
}
