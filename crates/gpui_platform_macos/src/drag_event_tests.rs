use crate::events::{held_mouse_button, platform_input_from_native};
use gpui::{MouseButton, NavigationDirection, PlatformInput, px};
use objc2::rc::Retained;
use objc2_app_kit::NSEvent;
use objc2_core_graphics::{CGEvent, CGEventType, CGMouseButton};
use objc2_foundation::NSPoint;

/// AppKit sends `otherMouseDragged:` and no `mouseMoved:` while an extra button is held.
#[test]
fn the_pointer_moves_while_any_mouse_button_is_held() {
    for (number, pressed_button) in [
        (2, Some(MouseButton::Middle)),
        (3, Some(MouseButton::Navigate(NavigationDirection::Back))),
        (4, Some(MouseButton::Navigate(NavigationDirection::Forward))),
        (5, held_mouse_button(NSEvent::pressedMouseButtons())),
        (6, held_mouse_button(NSEvent::pressedMouseButtons())),
    ] {
        let event = CGEvent::new_mouse_event(
            None,
            CGEventType::OtherMouseDragged,
            NSPoint::new(10., 10.),
            CGMouseButton(number),
        )
        .unwrap();
        let event = NSEvent::eventWithCGEvent(&event).unwrap();
        // SAFETY: `event` is a live `NSEvent` for the whole call.
        let input = unsafe {
            platform_input_from_native(Retained::as_ptr(&event).cast_mut().cast(), Some(px(100.)))
        };
        let Some(PlatformInput::MouseMove(moved)) = input else {
            panic!("no move while button {number} is held");
        };
        assert_eq!(moved.pressed_button, pressed_button, "button {number}");
    }
}

/// A move without a button would end a drag that the left button still holds.
#[test]
fn a_drag_goes_on_when_an_untracked_button_is_held_too() {
    const BACK: MouseButton = MouseButton::Navigate(NavigationDirection::Back);
    const FORWARD: MouseButton = MouseButton::Navigate(NavigationDirection::Forward);

    for (pressed, held) in [
        (0, None),
        (1 << 5, None),
        (1 << 6 | 1 << 7, None),
        (1 << 5 | 1 << 0, Some(MouseButton::Left)),
        (1 << 5 | 1 << 1, Some(MouseButton::Right)),
        (1 << 5 | 1 << 2, Some(MouseButton::Middle)),
        (1 << 5 | 1 << 3, Some(BACK)),
        (1 << 5 | 1 << 4, Some(FORWARD)),
        (1 << 5 | 1 << 2 | 1 << 0, Some(MouseButton::Left)),
    ] {
        assert_eq!(held_mouse_button(pressed), held, "{pressed:#b}");
    }
}
