use gpui::{
    BackGestureEvent, GestureEvent, InputEvent, KeyEvent, LongPressEvent, ModifiersChangedEvent,
    MouseButton, MouseEvent, MouseExitEvent, PinchEvent, PlatformInput, TouchDragEvent, TouchEvent,
    TouchId,
};

#[test]
fn input_events_keep_their_markers_and_payloads() {
    fn gesture<T: GestureEvent + MouseEvent>() {}
    fn key<T: KeyEvent>(event: T) -> PlatformInput {
        event.to_platform_input()
    }

    gesture::<BackGestureEvent>();
    gesture::<LongPressEvent>();
    gesture::<PinchEvent>();
    gesture::<TouchDragEvent>();
    assert!(matches!(
        key(ModifiersChangedEvent::default()),
        PlatformInput::ModifiersChanged(_)
    ));
    let exit = MouseExitEvent {
        pressed_button: Some(MouseButton::Right),
        ..Default::default()
    };
    assert!(
        matches!(exit.to_platform_input(), PlatformInput::MouseExited(e) if e.pressed_button == Some(MouseButton::Right))
    );
    let touch = TouchEvent {
        id: TouchId(32),
        ..Default::default()
    };
    assert!(matches!(touch.to_platform_input(), PlatformInput::Touch(e) if e.id == TouchId(32)));
}
