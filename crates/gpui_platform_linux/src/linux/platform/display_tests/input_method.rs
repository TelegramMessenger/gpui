//! What X11 windows do with the answers of an input method.
use super::{LinuxPlatform, open_window, press_keys, run_app, x11_window};
use crate::linux::x11::{ANSWER_LIMIT, HANG_LIMIT, WAITING_HANG_LIMIT, answer_limit_for_tests};
use async_process::Command;
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
    future::LocalBoxFuture,
};
use gpui::{
    App, AsyncApp, Bounds, Empty, FocusHandle, InputHandler, Pixels, Point, UTF16Selection, Window,
    WindowHandle, WindowKind, WindowOptions, WindowingModes, canvas, div, point, prelude::*, px,
};
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask,
            KEY_PRESS_EVENT, PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, WindowClass,
        },
    },
    wrapper::ConnectionExt as _,
};
use xim::{CommitData, PreeditDrawStatus, Request};

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_click_keeps_composed_text_once() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;
            let id = x11_window(window, cx);
            let click = Command::new("xdotool")
                .args(["mousemove", "--window", &id, "60", "60", "click", "1"])
                .status();
            assert!(click.await.unwrap().success());
            field.wait_for(|text| text.composed.is_empty()).await;

            // The answer to the click comes before the one to the next letter.
            press_keys(window, &["a"], cx).await;
            let text = field.wait_for(|text| !text.composed.is_empty()).await;
            assert_eq!([text.committed, text.composed], ["1", "1"]);

            // The same text is no copy when it has been composed again.
            press_keys(window, &["Return"], cx).await;
            let text = field.wait_for(|text| text.composed.is_empty()).await;
            assert_eq!(text.committed, "11");
        })
    });
}

// The app is busy while the user types and clicks, so all of it waits in the queue.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_click_waits_for_the_keys_before_it() {
    run_passing_keys_on(|window, mut field, cx| {
        Box::pin(async move {
            let mut clicks = watch_clicks(window, &field, cx).await;
            send_at_once(&["key", "a", "b", "click", "1", "key", "c"]);
            assert_eq!(clicks.next().await.as_deref(), Some("ab"));
            field.wait_for(|text| text.committed == "abc").await;
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_click_does_not_wait_long_for_a_silent_input_method() {
    let received = Arc::<AtomicUsize>::default();
    let input_method = InputMethod::start_silent(received.clone());
    RECEIVED.set(received);
    run_with(input_method, |cx| {
        Box::pin(async move {
            let (window, field) = open_field(cx).await;
            connect(window, cx).await;
            field.text.borrow_mut().committed.clear();
            let mut clicks = watch_clicks(window, &field, cx).await;
            let typed = Instant::now();
            send_at_once(&["key", "a", "click", "1"]);
            assert_eq!(clicks.next().await.as_deref(), Some(""));
            assert!(typed.elapsed() >= ANSWER_LIMIT);
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_click_arrives_when_the_input_method_ends() {
    answer_limit_for_tests(Duration::MAX);
    let received = Arc::<AtomicUsize>::default();
    let input_method = InputMethod::start_silent(received.clone());
    RECEIVED.set(received);
    run_with(input_method, |cx| {
        Box::pin(async move {
            let (window, field) = open_field(cx).await;
            connect(window, cx).await;
            let mut clicks = watch_clicks(window, &field, cx).await;
            field.text.borrow_mut().committed.clear();
            send_at_once(&["key", "a", "click", "1"]);
            pause(cx, ANSWER_LIMIT / 10).await;
            assert!(clicks.try_recv().is_err());
            InputMethod::end();
            // It never got as far as the last letters.
            let text = clicks.next().await.unwrap();
            assert!(text.ends_with('a'), "{text:?}");
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_click_arrives_when_the_window_of_the_keys_closes() {
    answer_limit_for_tests(Duration::MAX);
    let received = Arc::<AtomicUsize>::default();
    let input_method = InputMethod::start_silent(received.clone());
    RECEIVED.set(received);
    run_with(input_method, |cx| {
        Box::pin(async move {
            let beside = point(px(500.), px(40.));
            let (other_window, other_field) = open_field_at(beside, cx).await;
            let mut clicks = watch_clicks(other_window, &other_field, cx).await;
            let (window, _field) = open_field(cx).await;
            connect(window, cx).await;
            let other = x11_window(other_window, cx);
            send_at_once(&[
                "key",
                "a",
                "mousemove",
                "--window",
                &other,
                "60",
                "60",
                "click",
                "1",
            ]);
            pause(cx, ANSWER_LIMIT / 10).await;
            assert!(clicks.try_recv().is_err());
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            clicks.next().await.unwrap();
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_keys_arrive_once_when_the_input_method_hangs() {
    run_passing_keys_on(|window, mut field, cx| {
        Box::pin(async move {
            let mut pressed = watch_keys(cx);
            let contexts = CONTEXTS.load(Ordering::SeqCst);
            InputMethod::hang(true);
            let typed = Instant::now();
            send_at_once(&["key", "a", "ctrl+k", "b", "Return", "Escape"]);
            for key in ["a", "k", "b", "enter", "escape"] {
                assert_eq!(pressed.next().await.as_deref(), Some(key));
            }
            assert!(typed.elapsed() >= HANG_LIMIT);
            // The next key doesn't wait again.
            let typed = Instant::now();
            send_at_once(&["key", "c"]);
            assert_eq!(pressed.next().await.as_deref(), Some("c"));
            assert!(typed.elapsed() < HANG_LIMIT);

            // It answers the first keys before it makes the next input context.
            InputMethod::hang(false);
            while CONTEXTS.load(Ordering::SeqCst) == contexts {
                pause(cx, Duration::from_millis(10)).await;
            }
            pause(cx, ANSWER_LIMIT).await;
            let received = RECEIVED.with_borrow(Arc::clone);
            let before = received.load(Ordering::SeqCst);
            press_keys(window, &["d"], cx).await;
            let text = field.wait_for(|text| text.committed.contains('d')).await;
            assert_eq!(text.committed, "abcd");
            assert!(received.load(Ordering::SeqCst) > before);
            assert_eq!(pressed.next().await.as_deref(), Some("d"));
            assert!(pressed.try_recv().is_err());
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_click_follows_the_keys_when_the_input_method_hangs() {
    run_passing_keys_on(|window, mut field, cx| {
        Box::pin(async move {
            let mut clicks = watch_clicks(window, &field, cx).await;
            InputMethod::hang(true);
            send_at_once(&["key", "a", "b", "click", "1", "key", "c"]);
            assert_eq!(clicks.next().await.as_deref(), Some("ab"));
            field.wait_for(|text| text.committed == "abc").await;
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_click_waits_for_a_slow_input_method() {
    run_passing_keys_on(|window, field, cx| {
        Box::pin(async move {
            let mut clicks = watch_clicks(window, &field, cx).await;
            let contexts = CONTEXTS.load(Ordering::SeqCst);
            InputMethod::hang(true);
            send_at_once(&["key", "a", "b", "click", "1"]);
            pause(cx, WAITING_HANG_LIMIT / 2).await;
            assert!(clicks.try_recv().is_err());
            InputMethod::hang(false);
            assert_eq!(clicks.next().await.as_deref(), Some("ab"));
            pause(cx, WAITING_HANG_LIMIT).await;
            assert_eq!(field.text.borrow().committed, "ab");
            assert_eq!(CONTEXTS.load(Ordering::SeqCst), contexts);
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_composition_ends_when_the_input_method_hangs() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;
            let mut clicks = watch_clicks(window, &field, cx).await;
            let mut pressed = watch_keys(cx);
            InputMethod::hang(true);
            send_at_once(&["key", "b", "Return", "click", "1"]);
            assert_eq!(clicks.next().await.as_deref(), Some("1"));
            assert_eq!(field.text.borrow().composed, "");
            assert!(pressed.try_recv().is_err());
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_letters_to_compose_are_not_typed_when_the_input_method_hangs() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;
            press_keys(window, &["Return"], cx).await;
            field.wait_for(|text| text.committed == "1").await;
            // The input method hasn't sent the letter back by then.
            pause(cx, 2 * ANSWER_LIMIT).await;
            let mut clicks = watch_clicks(window, &field, cx).await;
            let mut pressed = watch_keys(cx);
            InputMethod::hang(true);
            send_at_once(&["key", "Escape", "b", "Return", "click", "1"]);
            assert_eq!(clicks.next().await.as_deref(), Some("1"));
            assert_eq!(pressed.next().await.as_deref(), Some("escape"));
            assert!(pressed.try_recv().is_err());
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_consumed_keys_are_not_typed_when_the_input_method_hangs() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            let mut clicks = watch_clicks(window, &field, cx).await;
            field.compose(window, cx).await;
            let mut pressed = watch_keys(cx);
            press_keys(window, &["Return"], cx).await;
            field.wait_for(|text| text.committed == "1").await;
            // It has sent text, but not the keys.
            InputMethod::hang(true);
            send_at_once(&["click", "1"]);
            assert_eq!(clicks.next().await.as_deref(), Some("1"));
            assert!(pressed.try_recv().is_err());
        })
    });
}

/// Runs a scenario with an empty field whose input method sends every key back.
fn run_passing_keys_on(
    scenario: fn(WindowHandle<TextField>, Field, &mut AsyncApp) -> LocalBoxFuture<'_, ()>,
) {
    thread_local! {
        static SCENARIO: Cell<
            Option<fn(WindowHandle<TextField>, Field, &mut AsyncApp) -> LocalBoxFuture<'_, ()>>,
        > = const { Cell::new(None) };
    }
    SCENARIO.set(Some(scenario));
    let received = Arc::<AtomicUsize>::default();
    let input_method = InputMethod::start_passing_keys_on(received.clone());
    RECEIVED.set(received);
    run_with(input_method, |cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            let letters = connect(window, cx).await;
            field.wait_for(|text| text.committed.len() == letters).await;
            field.text.borrow_mut().committed.clear();
            SCENARIO.take().unwrap()(window, field, cx).await;
        })
    });
}

/// Reports the keys that arrive in the window.
fn watch_keys(cx: &mut AsyncApp) -> mpsc::UnboundedReceiver<String> {
    let (keys, pressed) = mpsc::unbounded();
    cx.update(|cx| {
        let observer = cx.observe_keystrokes(move |event, _, _| {
            // The window hears of a modifier from the X server.
            if event.keystroke.key != "control" {
                let _ = keys.unbounded_send(event.keystroke.key.clone());
            }
        });
        observer.detach();
    });
    pressed
}

thread_local! {
    static RECEIVED: RefCell<Arc<AtomicUsize>> = RefCell::default();
}

/// Types letters until the input method of the test receives one, and returns their number. The
/// field has got the ones before it.
async fn connect(window: WindowHandle<TextField>, cx: &mut AsyncApp) -> usize {
    let received = RECEIVED.with_borrow(Arc::clone);
    let mut letters = 0;
    while received.load(Ordering::SeqCst) == 0 {
        press_keys(window, &["z"], cx).await;
        letters += 1;
        pause(cx, Duration::from_millis(100)).await;
    }
    letters
}

async fn pause(cx: &mut AsyncApp, time: Duration) {
    cx.background_executor().timer(time).await;
}

/// Reports the text that the field has at each click.
async fn watch_clicks(
    window: WindowHandle<TextField>,
    field: &Field,
    cx: &mut AsyncApp,
) -> mpsc::UnboundedReceiver<String> {
    let (clicked, clicks) = mpsc::unbounded();
    let text = field.text.clone();
    window
        .update(cx, |field, _, cx| {
            field.on_click = Some(Rc::new(move || {
                let _ = clicked.unbounded_send(text.borrow().committed.clone());
            }));
            cx.notify();
        })
        .unwrap();
    wait_for_frame(window, cx).await;
    let id = x11_window(window, cx);
    let moved = Command::new("xdotool")
        .args(["mousemove", "--window", &id, "60", "60"])
        .status();
    assert!(moved.await.unwrap().success());
    clicks
}

/// Blocks until the events are sent, so the app finds all of them in its queue.
#[allow(clippy::disallowed_methods)]
fn send_at_once(args: &[&str]) {
    let status = std::process::Command::new("xdotool").args(args).status();
    assert!(status.unwrap().success());
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_popup_click_keeps_composed_text() {
    run_with(InputMethod::start_without_commit_on_reset(), |cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            let popup = WindowOptions {
                kind: WindowKind::PopUp,
                focus: false,
                ..Default::default()
            };
            let popup = cx
                .update(|cx| cx.open_window(popup, |_, cx| cx.new(|_| Empty)))
                .await
                .unwrap();
            field.compose(window, cx).await;
            let id = x11_window(popup, cx);
            let click = Command::new("xdotool")
                .args(["mousemove", "--window", &id, "20", "20", "click", "1"])
                .status();
            assert!(click.await.unwrap().success());
            let text = field.wait_for(|text| text.composed.is_empty()).await;
            assert_eq!(text.committed, "1");
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_input_method_can_start_again() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;
            let id = x11_window(window, cx);
            let windows = windows_of_the_app(&id);

            // The text of the composition stays, and the next key arrives.
            InputMethod::end();
            let text = field.wait_for(|text| text.composed.is_empty()).await;
            assert_eq!(text.committed, "1");
            press_keys(window, &["b"], cx).await;
            let text = field.wait_for(|text| text.committed.len() > 1).await;
            assert_eq!(text.committed, "1b");

            let _input_method = InputMethod::start();
            field.compose(window, cx).await;
            assert_eq!(windows_of_the_app(&id), windows);
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_composed_text_stays_in_its_window() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            let (other_window, mut other_field) = open_field(cx).await;
            other_field.compose(other_window, cx).await;
            field.compose(window, cx).await;
            other_field.wait_for(|text| text.composed.is_empty()).await;
            other_field.text.take();

            // The input method sends the text when the other window already has the focus.
            press_keys(other_window, &["a"], cx).await;
            let text = field.wait_for(|text| !text.committed.is_empty()).await;
            assert_eq!([text.committed, text.composed], ["1", ""]);
            let text = other_field.wait_for(|text| !text.composed.is_empty()).await;
            assert_eq!([text.committed, text.composed], ["", "1"]);
            // The text of the input method, which came before this answer, was a copy.
            assert_eq!(field.text.borrow().committed, "1");
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_composed_text_stays_after_the_focus_leaves() {
    run_with(InputMethod::start_without_commit_on_reset(), |cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            let (other_window, _other_field) = open_field(cx).await;
            field.compose(window, cx).await;
            press_keys(other_window, &["a"], cx).await;
            let text = field.wait_for(|text| text.composed.is_empty()).await;
            assert_eq!(text.committed, "1");
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_composed_text_stays_when_a_dialog_takes_the_focus() {
    run_with(InputMethod::start_without_commit_on_reset(), |cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;
            let dialog = WindowOptions {
                kind: WindowKind::Dialog,
                ..Default::default()
            };
            let dialog = cx
                .update(|cx| cx.open_window(dialog, |_, cx| cx.new(|_| Empty)))
                .await
                .unwrap();
            press_keys(dialog, &["a"], cx).await;
            let text = field.wait_for(|text| text.composed.is_empty()).await;
            assert_eq!(text.committed, "1");
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_field_without_marked_text_gets_the_finished_text() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;
            press_keys(window, &["Return"], cx).await;
            field.wait_for(|text| !text.committed.is_empty()).await;
            field.text.take();

            window
                .update(cx, |field, _, _| field.editor.shows_composition.set(false))
                .unwrap();
            press_keys(window, &["a", "b", "Return"], cx).await;
            let text = field.wait_for(|text| !text.committed.is_empty()).await;
            assert_eq!(text.committed, "2");
        })
    });
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_composition_ends_when_the_app_replaces_its_text() {
    run(replace_composed_text);
}

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_composition_ends_when_the_app_replaces_its_text_without_a_commit() {
    run_with(
        InputMethod::start_without_commit_on_reset(),
        replace_composed_text,
    );
}

fn replace_composed_text(cx: &mut AsyncApp) -> LocalBoxFuture<'_, ()> {
    Box::pin(async move {
        let (window, mut field) = open_field(cx).await;
        field.compose(window, cx).await;
        // For example, a shortcut sends the message and clears the field.
        field.text.take();
        press_keys(window, &["a"], cx).await;
        let text = field.wait_for(|text| !text.composed.is_empty()).await;
        assert_eq!([text.committed, text.composed], ["", "1"]);
    })
}

// Until the input method knows, its window with candidates stays open.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_composition_ends_without_another_key() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;
            let mut resets = InputMethod::resets();
            field.text.take();
            window
                .update(cx, |field, window, _| {
                    window.notify_text_input_changed(&field.focus)
                })
                .unwrap();
            resets.next().await.unwrap();

            field.compose(window, cx).await;
            let mut resets = InputMethod::resets();
            let list = cx.update(|cx| cx.focus_handle());
            window
                .update(cx, |_, window, cx| list.focus(window, cx))
                .unwrap();
            resets.next().await.unwrap();
        })
    });
}

/// Counts the windows of an app, with the one that it makes for the input method.
fn windows_of_the_app(window: &str) -> usize {
    let (connection, screen) = x11rb::connect(None).unwrap();
    let setup = connection.setup();
    let tree = connection.query_tree(setup.roots[screen].root).unwrap();
    let app = window.parse::<u32>().unwrap() & !setup.resource_id_mask;
    let windows = tree.reply().unwrap().children.into_iter();
    windows
        .filter(|window| window & !setup.resource_id_mask == app)
        .count()
}

// On Wayland, too, the input method is off while the focused element takes no text.
#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_input_method_follows_the_focused_field() {
    run(|cx| {
        Box::pin(async move {
            let (window, mut field) = open_field(cx).await;
            field.compose(window, cx).await;

            // The next field starts a composition of its own.
            let (editor, mut next_field) = Editor::new();
            window
                .update(cx, |field, window, cx| {
                    field.editor = editor;
                    field.focus = cx.focus_handle();
                    field.focus.focus(window, cx);
                })
                .unwrap();
            wait_for_frame(window, cx).await;
            press_keys(window, &["a"], cx).await;
            let text = next_field.wait_for(|text| !text.composed.is_empty()).await;
            assert_eq!([text.committed, text.composed], ["", "1"]);
            let text = field.text.take();
            assert_eq!(text.committed + &text.composed, "1");

            let (keys, mut pressed) = mpsc::unbounded();
            let _observer = cx.update(|cx| {
                cx.observe_keystrokes(move |event, _, _| {
                    let _ = keys.unbounded_send(event.keystroke.key.clone());
                })
            });
            let list = cx.update(|cx| cx.focus_handle());
            window
                .update(cx, |_, window, cx| list.focus(window, cx))
                .unwrap();
            wait_for_frame(window, cx).await;
            press_keys(window, &["b"], cx).await;
            assert_eq!(pressed.next().await.as_deref(), Some("b"));

            window
                .update(cx, |field, window, cx| {
                    field.editor.accepts_text_input.set(false);
                    field.focus.focus(window, cx);
                })
                .unwrap();
            wait_for_frame(window, cx).await;
            press_keys(window, &["c"], cx).await;
            assert_eq!(pressed.next().await.as_deref(), Some("c"));
        })
    });
}

/// A field that gets the focus takes text once it is drawn.
async fn wait_for_frame(window: WindowHandle<TextField>, cx: &mut AsyncApp) {
    let (send, drawn) = oneshot::channel();
    window
        .update(cx, |_, window, _| {
            window.on_next_frame(|window, _| {
                window.on_next_frame(|_, _| {
                    let _ = send.send(());
                });
            });
        })
        .unwrap();
    drawn.await.unwrap();
}

fn run(scenario: fn(&mut AsyncApp) -> LocalBoxFuture<'_, ()>) {
    run_with(InputMethod::start(), scenario);
}

fn run_with(_input_method: InputMethod, scenario: fn(&mut AsyncApp) -> LocalBoxFuture<'_, ()>) {
    thread_local! {
        static SCENARIO: RefCell<Option<fn(&mut AsyncApp) -> LocalBoxFuture<'_, ()>>> =
            const { RefCell::new(None) };
    }
    SCENARIO.set(Some(scenario));
    run_app(Rc::new(LinuxPlatform::new(WindowingModes::all())), |cx| {
        Box::pin(async move {
            let scenario = SCENARIO.take().unwrap();
            let timeout = cx.background_executor().timer(Duration::from_secs(15));
            futures::select! {
                _ = scenario(cx).fuse() => {},
                _ = timeout.fuse() => panic!("timed out waiting for the input method"),
            }
        })
    });
}

#[derive(Clone, Default)]
struct Text {
    committed: String,
    composed: String,
}

#[derive(Clone)]
struct Editor {
    text: Rc<RefCell<Text>>,
    changes: mpsc::UnboundedSender<()>,
    accepts_text_input: Rc<Cell<bool>>,
    shows_composition: Rc<Cell<bool>>,
}

impl Editor {
    fn new() -> (Self, Field) {
        let text = Rc::<RefCell<Text>>::default();
        let (sender, changes) = mpsc::unbounded();
        let editor = Self {
            text: text.clone(),
            changes: sender,
            accepts_text_input: Rc::new(Cell::new(true)),
            shows_composition: Rc::new(Cell::new(true)),
        };
        (editor, Field { text, changes })
    }

    fn edit(&self, edit: impl FnOnce(&mut Text)) {
        edit(&mut self.text.borrow_mut());
        let _ = self.changes.unbounded_send(());
    }
}

impl InputHandler for Editor {
    fn accepts_text_input(&mut self, _: &mut Window, _: &mut App) -> bool {
        self.accepts_text_input.get()
    }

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
        let length = self.text.borrow().composed.len();
        (length > 0).then_some(0..length)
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
        self.edit(|current| {
            current.composed.clear();
            current.committed.push_str(text);
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
        if self.shows_composition.get() {
            self.edit(|current| current.composed = text.into());
        }
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
        self.edit(|current| {
            let composed = std::mem::take(&mut current.composed);
            current.committed.push_str(&composed);
        });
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

struct TextField {
    focus: FocusHandle,
    editor: Editor,
    on_click: Option<Rc<dyn Fn()>>,
}

impl Render for TextField {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (focus, editor) = (self.focus.clone(), self.editor.clone());
        let on_click = self.on_click.clone();
        let field = div().size_full().track_focus(&self.focus);
        let field = field.on_any_mouse_down(move |_, _, _| {
            if let Some(on_click) = &on_click {
                on_click();
            }
        });
        field.child(
            canvas(
                |_, _, _| (),
                move |_, _, window, cx| window.handle_input(&focus, editor, cx),
            )
            .size_full(),
        )
    }
}

struct Field {
    text: Rc<RefCell<Text>>,
    changes: mpsc::UnboundedReceiver<()>,
}

impl Field {
    async fn wait_for(&mut self, done: impl Fn(&Text) -> bool) -> Text {
        while !done(&self.text.borrow()) {
            self.changes.next().await.unwrap();
        }
        self.text.borrow().clone()
    }

    /// Starts a composition. Until the input method is connected, the field gets the letters.
    async fn compose(&mut self, window: WindowHandle<TextField>, cx: &mut AsyncApp) {
        while self.text.borrow().composed.is_empty() {
            press_keys(window, &["a"], cx).await;
            self.changes.next().await.unwrap();
        }
        self.text.borrow_mut().committed.clear();
    }
}

async fn open_field(cx: &mut AsyncApp) -> (WindowHandle<TextField>, Field) {
    open_field_at(point(px(40.), px(40.)), cx).await
}

async fn open_field_at(
    origin: Point<Pixels>,
    cx: &mut AsyncApp,
) -> (WindowHandle<TextField>, Field) {
    let (editor, field) = Editor::new();
    let window = open_window(cx, origin, move |focus| TextField {
        focus,
        editor,
        on_click: None,
    })
    .await;
    (window, field)
}

/// Composes a number that counts the letters. Like IBus, it shows the number in the window and
/// sends it when the window resets the composition. The Return key ends a composition too.
struct InputMethod(Option<JoinHandle<()>>);

impl InputMethod {
    fn start() -> Self {
        Self::serve(Reply::Compose {
            commit_on_reset: true,
        })
    }

    /// Like fcitx 5, it only ends the composition when the window resets it.
    fn start_without_commit_on_reset() -> Self {
        Self::serve(Reply::Compose {
            commit_on_reset: false,
        })
    }

    /// Like Fcitx 5 with a plain layout, it sends every key back, after its
    /// answers to other messages.
    fn start_passing_keys_on(received: Arc<AtomicUsize>) -> Self {
        Self::serve(Reply::PassOn(received))
    }

    /// It takes every key and never answers, like an input method that hangs.
    fn start_silent(received: Arc<AtomicUsize>) -> Self {
        Self::serve(Reply::Nothing(received))
    }

    fn serve(reply: Reply) -> Self {
        let (started, ready) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || serve(started, reply).unwrap());
        ready.recv().unwrap();
        Self(Some(thread))
    }

    /// It stops working, and later goes on with everything that has come in.
    fn hang(hangs: bool) {
        HANGS.store(hangs, Ordering::SeqCst);
    }

    /// Hears of each reset from now on.
    fn resets() -> mpsc::UnboundedReceiver<()> {
        let (sender, resets) = mpsc::unbounded();
        *RESETS.lock().unwrap() = Some(sender);
        resets
    }

    /// An input method ends when it loses its selection.
    fn end() {
        let (connection, _) = x11rb::connect(None).unwrap();
        let name = connection.intern_atom(false, SELECTION).unwrap();
        let name = name.reply().unwrap().atom;
        connection
            .set_selection_owner(x11rb::NONE, name, x11rb::CURRENT_TIME)
            .unwrap();
        connection.sync().unwrap();
    }
}

impl Drop for InputMethod {
    fn drop(&mut self) {
        Self::hang(false);
        Self::end();
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

static RESETS: Mutex<Option<mpsc::UnboundedSender<()>>> = Mutex::new(None);
static HANGS: AtomicBool = AtomicBool::new(false);
/// How many input contexts the input method has made.
static CONTEXTS: AtomicUsize = AtomicUsize::new(0);
const SELECTION: &[u8] = b"@server=gpui-test";
const RETURN_KEY: u8 = 36;

fn draw_composition(input_context_id: u16, old_length: i32, text: &str) -> Request {
    Request::PreeditDraw {
        input_method_id: 1,
        input_context_id,
        caret: text.len() as i32,
        chg_first: 0,
        chg_length: old_length,
        status: if text.is_empty() {
            PreeditDrawStatus::NO_STRING
        } else {
            PreeditDrawStatus::NO_FEEDBACK
        },
        preedit_string: text.into(),
        feedbacks: vec![],
    }
}

fn commit(input_context_id: u16, text: String) -> Request {
    Request::Commit {
        input_method_id: 1,
        input_context_id,
        data: CommitData::Chars {
            commited: text.into(),
            syncronous: false,
        },
    }
}

enum Reply {
    Compose { commit_on_reset: bool },
    PassOn(Arc<AtomicUsize>),
    Nothing(Arc<AtomicUsize>),
}

fn serve(started: std::sync::mpsc::Sender<()>, reply: Reply) -> anyhow::Result<()> {
    let (connection, screen) = x11rb::connect(None)?;
    let atom = |name: &[u8]| {
        let cookie = connection.intern_atom(false, name)?;
        anyhow::Ok(cookie.reply()?.atom)
    };
    let send = |window, kind, data: [u32; 5]| {
        let event = ClientMessageEvent::new(32, window, kind, data);
        connection.send_event(false, window, EventMask::NO_EVENT, event)?;
        connection.flush()
    };
    let connect = atom(b"_XIM_XCONNECT")?;
    let protocol = atom(b"_XIM_PROTOCOL")?;
    let root = connection.setup().roots[screen].root;
    let window = connection.generate_id()?;
    let (class, aux) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
    connection.create_window(0, window, root, 0, 0, 1, 1, 0, class, 0, &aux)?;
    let (names, name) = (atom(b"XIM_SERVERS")?, atom(SELECTION)?);
    connection.change_property32(PropMode::REPLACE, root, names, AtomEnum::ATOM, &[name])?;
    connection.set_selection_owner(window, name, x11rb::CURRENT_TIME)?;
    connection.sync()?;
    started.send(())?;

    let mut client = x11rb::NONE;
    let mut input_contexts = 0;
    let mut letters = 0;
    let mut answers = 0;
    let mut answer = |client, reply: &Request| {
        answers += 1;
        let property = atom(format!("_server{answers}").as_bytes())?;
        let (kind, data) = (AtomEnum::STRING, xim::write_to_vec(reply));
        connection.change_property8(PropMode::REPLACE, client, property, kind, &data)?;
        send(client, protocol, [data.len() as u32, property, 0, 0, 0])?;
        anyhow::Ok(())
    };
    let mut passed_on = Vec::new();
    loop {
        let event = match connection.poll_for_event()? {
            Some(event) => event,
            None if passed_on.is_empty() => connection.wait_for_event()?,
            None => {
                std::thread::sleep(ANSWER_LIMIT / 4);
                for (client, key) in passed_on.drain(..) {
                    answer(client, &key)?;
                }
                continue;
            }
        };
        while HANGS.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let request = match event {
            Event::SelectionClear(_) => return Ok(()),
            Event::SelectionRequest(request) => {
                let (window, property) = (request.requestor, request.property);
                // The app doesn't read the answer to its second question, the locales.
                let (kind, value) = (request.target, b"@transport=X/");
                connection.change_property8(PropMode::REPLACE, window, property, kind, value)?;
                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: window,
                    selection: request.selection,
                    target: request.target,
                    property,
                };
                connection.send_event(false, window, EventMask::NO_EVENT, notify)?;
                connection.flush()?;
                continue;
            }
            Event::ClientMessage(message) if message.type_ == connect => {
                client = message.data.as_data32()[0];
                send(client, connect, [window, 0, 0, 0, 0])?;
                continue;
            }
            Event::ClientMessage(message) if message.type_ == protocol => {
                let [length, property, ..] = message.data.as_data32();
                let kind = AtomEnum::ANY;
                let data = connection.get_property(true, window, property, kind, 0, length)?;
                xim::read(&data.reply()?.value)?
            }
            _ => continue,
        };
        if matches!(request, Request::ResetIc { .. })
            && let Some(resets) = RESETS.lock().unwrap().as_ref()
        {
            let _ = resets.unbounded_send(());
        }
        let commit_on_reset = matches!(
            reply,
            Reply::Compose {
                commit_on_reset: true
            }
        );
        let sends_text = commit_on_reset || !matches!(request, Request::ResetIc { .. });
        let replies = match request {
            Request::ForwardEvent { .. } if let Reply::PassOn(received) = &reply => {
                received.fetch_add(1, Ordering::SeqCst);
                passed_on.push((client, request));
                continue;
            }
            Request::ForwardEvent { .. } if let Reply::Nothing(received) = &reply => {
                received.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            Request::Connect { .. } => vec![Request::ConnectReply {
                server_major_protocol_version: 1,
                server_minor_protocol_version: 0,
            }],
            Request::Open { .. } => vec![Request::OpenReply {
                input_method_id: 1,
                im_attrs: vec![],
                ic_attrs: vec![],
            }],
            Request::EncodingNegotiation { .. } => vec![Request::EncodingNegotiationReply {
                input_method_id: 1,
                category: 0,
                index: 0,
            }],
            Request::GetImValues { .. } => vec![Request::GetImValuesReply {
                input_method_id: 1,
                im_attributes: vec![],
            }],
            Request::CreateIc { .. } => {
                input_contexts += 1;
                CONTEXTS.fetch_add(1, Ordering::SeqCst);
                vec![Request::CreateIcReply {
                    input_method_id: 1,
                    input_context_id: input_contexts,
                }]
            }
            Request::ForwardEvent {
                input_context_id,
                xev,
                ..
            } if xev.response_type == KEY_PRESS_EVENT && xev.detail != RETURN_KEY => {
                letters += 1;
                vec![draw_composition(
                    input_context_id,
                    i32::from(letters > 1),
                    &letters.to_string(),
                )]
            }
            Request::ForwardEvent { xev, .. } if xev.response_type != KEY_PRESS_EVENT => continue,
            Request::ForwardEvent {
                input_context_id, ..
            }
            | Request::ResetIc {
                input_context_id, ..
            } if letters > 0 => {
                let text = std::mem::take(&mut letters).to_string();
                let mut replies = vec![draw_composition(input_context_id, 1, "")];
                if sends_text {
                    replies.push(commit(input_context_id, text));
                }
                replies
            }
            _ => continue,
        };
        for reply in replies {
            answer(client, &reply)?;
        }
    }
}
