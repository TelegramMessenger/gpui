use super::{Event, driver, probe, test};
use crate::{desktop::window_options, macos::native_view};
use futures::StreamExt;
use gpui::{
    AsyncApp, Focusable, KeyBinding, KeyUpEvent, Keystroke, NativeView, Window, actions, div,
    prelude::*,
};
use objc2::{class, msg_send, rc::Retained};
use objc2_app_kit::{NSEventModifierFlags as Flags, NSEventType, NSView};
use std::ptr::NonNull;

actions!(named_keys_test, [Reserved]);

#[test]
async fn menu_and_clear_keys_reach_the_focused_view(cx: &mut AsyncApp) {
    let (handle, mut events) = probe(cx).await;
    for (code, characters, flags, key) in [
        (110, "\u{10}", Flags::empty(), "menu"),
        (71, "\u{f739}", Flags::Function, "clear"),
    ] {
        driver::press_key(handle, code, characters, flags, cx).await;
        assert_eq!(events.next().await, Some(Event::KeyDown(key.into(), false)));
        assert_eq!(events.next().await, Some(Event::KeyUp(key.into())));
    }
}

#[test]
async fn a_key_released_while_command_is_held_reaches_the_focused_view(cx: &mut AsyncApp) {
    let (handle, mut events) = probe(cx).await;
    let flags = Flags::Command | Flags::Function;
    driver::release_key_through_app(handle, 123, "\u{f702}", flags, cx).await;
    // Another key, so that a missing release fails the test and doesn't block it.
    driver::press_f8(handle, cx).await;
    assert_eq!(events.next().await, Some(Event::KeyUp("left".into())));
    assert_eq!(
        events.next().await,
        Some(Event::KeyDown("f8".into(), false))
    );
}

/// The key at the left end of the digits, which has another name with Shift on every common layout.
const DIGIT_KEY: u16 = 18;

#[test]
async fn a_key_release_has_the_name_of_its_press(cx: &mut AsyncApp) {
    let mut windows = [probe(cx).await, probe(cx).await];
    let shift = (Flags::Shift, "!");
    let plain = (Flags::empty(), "1");

    let mut names = Vec::new();
    for (press, release, released_in) in [
        (shift, plain, 0),
        (plain, plain, 0),
        (plain, shift, 0),
        // The press can open a window, which then gets the release.
        (shift, plain, 1),
    ] {
        for (window, kind, (flags, characters)) in [
            (0, NSEventType::KeyDown, press),
            (released_in, NSEventType::KeyUp, release),
        ] {
            driver::send_key(windows[window].0, kind, DIGIT_KEY, characters, flags, cx).await;
        }
        let Ok(Event::KeyDown(pressed, false)) = windows[0].1.try_recv() else {
            panic!("expected the press");
        };
        let released = windows[released_in].1.try_recv();
        assert_eq!(released, Ok(Event::KeyUp(pressed.clone())));
        names.push(pressed);
    }
    assert_ne!(names[0], names[1], "the layout has one name for this key");
    assert_eq!(names[1], names[2]);
    assert_eq!(names[0], names[3]);
}

/// Shows an AppKit text view, and notes the keys that GPUI hears of.
struct Embedded {
    view: NativeView,
    pressed: usize,
    released: Vec<String>,
}

impl Render for Embedded {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_action(cx.listener(|this, _: &Reserved, _, _| this.pressed += 1))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| {
                this.released.push(event.keystroke.key.clone());
            }))
            .child(self.view.clone())
    }
}

#[test]
async fn a_key_taken_before_a_native_view_has_one_name(cx: &mut AsyncApp) {
    let (pressed, released) = ((Flags::Shift, "!"), (Flags::empty(), "1"));
    // The name depends on the keyboard layout.
    let (other_window, mut events) = probe(cx).await;
    driver::press_key(other_window, DIGIT_KEY, pressed.1, pressed.0, cx).await;
    let Some(Event::KeyDown(name, false)) = events.next().await else {
        panic!("expected the press");
    };

    // SAFETY: Native tests run on the main thread.
    let text: Retained<NSView> = unsafe { msg_send![class!(NSTextView), new] };
    let embedded = text.clone();
    let handle = cx
        .open_window(window_options(), move |window, cx| {
            // SAFETY: The text view is alive, and in no other view.
            let view =
                unsafe { NativeView::new(NonNull::from(&*embedded).cast(), window, cx) }.unwrap();
            view.reserve_action::<Reserved>();
            view.focus_handle(cx).focus(window, cx);
            cx.new(|_| Embedded {
                view,
                pressed: 0,
                released: Vec::new(),
            })
        })
        .await
        .unwrap();
    cx.update(|cx| {
        let binding = KeyBinding::load(&name, Box::new(Reserved), None, false, None, cx);
        cx.bind_keys([binding.unwrap()]);
    });
    let window = handle
        .update(cx, |_, window, _| native_view(window).window())
        .unwrap()
        .unwrap();
    // Until then, the keys would go to the GPUI view.
    driver::wait_for_keyboard(handle, &text, cx).await;

    for (kind, (flags, characters)) in [
        (NSEventType::KeyDown, pressed),
        (NSEventType::KeyUp, released),
    ] {
        window.sendEvent(&driver::key_event(
            &window, kind, DIGIT_KEY, characters, flags,
        ));
    }
    handle
        .update(cx, |this, _, _| {
            assert_eq!(this.pressed, 1);
            assert_eq!(this.released, [name]);
        })
        .unwrap();
}

#[test]
fn the_clear_key_types_nothing() {
    let keystroke = Keystroke::parse("clear").unwrap().with_simulated_ime();
    assert_eq!(keystroke.key_char, None);
}
