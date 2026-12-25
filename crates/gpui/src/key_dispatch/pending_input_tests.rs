use crate::{
    App, Bounds, Context, ElementInputHandler, Entity, EntityInputHandler, FocusHandle,
    InteractiveElement as _, IntoElement, KeyBinding, Modifiers, ParentElement as _, Pixels,
    PlatformInputHandler, PlatformWindow as _, Point, Render, Styled as _, TestAppContext,
    UTF16Selection, VisualTestContext, Window, canvas, div, window::PENDING_INPUT_TIMEOUT,
};
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};

actions!(pending_input_tests, [Chord]);

/// A text field that also counts how often `Chord` ran.
struct TextField {
    focus_handle: FocusHandle,
    text: String,
    selection: Range<usize>,
    marked: Option<Range<usize>>,
    chords: usize,
}

impl TextField {
    fn slice(&self, range: Range<usize>) -> String {
        let units: Vec<u16> = self.text.encode_utf16().collect();
        String::from_utf16_lossy(&units[range])
    }
}

impl Render for TextField {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let focus_handle = self.focus_handle.clone();
        div()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Chord, _, _| this.chords += 1))
            .child(canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    window.handle_input(&focus_handle, ElementInputHandler::new(bounds, view), cx);
                },
            ))
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        Some(self.slice(range))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selection.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone()
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        let range = range.unwrap_or(self.selection.clone());
        let length = self.text.encode_utf16().count();
        self.text = [
            self.slice(0..range.start).as_str(),
            text,
            self.slice(range.end..length).as_str(),
        ]
        .concat();
        let caret = range.start + text.encode_utf16().count();
        self.selection = caret..caret;
        self.marked = None;
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = range.as_ref().unwrap_or(&self.selection).start;
        self.replace_text_in_range(range, text, window, cx);
        self.marked = (!text.is_empty()).then_some(start..self.selection.end);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// Opens a focused text field with the bindings `j k` and `ctrl-x k`.
fn open_text_field(cx: &mut TestAppContext) -> (Entity<TextField>, VisualTestContext) {
    let window = cx.add_window(|_, cx| TextField {
        focus_handle: cx.focus_handle(),
        text: String::new(),
        selection: 0..0,
        marked: None,
        chords: 0,
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let field = window.root(&mut cx).unwrap();
    field.update_in(&mut cx, |field, window, cx| {
        window.focus(&field.focus_handle, cx);
        window.activate_window();
        cx.bind_keys(["j k", "ctrl-x k"].map(|keys| KeyBinding::new(keys, Chord, None)));
    });
    cx.run_until_parked();
    (field, cx)
}

async fn wait_for_timeout(cx: &mut VisualTestContext) {
    cx.executor().timer(PENDING_INPUT_TIMEOUT).await;
    cx.run_until_parked();
}

/// Returns the text and how often `Chord` ran, and clears both.
fn take_input(field: &Entity<TextField>, cx: &mut VisualTestContext) -> (String, usize) {
    field.update(cx, |field, _| {
        field.selection = 0..0;
        field.marked = None;
        (
            std::mem::take(&mut field.text),
            std::mem::take(&mut field.chords),
        )
    })
}

#[gpui::test]
async fn deactivating_the_window_ends_a_binding_without_a_timeout(cx: &mut TestAppContext) {
    let (field, mut cx) = open_text_field(cx);
    let cx = &mut cx;
    let reactivate = |cx: &mut VisualTestContext| {
        cx.deactivate_window();
        cx.update(|window, _: &mut App| window.activate_window());
        cx.run_until_parked();
    };

    cx.simulate_keystrokes("ctrl-x k");
    assert_eq!(take_input(&field, cx), (String::new(), 1));

    cx.simulate_keystrokes("ctrl-x");
    let changes = Rc::new(Cell::new(0));
    let observer = field.update_in(cx, |_, window, cx| {
        let changes = changes.clone();
        cx.observe_pending_input(window, move |_, window, _| {
            assert!(!window.has_pending_keystrokes());
            changes.set(changes.get() + 1);
        })
    });
    reactivate(cx);
    assert_eq!(changes.get(), 1);
    drop(observer);
    cx.simulate_keystrokes("k");
    assert_eq!(take_input(&field, cx), ("k".into(), 0));

    // A waiting character is still typed when its timeout ends.
    cx.simulate_keystrokes("j");
    reactivate(cx);
    wait_for_timeout(cx).await;
    assert_eq!(take_input(&field, cx), ("j".into(), 0));
}

#[gpui::test]
fn opening_an_app_menu_types_a_waiting_character(cx: &mut TestAppContext) {
    let (field, mut cx) = open_text_field(cx);
    let cx = &mut cx;
    // The platform calls this before it shows an app menu.
    let open_menu = |cx: &mut VisualTestContext| {
        cx.cx.update(|cx| cx.clear_pending_keystrokes());
        cx.run_until_parked();
    };

    cx.simulate_keystrokes("j");
    open_menu(cx);
    cx.simulate_keystrokes("k");
    assert_eq!(take_input(&field, cx), ("jk".into(), 0));

    cx.simulate_keystrokes("j");
    field.update_in(cx, |_, window, cx| {
        assert!(window.set_pending_input_timeout_paused(&cx.entity(), true, cx));
    });
    open_menu(cx);
    assert_eq!(take_input(&field, cx), ("j".into(), 0));

    // A shortcut that types nothing on its own is dropped.
    cx.simulate_keystrokes("ctrl-x");
    open_menu(cx);
    cx.simulate_keystrokes("k");
    assert_eq!(take_input(&field, cx), ("k".into(), 0));
}

#[gpui::test]
async fn a_tapped_modifier_keeps_a_binding_waiting(cx: &mut TestAppContext) {
    let (field, mut cx) = open_text_field(cx);
    let cx = &mut cx;
    let tap = |modifiers, cx: &mut VisualTestContext| {
        cx.simulate_modifiers_change(modifiers);
        cx.simulate_modifiers_change(Modifiers::default());
    };
    let observed = Rc::new(RefCell::new(Vec::new()));
    let _observer = cx.update(|_, cx| {
        let observed = observed.clone();
        cx.observe_keystrokes(move |event, _, _| {
            observed.borrow_mut().push(event.keystroke.key.clone());
        })
    });

    cx.simulate_keystrokes("ctrl-x");
    tap(Modifiers::control(), cx);
    cx.simulate_keystrokes("k");
    assert_eq!(take_input(&field, cx), (String::new(), 1));
    // The tap and `k`, but not `ctrl-x` on its own.
    assert_eq!(observed.take(), ["control", "k"]);

    // The tap doesn't restart the timeout.
    cx.simulate_keystrokes("j");
    cx.executor().timer(PENDING_INPUT_TIMEOUT / 2).await;
    tap(Modifiers::shift(), cx);
    assert_eq!(take_input(&field, cx), (String::new(), 0));
    cx.executor().timer(PENDING_INPUT_TIMEOUT / 2).await;
    cx.run_until_parked();
    assert_eq!(take_input(&field, cx), ("j".into(), 0));

    // A bound tap still ends the binding, and so does another modifier in a double tap.
    cx.update(|_, cx| {
        cx.bind_keys(["control", "shift shift"].map(|keys| KeyBinding::new(keys, Chord, None)));
    });
    cx.simulate_keystrokes("j");
    tap(Modifiers::control(), cx);
    assert_eq!(take_input(&field, cx), ("j".into(), 1));
    for modifiers in [Modifiers::shift(), Modifiers::alt(), Modifiers::shift()] {
        tap(modifiers, cx);
    }
    assert_eq!(take_input(&field, cx), (String::new(), 0));
}

#[gpui::test]
fn input_method_text_goes_after_a_waiting_character(cx: &mut TestAppContext) {
    let (field, mut cx) = open_text_field(cx);
    let cx = &mut cx;
    let input_method = |cx: &mut VisualTestContext, f: fn(&mut PlatformInputHandler)| {
        let window = cx.update(|window, _| window.window_handle());
        let mut window = cx.platform().expect_window(window);
        let mut handler = window.take_input_handler().unwrap();
        f(&mut handler);
        window.set_input_handler(handler);
    };

    cx.simulate_keystrokes("j");
    input_method(cx, |handler| handler.replace_text_in_range(None, "é"));
    cx.simulate_keystrokes("k");
    assert_eq!(take_input(&field, cx), ("jék".into(), 0));

    cx.simulate_keystrokes("j");
    input_method(cx, |handler| {
        handler.replace_and_mark_text_in_range(None, "´", None)
    });
    let marked = field.update(cx, |field, _| field.marked.clone());
    assert_eq!(marked, Some(1..2));
    assert_eq!(take_input(&field, cx), ("j´".into(), 0));

    // Input methods also report that they show nothing.
    cx.simulate_keystrokes("j");
    input_method(cx, |handler| {
        handler.replace_and_mark_text_in_range(None, "", None)
    });
    cx.simulate_keystrokes("k ctrl-x");
    input_method(cx, |handler| handler.replace_text_in_range(None, "é"));
    cx.simulate_keystrokes("k");
    assert_eq!(take_input(&field, cx), ("é".into(), 2));
}

#[gpui::test]
fn a_field_that_gets_the_focus_back_accepts_text(cx: &mut TestAppContext) {
    let (field, mut cx) = open_text_field(cx);
    let cx = &mut cx;
    field.update_in(cx, |_, window, cx| {
        cx.on_focus_lost(window, |field, window, cx| {
            window.focus(&field.focus_handle, cx)
        })
        .detach();
    });
    cx.run_frame();

    let not_shown = cx.update(|window, cx| {
        let search = cx.focus_handle();
        window.focus(&search, cx);
        search
    });
    for _ in 0..3 {
        cx.run_frame();
    }
    cx.update(|window, _| assert!(!not_shown.is_focused(window)));
    cx.simulate_input("a");
    assert_eq!(take_input(&field, cx), ("a".into(), 0));
}
