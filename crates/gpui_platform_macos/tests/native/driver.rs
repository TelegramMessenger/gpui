use crate::input::{Probe, Wheel};
use crate::macos::native_view;
use futures::channel::oneshot;
use gpui::{AsyncApp, Pixels, Point, WindowHandle};
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSView, NSWindow};
use objc2_foundation::{NSPoint, NSString};

pub(super) async fn compose_acute_e<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    cx: &mut AsyncApp,
) {
    use objc2::msg_send;
    use objc2_foundation::{NSNotFound, NSRange};
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let current = NSRange::new(NSNotFound as usize, 0);
    let accent = NSString::from_str("´");
    let composed = NSString::from_str("é");
    // SAFETY: GPUI's retained NSView implements these NSTextInputClient methods.
    // Both NSStrings live for the duration of the synchronous messages.
    unsafe {
        let _: () = msg_send![&*view, setMarkedText: &*accent, selectedRange: NSRange::new(1, 0), replacementRange: current];
        let _: () = msg_send![&*view, insertText: &*composed, replacementRange: current];
    }
}

pub(super) async fn press_f8(handle: WindowHandle<Probe>, cx: &mut AsyncApp) {
    press_key(handle, 100, "\u{f70b}", NSEventModifierFlags::Function, cx).await;
}

pub(super) async fn press_key<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    code: u16,
    characters: &str,
    modifiers: NSEventModifierFlags,
    cx: &mut AsyncApp,
) {
    for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
        send_key(handle, kind, code, characters, modifiers, cx).await;
    }
}

/// Sends the press or the release of a key to the window's view.
pub(super) async fn send_key<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    kind: NSEventType,
    code: u16,
    characters: &str,
    modifiers: NSEventModifierFlags,
    cx: &mut AsyncApp,
) {
    // AppKit calls back into GPUI synchronously. Release the app borrow first.
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let event = key_event(&view.window().unwrap(), kind, code, characters, modifiers);
    if kind == NSEventType::KeyDown {
        view.keyDown(&event);
    } else {
        view.keyUp(&event);
    }
}

pub(super) fn key_event(
    window: &NSWindow,
    kind: NSEventType,
    code: u16,
    characters: &str,
    modifiers: NSEventModifierFlags,
) -> Retained<NSEvent> {
    let key = NSString::from_str(characters);
    NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        kind, NSPoint::default(), modifiers, 0., window.windowNumber(), None, &key, &key, false, code,
    ).unwrap()
}

/// Waits until `view` has the keyboard. An embedded view gets it with the first frame that shows it.
pub(super) async fn wait_for_keyboard<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    view: &NSView,
    cx: &mut AsyncApp,
) {
    let window = handle
        .update(cx, |_, window, _| native_view(window).window())
        .unwrap()
        .unwrap();
    while window.firstResponder().as_deref() != Some(&**view) {
        let (send, frame) = oneshot::channel();
        handle
            .update(cx, |_, window, _| {
                window.on_next_frame(move |_, _| {
                    let _ = send.send(());
                });
            })
            .unwrap();
        frame.await.unwrap();
    }
}

/// Sends the release of a key to the application, as AppKit does with an event from its queue.
pub(super) async fn release_key_through_app<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    code: u16,
    characters: &str,
    modifiers: NSEventModifierFlags,
    cx: &mut AsyncApp,
) {
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let window = view.window().unwrap();
    let event = key_event(&window, NSEventType::KeyUp, code, characters, modifiers);
    NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).sendEvent(&event);
}

/// Delivers a key press as `-[NSApplication sendEvent:]` does for the key
/// window, with the characters a keyboard layout produces for it: the window
/// is offered it as a key equivalent first, and receives it only if that
/// didn't handle it. The test window needn't be key.
pub(super) async fn press_layout_key<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    key_code: u16,
    characters: &str,
    characters_ignoring_modifiers: &str,
    modifiers: NSEventModifierFlags,
    cx: &mut AsyncApp,
) {
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let window = view.window().unwrap();
    let characters = NSString::from_str(characters);
    let ignoring = NSString::from_str(characters_ignoring_modifiers);
    for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
        let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind, NSPoint::default(), modifiers, 0., window.windowNumber(), None, &characters, &ignoring, false, key_code,
        ).unwrap();
        if kind == NSEventType::KeyUp || !window.performKeyEquivalent(&event) {
            window.sendEvent(&event);
        }
    }
}

pub(super) async fn drag<V: gpui::Render + 'static>(
    handle: WindowHandle<V>,
    start: Point<Pixels>,
    end: Point<Pixels>,
    cx: &mut AsyncApp,
) {
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let number = view.window().unwrap().windowNumber();
    let event = |kind, position: Point<Pixels>| {
        let location = NSPoint::new(
            position.x.as_f32().into(),
            view.bounds().size.height - f64::from(position.y.as_f32()),
        );
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind, location, NSEventModifierFlags::empty(), 0., number, None, 1, 1, 0.,
        ).unwrap()
    };
    view.mouseDown(&event(NSEventType::LeftMouseDown, start));
    if start != end {
        view.mouseDragged(&event(NSEventType::LeftMouseDragged, end));
    }
    view.mouseUp(&event(NSEventType::LeftMouseUp, end));
}

pub(super) async fn scroll(
    handle: WindowHandle<Probe>,
    position: Point<Pixels>,
    direction: Wheel,
    cx: &mut AsyncApp,
) {
    use objc2_core_graphics::{CGEvent, CGScrollEventUnit};
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let (vertical, horizontal) = match direction {
        Wheel::Up => (1, 0),
        Wheel::Down => (-1, 0),
        Wheel::Left => (0, 1),
        Wheel::Right => (0, -1),
    };
    let event =
        CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Line, 2, vertical, horizontal, 0)
            .unwrap();
    // An NSEvent made from a CGEvent has no window. Its locationInWindow is
    // in AppKit screen coordinates; Quartz instead measures from the top.
    let screen = objc2_app_kit::NSScreen::screens(objc2::MainThreadMarker::new().unwrap())
        .firstObject()
        .unwrap();
    let y = screen.frame().size.height - view.bounds().size.height + f64::from(position.y.as_f32());
    CGEvent::set_location(Some(&event), NSPoint::new(position.x.as_f32().into(), y));
    view.scrollWheel(&NSEvent::eventWithCGEvent(&event).unwrap());
}
