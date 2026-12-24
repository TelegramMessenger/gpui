use super::{Event, driver, probe, test};
use futures::StreamExt;
use gpui::{AsyncApp, Keystroke};
use objc2_app_kit::NSEventModifierFlags as Flags;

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

#[test]
fn the_clear_key_types_nothing() {
    let keystroke = Keystroke::parse("clear").unwrap().with_simulated_ime();
    assert_eq!(keystroke.key_char, None);
}
