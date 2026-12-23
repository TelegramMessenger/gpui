use super::{input_window, test};
use crate::macos::native_view;
use futures::{StreamExt, channel::mpsc};
use gpui::{AsyncApp, MouseButton, MouseDownEvent, Window, div, prelude::*};
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
use objc2_foundation::NSPoint;

struct Presses(mpsc::UnboundedSender<(MouseButton, bool)>);

impl Render for Presses {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, _| {
                let _ = this.0.unbounded_send((event.button, event.first_mouse));
            }))
    }
}

#[test]
async fn only_the_press_that_focuses_the_window_is_the_first_mouse(cx: &mut AsyncApp) {
    let (sender, mut presses) = mpsc::unbounded();
    let handle = input_window(cx, move |_| Presses(sender)).await;
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let number = view.window().unwrap().windowNumber();
    let event = |kind, modifiers| {
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, NSPoint::new(64., 64.), modifiers, 0., number, None, 1, 1, 0.,
        ).unwrap()
    };
    let plain = NSEventModifierFlags::empty();
    let control = NSEventModifierFlags::Control;
    for (modifiers, focuses_window, expected) in [
        (plain, true, (MouseButton::Left, true)),
        (plain, false, (MouseButton::Left, false)),
        (control, true, (MouseButton::Right, false)),
        (plain, false, (MouseButton::Left, false)),
    ] {
        let down = event(NSEventType::LeftMouseDown, modifiers);
        // AppKit asks this before a left press in a window that isn't key.
        if focuses_window {
            assert!(view.acceptsFirstMouse(Some(&down)));
        }
        view.mouseDown(&down);
        view.mouseUp(&event(NSEventType::LeftMouseUp, modifiers));
        assert_eq!(
            presses.next().await,
            Some(expected),
            "{modifiers:?}, focuses the window: {focuses_window}"
        );
    }
}
