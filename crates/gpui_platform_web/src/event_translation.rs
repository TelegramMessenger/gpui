use gpui::{
    Bounds, CursorStyle, Modifiers, MouseButton, Pixels, Point, ScrollDelta, Size, TouchId, point,
    px, size,
};
use gpui_util::collections::FxHashMap;
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
pub(crate) struct TouchIds {
    next: u64,
    active: FxHashMap<i32, TouchId>,
}

impl TouchIds {
    pub(crate) fn start(&mut self, pointer_id: i32) -> Option<TouchId> {
        let next = self.next.checked_add(1)?;
        let touch_id = TouchId(self.next);
        self.next = next;
        self.active.insert(pointer_id, touch_id);
        Some(touch_id)
    }

    pub(crate) fn active(&self, pointer_id: i32) -> Option<TouchId> {
        self.active.get(&pointer_id).copied()
    }

    pub(crate) fn end(&mut self, pointer_id: i32) -> Option<TouchId> {
        self.active.remove(&pointer_id)
    }
}

/// `keyCode` of a key press that an input method is handling.
const INPUT_METHOD_KEY_CODE: u32 = 229;

/// Whether an input method has taken a key press, so that GPUI must not act on it too.
///
/// `isComposing` cannot tell: it is still false for the key that starts a composition, and
/// Safari clears it before the key that commits one.
pub(crate) fn input_method_handles_key(key_code: u32) -> bool {
    key_code == INPUT_METHOD_KEY_CODE
}

/// Outside macOS, browsers can report AltGr as Control+Alt.
pub(crate) fn modifiers_allow_key_char(modifiers: Modifiers, is_mac: bool) -> bool {
    !modifiers.platform && !modifiers.function && (!modifiers.control || (!is_mac && modifiers.alt))
}

/// Plain Alt outside macOS can name a character without inserting it.
pub(crate) fn keystroke_inserts_text(modifiers: Modifiers, is_mac: bool) -> bool {
    modifiers_allow_key_char(modifiers, is_mac) && (is_mac || !modifiers.alt || modifiers.control)
}

/// The text that a key with this DOM `key` value types. Named keys such as `Enter` are
/// longer than one character. A non-ASCII character that an input method is composing
/// with is left to the composition events.
pub(crate) fn key_char_from_dom_key(key: &str, key_code: u32) -> Option<String> {
    if key.is_ascii() {
        return (key.len() == 1).then(|| key.to_string());
    }
    (key_code != INPUT_METHOD_KEY_CODE && key.graphemes(true).next() == Some(key))
        .then(|| key.to_string())
}

/// Names an Option key press on Apple platforms by the letter, digit or space of its key, as
/// GPUI's macOS platform does. Browsers report the character that Option types, so `alt-b`
/// arrives as `alt-∫`.
pub(crate) fn name_option_key(
    key: String,
    key_code: u32,
    modifiers: Modifiers,
    is_mac: bool,
) -> String {
    // Named keys such as `left` keep their name.
    if !is_mac || !modifiers.alt || key.chars().count() != 1 {
        return key;
    }
    // `keyCode` follows the keyboard layout, which `code` does not.
    match char::from_u32(key_code) {
        Some(letter @ 'A'..='Z') => letter.to_ascii_lowercase().to_string(),
        // With Shift, the key types a symbol that `keyCode` does not tell.
        Some(digit @ '0'..='9') if !modifiers.shift => digit.to_string(),
        Some(' ') => "space".to_string(),
        _ => key,
    }
}

/// Drops Shift from symbol keystrokes, as GPUI's Linux platform does.
pub(crate) fn keystroke_modifiers(key: &str, mut modifiers: Modifiers) -> Modifiers {
    // Browsers report the shifted character as the key (Shift+1 arrives as `!`),
    // so keeping Shift would produce `shift-!`, which never matches a `!`
    // binding. Shift stays on letters, where it distinguishes case, and on named
    // keys such as `tab` and `enter`.
    if modifiers.shift && key.chars().count() == 1 && key.to_lowercase() == key.to_uppercase() {
        modifiers.shift = false;
    }
    modifiers
}

/// Names a key by its US layout character when the active layout types another script, as
/// GPUI's other platforms do. Without this, `ctrl-c` arrives as `ctrl-с` on a Russian layout.
///
/// Latin letters such as `ö` keep their own name.
pub(crate) fn latin_key(key: String, code: &str, shift: bool) -> String {
    let mut characters = key.chars();
    let (Some(character), None) = (characters.next(), characters.next()) else {
        return key;
    };
    // Several scripts share the Arabic digits, so they belong to none.
    if matches!(
        character.script(),
        Script::Latin | Script::Common | Script::Inherited
    ) && !matches!(character, '\u{660}'..='\u{669}')
    {
        return key;
    }
    if let Some(letter) = code.strip_prefix("Key") {
        return letter.to_lowercase();
    }
    if let Some(digit) = code.strip_prefix("Digit").filter(|_| !shift) {
        return digit.to_string();
    }
    match (code, shift) {
        ("Digit1", true) => "!",
        ("Digit2", true) => "@",
        ("Digit3", true) => "#",
        ("Digit4", true) => "$",
        ("Digit5", true) => "%",
        ("Digit6", true) => "^",
        ("Digit7", true) => "&",
        ("Digit8", true) => "*",
        ("Digit9", true) => "(",
        ("Digit0", true) => ")",
        ("Minus", false) => "-",
        ("Minus", true) => "_",
        ("Equal", false) => "=",
        ("Equal", true) => "+",
        ("BracketLeft", false) => "[",
        ("BracketLeft", true) => "{",
        ("BracketRight", false) => "]",
        ("BracketRight", true) => "}",
        ("Semicolon", false) => ";",
        ("Semicolon", true) => ":",
        ("Quote", false) => "'",
        ("Quote", true) => "\"",
        ("Backquote", false) => "`",
        ("Backquote", true) => "~",
        ("Backslash", false) => "\\",
        ("Backslash", true) => "|",
        ("Comma", false) => ",",
        ("Comma", true) => "<",
        ("Period", false) => ".",
        ("Period", true) => ">",
        ("Slash", false) => "/",
        ("Slash", true) => "?",
        _ => return key,
    }
    .to_string()
}

/// The GPUI name of a DOM key that the native platforms don't call by its DOM name.
pub(crate) fn renamed_key_from_dom_key(dom_key: &str) -> Option<&'static str> {
    match dom_key {
        "ContextMenu" => Some("menu"),
        "BrowserBack" => Some("back"),
        "BrowserForward" => Some("forward"),
        _ => None,
    }
}

/// Whether the key name of a keyboard event is not a keystroke by itself.
pub(crate) fn is_modifier_only_key(key: &str) -> bool {
    matches!(
        key,
        "control"
            | "alt"
            | "altgraph"
            | "fn"
            | "fnlock"
            | "numlock"
            | "scrolllock"
            | "shift"
            | "platform"
            | "capslock"
            | "compose"
            | "process"
    )
}

/// Whether a `keydown` event should be left to the hidden input element so the
/// software keyboard edits the mirror itself and delivers `beforeinput`/`input`.
///
/// Editing keys with `Shift` held (`Shift+Enter`, `Shift+Backspace`,
/// `Shift+Delete`) are dispatched to GPUI directly instead: letting them reach
/// the mirror drops the `Shift` modifier (for example, `beforeinput` turns
/// `Shift+Enter` into a plain `enter` keystroke).
pub(crate) fn should_defer_keydown_to_ime_mirror(
    touch_input: bool,
    virtual_keyboard_enabled: bool,
    has_input_handler: bool,
    key: &str,
    key_char: Option<&str>,
    modifiers: Modifiers,
) -> bool {
    touch_input
        && virtual_keyboard_enabled
        && has_input_handler
        && !modifiers.platform
        && !modifiers.control
        && !modifiers.alt
        && (key_char.is_some()
            || (!modifiers.shift && matches!(key, "backspace" | "delete" | "enter")))
}

/// Whether the hidden input element would send a key to GPUI a second time if a key press
/// that was already dispatched kept its default action.
pub(crate) fn input_element_repeats_key(key: &str) -> bool {
    // The element turns `Enter` into a line break, and `beforeinput` dispatches that as `enter`
    // without the modifiers.
    key == "enter"
}

/// Text read from the browser's clipboard, with the line endings that GPUI text uses.
pub(crate) fn clipboard_text(text: String) -> String {
    // Browsers can hand over the CRLF of the Windows clipboard.
    text.replace("\r\n", "\n")
}

/// The CSS `cursor` value for a GPUI cursor style.
pub(crate) fn css_cursor(style: CursorStyle) -> &'static str {
    match style {
        CursorStyle::Arrow => "default",
        CursorStyle::IBeam => "text",
        CursorStyle::Crosshair => "crosshair",
        CursorStyle::ClosedHand => "grabbing",
        CursorStyle::OpenHand => "grab",
        CursorStyle::PointingHand => "pointer",
        CursorStyle::ResizeLeft | CursorStyle::ResizeRight | CursorStyle::ResizeLeftRight => {
            "ew-resize"
        }
        CursorStyle::ResizeUp | CursorStyle::ResizeDown | CursorStyle::ResizeUpDown => "ns-resize",
        CursorStyle::ResizeUpLeftDownRight => "nwse-resize",
        CursorStyle::ResizeUpRightDownLeft => "nesw-resize",
        CursorStyle::ResizeColumn => "col-resize",
        CursorStyle::ResizeRow => "row-resize",
        CursorStyle::IBeamCursorForVerticalLayout => "vertical-text",
        CursorStyle::OperationNotAllowed => "not-allowed",
        CursorStyle::DragLink => "alias",
        CursorStyle::DragCopy => "copy",
        CursorStyle::ContextualMenu => "context-menu",
    }
}

/// The button and modifiers of a mouse press. On Apple platforms Ctrl+click is a right click,
/// as in GPUI's macOS platform.
pub(crate) fn mouse_press(
    button: MouseButton,
    mut modifiers: Modifiers,
    is_mac: bool,
) -> (MouseButton, Modifiers) {
    if is_mac && button == MouseButton::Left && modifiers.control {
        modifiers.control = false;
        return (MouseButton::Right, modifiers);
    }
    (button, modifiers)
}

/// The button and modifiers of a release that ends a press reported as `pressed`.
pub(crate) fn mouse_release(
    pressed: Option<MouseButton>,
    button: MouseButton,
    mut modifiers: Modifiers,
    is_mac: bool,
) -> (MouseButton, Modifiers) {
    // The browser names the physical button, and Control may no longer be held.
    if is_mac && button == MouseButton::Left && pressed == Some(MouseButton::Right) {
        modifiers.control = false;
        return (MouseButton::Right, modifiers);
    }
    (button, modifiers)
}

/// The scroll delta of a wheel event with this DOM `deltaMode` in a window of `page` size.
/// The DOM and GPUI scroll in opposite directions.
pub(crate) fn wheel_delta(
    delta_mode: u32,
    x: f64,
    y: f64,
    sideways: bool,
    page: Size<Pixels>,
) -> ScrollDelta {
    let (x, y) = if sideways && x == 0. { (y, x) } else { (x, y) };
    let (x, y) = (-x as f32, -y as f32);
    match delta_mode {
        1 => ScrollDelta::Lines(point(x, y)),
        // One screen at a time, a mouse setting on Windows.
        2 => ScrollDelta::Pixels(point(page.width * x, page.height * y)),
        _ => ScrollDelta::Pixels(point(px(x), px(y))),
    }
}

/// Where to put the hidden input element in the page's viewport, so that an input method shows
/// its candidates at `caret`. `caret` is relative to the canvas, and `canvas` to the viewport.
pub(crate) fn ime_mirror_bounds(caret: Bounds<Pixels>, canvas: Bounds<Pixels>) -> Bounds<Pixels> {
    // The caret may be scrolled out of view. The candidates then stay at the canvas edge.
    let x = caret.origin.x.min(canvas.size.width).max(px(0.));
    let y = caret
        .origin
        .y
        .min(canvas.size.height - caret.size.height)
        .max(px(0.));
    Bounds::new(
        point(canvas.origin.x + x, canvas.origin.y + y),
        size(px(1.), caret.size.height.max(px(1.))),
    )
}

pub(crate) struct ClickState {
    last_button: MouseButton,
    last_position: Point<Pixels>,
    last_time: f64,
    current_count: usize,
    /// The count of the last press of each button, for its release. Another button can be
    /// pressed before then.
    press_counts: FxHashMap<MouseButton, usize>,
}

impl Default for ClickState {
    fn default() -> Self {
        Self {
            last_button: MouseButton::Left,
            last_position: Point::default(),
            last_time: 0.0,
            current_count: 0,
            press_counts: FxHashMap::default(),
        }
    }
}

impl ClickState {
    pub(crate) fn register_click(
        &mut self,
        button: MouseButton,
        position: Point<Pixels>,
        time: f64,
    ) -> usize {
        let distance = ((f32::from(position.x) - f32::from(self.last_position.x)).powi(2)
            + (f32::from(position.y) - f32::from(self.last_position.y)).powi(2))
        .sqrt();

        if self.current_count > 0
            && button == self.last_button
            && (0.0..400.0).contains(&(time - self.last_time))
            && distance < 5.0
        {
            self.current_count += 1;
        } else {
            self.current_count = 1;
        }

        self.last_button = button;
        self.last_position = position;
        self.last_time = time;
        self.press_counts.insert(button, self.current_count);
        self.current_count
    }

    pub(crate) fn release_count(&self, button: MouseButton) -> usize {
        self.press_counts
            .get(&button)
            .copied()
            .unwrap_or(self.current_count)
    }
}

/// Each DOM `button` number with its bit in DOM `buttons`, in the order that picks the button
/// of a drag: left, right, middle, back, forward.
const DOM_BUTTONS: [(i16, u16); 5] = [(0, 1), (2, 2), (1, 4), (3, 8), (4, 16)];

/// Whether a `pointermove` reports `button` as newly pressed (`true`) or released (`false`),
/// given the DOM `buttons` that were held before it and are held now. Browsers send
/// `pointerdown` only for the first button held and `pointerup` only for the last.
pub(crate) fn chorded_press(held: u16, button: i16, buttons: u16) -> Option<bool> {
    // A move that changes no button has a `button` of -1.
    let (_, bit) = DOM_BUTTONS
        .into_iter()
        .find(|&(number, _)| number == button)?;
    // With nothing held, the press started outside the canvas.
    (held != 0 && (held ^ buttons) & bit != 0).then_some(buttons & bit != 0)
}

/// The DOM `button` to report as pressed while the DOM `buttons` are held.
pub(crate) fn held_button(buttons: u16) -> Option<i16> {
    DOM_BUTTONS
        .into_iter()
        .find_map(|(button, bit)| (buttons & bit != 0).then_some(button))
}

pub(crate) struct ChordedButton {
    pub(crate) button: MouseButton,
    pub(crate) modifiers: Modifiers,
    pub(crate) held: Option<MouseButton>,
}

pub(crate) fn chorded_button(
    pressed: bool,
    physical: MouseButton,
    held: Option<MouseButton>,
    previous: Option<MouseButton>,
    modifiers: Modifiers,
    is_mac: bool,
) -> ChordedButton {
    let (button, modifiers) = if pressed {
        mouse_press(physical, modifiers, is_mac)
    } else {
        mouse_release(previous, physical, modifiers, is_mac)
    };
    // В DOM остаётся физическая левая кнопка, даже если GPUI уже получил правую.
    let held = match held {
        Some(MouseButton::Left) if physical == MouseButton::Left => Some(button),
        Some(MouseButton::Left) => previous.or(held),
        _ => held,
    };
    ChordedButton {
        button,
        modifiers,
        held,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_modifiers_distinguish_alt_gr_from_shortcuts() {
        let alt = Modifiers::alt();
        let ctrl = Modifiers::control();
        let meta = Modifiers::super_key();
        let alt_gr = ctrl | alt;
        for (mods, mac, key_char, insert) in [
            (meta | alt_gr, false, false, false),
            (meta | alt_gr, true, false, false),
            (Modifiers::function() | alt_gr, false, false, false),
            (alt_gr, false, true, true),
            (Modifiers::shift() | alt_gr, false, true, true),
            (alt_gr, true, false, false),
            (alt, true, true, true),
            (alt, false, true, false),
            (ctrl, false, false, false),
            (meta, false, false, false),
            (Modifiers::shift(), false, true, true),
        ] {
            assert_eq!(
                (
                    modifiers_allow_key_char(mods, mac),
                    keystroke_inserts_text(mods, mac)
                ),
                (key_char, insert),
                "{mods:?}, mac={mac}"
            );
        }
    }

    #[test]
    fn browser_pointer_id_reuse_gets_a_new_touch_id() {
        let mut touch_ids = TouchIds::default();
        let first = touch_ids.start(7).expect("first touch id");
        let concurrent = touch_ids.start(8).expect("concurrent touch id");

        assert_ne!(first, concurrent);
        assert_eq!(touch_ids.active(7), Some(first));
        assert_eq!(touch_ids.end(7), Some(first));
        assert_eq!(touch_ids.active(7), None);

        let reused = touch_ids.start(7).expect("reused pointer touch id");
        assert_ne!(reused, first);
        assert_ne!(reused, concurrent);
    }

    #[test]
    fn non_ascii_keys_type_their_character() {
        let key_chars = [
            ("a", 65),
            ("é", 50),
            ("ф", 65),
            ("€", 69),
            // An input method is composing with this one.
            ("ㅎ", 229),
            ("Enter", 13),
        ]
        .map(|(key, key_code)| key_char_from_dom_key(key, key_code));

        assert_eq!(
            key_chars.each_ref().map(Option::as_deref),
            [Some("a"), Some("é"), Some("ф"), Some("€"), None, None]
        );
    }

    #[test]
    fn combining_keys_preserve_the_whole_character() {
        let key = "ḍ̇";
        assert_eq!(key_char_from_dom_key(key, 68).as_deref(), Some(key));
        assert_eq!(key_char_from_dom_key(key, 229), None);
        assert_eq!(key_char_from_dom_key("Dead", 0), None);
    }

    #[test]
    fn clipboard_line_endings_become_line_feeds() {
        // Windows separates lines with CRLF. A lone CR is part of the text.
        let text = clipboard_text("first\r\nsecond\nthird\rfourth\r\n".to_string());
        assert_eq!(text, "first\nsecond\nthird\rfourth\n");
    }

    #[test]
    fn keys_of_an_input_method_are_left_to_it() {
        // macOS browsers name the key, such as `n` or `Enter`, but report this code.
        assert!(input_method_handles_key(229));
        for key_code in [8, 13, 27, 78] {
            assert!(!input_method_handles_key(key_code), "{key_code}");
        }
    }

    #[test]
    fn shift_is_dropped_only_from_symbol_keys() {
        let shift = Modifiers::shift();
        assert_eq!(keystroke_modifiers("!", shift), Modifiers::none());
        assert_eq!(keystroke_modifiers("?", shift), Modifiers::none());
        assert_eq!(keystroke_modifiers("a", shift), shift);
        assert_eq!(keystroke_modifiers("tab", shift), shift);
        let control_shift = Modifiers::control_shift();
        assert_eq!(
            keystroke_modifiers("!", control_shift),
            Modifiers::control()
        );
    }

    #[test]
    fn option_keys_on_apple_platforms_are_named_by_their_key() {
        let alt = Modifiers::alt();
        let alt_shift = Modifiers { shift: true, ..alt };
        let command_alt = Modifiers {
            platform: true,
            ..alt
        };
        // What browsers report for Option keys of a US layout: `key` and `keyCode`.
        for (key, key_code, modifiers, expected) in [
            ("∫", 66, alt, "b"),
            ("ı", 66, alt_shift, "b"),
            ("ƒ", 70, command_alt, "f"),
            ("¡", 49, alt, "1"),
            // With Shift, the key types a symbol that `keyCode` does not tell.
            ("⁄", 49, alt_shift, "⁄"),
            ("\u{a0}", 32, alt, "space"),
            ("left", 37, alt, "left"),
            ("…", 186, alt, "…"),
            ("!", 49, Modifiers::shift(), "!"),
        ] {
            let name = name_option_key(key.to_string(), key_code, modifiers, true);
            assert_eq!(name, expected, "{key}");
        }
        // Elsewhere the reported character is the key, as with AltGr.
        let alt_gr = Modifiers {
            control: true,
            ..alt
        };
        assert_eq!(name_option_key("@".to_string(), 81, alt_gr, false), "@");
    }

    #[test]
    fn keys_of_other_scripts_are_named_by_the_us_layout() {
        for (key, code, shift, expected) in [
            ("с", "KeyC", false, "c"),
            ("ψ", "KeyC", false, "c"),
            ("ㅎ", "KeyG", false, "g"),
            ("б", "Comma", false, ","),
            ("б", "Comma", true, "<"),
            // The digits of Persian, Arabic and Hindi layouts, and a Thai layout.
            ("۱", "Digit1", false, "1"),
            ("٢", "Digit2", false, "2"),
            ("३", "Digit3", false, "3"),
            ("จ", "Digit0", false, "0"),
            ("๑", "Digit2", true, "@"),
            ("ข", "Minus", false, "-"),
            ("ช", "Equal", false, "="),
            // A tone mark, which is not a letter.
            ("\u{e48}", "KeyJ", false, "j"),
            ("ö", "Semicolon", false, "ö"),
            ("ß", "Minus", false, "ß"),
            ("é", "Digit2", false, "é"),
            ("№", "Digit3", true, "№"),
            ("a", "KeyQ", false, "a"),
            ("enter", "Enter", false, "enter"),
        ] {
            assert_eq!(latin_key(key.to_string(), code, shift), expected, "{key}");
        }
    }

    #[test]
    fn modifier_keys_are_not_keystrokes() {
        // DOM key names, lowercased as `dom_key_to_gpui_key` does.
        for key in [
            "Control",
            "Alt",
            "Shift",
            "CapsLock",
            "AltGraph",
            "Fn",
            "FnLock",
            "NumLock",
            "ScrollLock",
        ] {
            assert!(is_modifier_only_key(&key.to_lowercase()), "{key}");
        }
        for key in ["a", "enter", "@"] {
            assert!(!is_modifier_only_key(key), "{key}");
        }
    }

    #[test]
    fn menu_and_browser_keys_have_their_native_names() {
        for (dom_key, name) in [
            ("ContextMenu", "menu"),
            ("BrowserBack", "back"),
            ("BrowserForward", "forward"),
        ] {
            assert_eq!(renamed_key_from_dom_key(dom_key), Some(name), "{dom_key}");
        }
        assert_eq!(renamed_key_from_dom_key("PageUp"), None);
    }

    #[test]
    fn shifted_editing_keys_are_not_deferred_to_the_ime_mirror() {
        let none = Modifiers::none();
        let shift = Modifiers::shift();

        let plain = ["enter", "backspace", "delete"]
            .map(|key| should_defer_keydown_to_ime_mirror(true, true, true, key, None, none));
        assert_eq!(plain, [true, true, true]);

        let shifted = ["enter", "backspace", "delete"]
            .map(|key| should_defer_keydown_to_ime_mirror(true, true, true, key, None, shift));
        assert_eq!(shifted, [false, false, false]);

        for (key, key_char, modifiers) in [
            ("a", Some("a"), none),
            ("a", Some("A"), shift),
            ("!", Some("!"), shift),
            ("space", Some(" "), none),
            ("space", Some(" "), shift),
        ] {
            assert!(
                should_defer_keydown_to_ime_mirror(true, true, true, key, key_char, modifiers),
                "{modifiers:?} {key} ({key_char:?}) should defer to IME mirror"
            );
        }

        for key in ["tab", "escape", "left"] {
            assert!(
                !should_defer_keydown_to_ime_mirror(true, true, true, key, None, none),
                "{key} should not defer to IME mirror"
            );
        }
    }

    #[test]
    fn ime_mirror_deferral_requires_touch_input_and_no_shortcut_modifiers() {
        let none = Modifiers::none();

        for modifiers in [
            Modifiers::control(),
            Modifiers::alt(),
            Modifiers::super_key(),
            Modifiers::control_shift(),
            Modifiers::control() | Modifiers::alt(),
        ] {
            assert!(
                !should_defer_keydown_to_ime_mirror(true, true, true, "a", Some("a"), modifiers),
                "{modifiers:?} + char should not defer to IME mirror"
            );
            assert!(
                !should_defer_keydown_to_ime_mirror(true, true, true, "enter", None, modifiers),
                "{modifiers:?} + enter should not defer to IME mirror"
            );
        }

        for (touch_input, virtual_keyboard_enabled, has_input_handler) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            assert!(
                !should_defer_keydown_to_ime_mirror(
                    touch_input,
                    virtual_keyboard_enabled,
                    has_input_handler,
                    "a",
                    Some("a"),
                    none,
                ),
                "char should not defer when touch={touch_input}, vk={virtual_keyboard_enabled}, handler={has_input_handler}"
            );
            assert!(
                !should_defer_keydown_to_ime_mirror(
                    touch_input,
                    virtual_keyboard_enabled,
                    has_input_handler,
                    "enter",
                    None,
                    none,
                ),
                "enter should not defer when touch={touch_input}, vk={virtual_keyboard_enabled}, handler={has_input_handler}"
            );
        }
    }

    #[test]
    fn a_dispatched_enter_does_not_reach_the_input_element() {
        // The element would turn it into a line break, which `beforeinput` dispatches as
        // another `enter`.
        assert!(input_element_repeats_key("enter"));
        // The element's default editing is how unbound editing keys work.
        for key in ["backspace", "delete", "left", "tab", "space", "a"] {
            assert!(!input_element_repeats_key(key), "{key}");
        }
    }

    #[test]
    fn diagonal_resize_cursors_follow_their_direction() {
        assert_eq!(
            css_cursor(CursorStyle::ResizeUpLeftDownRight),
            "nwse-resize"
        );
        assert_eq!(
            css_cursor(CursorStyle::ResizeUpRightDownLeft),
            "nesw-resize"
        );
    }

    #[test]
    fn click_sequences_require_a_valid_prior_click_and_elapsed_time() {
        let origin = Point::default();

        let mut clicks = ClickState::default();
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 100.), 1);
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 50.), 1);

        let mut clicks = ClickState::default();
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 100.), 1);
        assert_eq!(
            clicks.register_click(MouseButton::Left, origin, f64::NAN),
            1
        );
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 200.), 1);

        let mut clicks = ClickState::default();
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 100.), 1);
        assert_eq!(
            clicks.register_click(MouseButton::Left, point(px(f32::NAN), px(0.)), 200.),
            1
        );
    }

    #[test]
    fn click_sequences_count_double_and_triple_clicks_and_reset_at_boundaries() {
        let origin = Point::default();
        let mut clicks = ClickState::default();
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 100.), 1);
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 200.), 2);
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 300.), 3);
        assert_eq!(clicks.register_click(MouseButton::Left, origin, 700.), 1);
        assert_eq!(
            clicks.register_click(MouseButton::Left, point(px(5.), px(0.)), 800.),
            1
        );
        assert_eq!(clicks.register_click(MouseButton::Right, origin, 900.), 1);
    }

    #[test]
    fn first_click_at_origin_does_not_continue_the_default_sequence() {
        let mut clicks = ClickState::default();
        assert_eq!(
            clicks.register_click(MouseButton::Left, Point::default(), 100.),
            1
        );
    }

    #[test]
    fn a_click_with_another_button_starts_a_new_sequence() {
        let mut clicks = ClickState::default();
        let position = Point::default();
        let counts = [MouseButton::Right, MouseButton::Left, MouseButton::Left]
            .map(|button| clicks.register_click(button, position, 1_000.));
        assert_eq!(counts, [1, 1, 2]);
    }

    #[test]
    fn a_release_has_the_click_count_of_its_own_press() {
        let position = point(px(10.), px(10.));
        let mut clicks = ClickState::default();
        clicks.register_click(MouseButton::Left, position, 1_000.);
        clicks.register_click(MouseButton::Left, position, 1_100.);
        clicks.register_click(MouseButton::Right, position, 1_150.);
        assert_eq!(
            [MouseButton::Left, MouseButton::Right].map(|button| clicks.release_count(button)),
            [2, 1]
        );
    }

    #[test]
    fn buttons_that_change_during_a_press_are_reported() {
        // Left press (`pointerdown`), right press, a plain move, then the left release. The
        // last three arrive as `pointermove`, and the right release as `pointerup`.
        let mut held = 1;
        let moves = [(2, 3), (-1, 3), (0, 2)].map(|(button, buttons)| {
            let press = chorded_press(held, button, buttons);
            held = buttons;
            (press, held_button(buttons))
        });
        assert_eq!(
            moves,
            [
                (Some(true), Some(0)),
                (None, Some(0)),
                (Some(false), Some(2))
            ]
        );

        // The middle button is `button` 1 and the third bit of `buttons`.
        assert_eq!(chorded_press(1, 1, 5), Some(true));
        assert_eq!(held_button(4), Some(1));
        // A press that started outside the canvas, and a button that did not change.
        assert_eq!(chorded_press(0, 0, 1), None);
        assert_eq!(chorded_press(1, 0, 1), None);
    }

    #[test]
    fn shift_turns_the_wheel_sideways() {
        let pixels =
            |x, y, shift| wheel_delta(0, x, y, shift, Size::default()).pixel_delta(px(20.));
        assert_eq!(pixels(0., 3., true), point(px(-3.), px(0.)));
        assert_eq!(pixels(0., 3., false), point(px(0.), px(-3.)));
        assert_eq!(pixels(1., 3., true), point(px(-1.), px(-3.)));
    }

    #[test]
    fn a_page_of_wheel_scrolling_is_the_window_size() {
        let page = gpui::size(px(800.), px(600.));
        let pixels = |mode| wheel_delta(mode, 0., 1., false, page).pixel_delta(px(20.));
        assert_eq!(pixels(0), point(px(0.), px(-1.)));
        assert_eq!(pixels(1), point(px(0.), px(-20.)));
        assert_eq!(pixels(2), point(px(0.), px(-600.)));
    }

    #[test]
    fn the_input_element_follows_the_caret_of_a_composition() {
        let canvas = Bounds::new(point(px(10.), px(20.)), size(px(800.), px(600.)));
        let placed = |x, y| {
            let caret = Bounds::new(point(px(x), px(y)), size(px(2.), px(18.)));
            ime_mirror_bounds(caret, canvas)
        };

        let expected = Bounds::new(point(px(110.), px(220.)), size(px(1.), px(18.)));
        assert_eq!(placed(100., 200.), expected);
        // A caret that is scrolled out of view leaves the element inside the canvas.
        assert_eq!(placed(-50., 700.).origin, point(px(10.), px(602.)));
        assert_eq!(placed(900., -30.).origin, point(px(810.), px(20.)));
    }

    #[test]
    fn control_click_stays_right_when_another_mouse_button_changes() {
        let none = Modifiers::none();
        let left = Some(MouseButton::Left);
        let right = Some(MouseButton::Right);
        let middle = Some(MouseButton::Middle);
        let middle_down = chorded_button(true, MouseButton::Middle, left, right, none, true);
        assert_eq!(middle_down.button, MouseButton::Middle);
        assert_eq!(middle_down.held, right);

        let middle_up = chorded_button(
            false,
            MouseButton::Middle,
            left,
            middle_down.held,
            none,
            true,
        );
        assert_eq!(middle_up.button, MouseButton::Middle);
        assert_eq!(middle_up.held, right);
        assert_eq!(
            mouse_release(middle_up.held, MouseButton::Left, none, true),
            (MouseButton::Right, none)
        );

        let left_up = chorded_button(
            false,
            MouseButton::Left,
            middle,
            middle_down.held,
            none,
            true,
        );
        assert_eq!(left_up.button, MouseButton::Right);
        assert_eq!(left_up.held, middle);
    }

    #[test]
    fn control_click_can_join_another_held_button() {
        let control = Modifiers::control();
        let left = Some(MouseButton::Left);
        let middle = Some(MouseButton::Middle);
        let mac = chorded_button(true, MouseButton::Left, left, middle, control, true);
        assert_eq!(mac.button, MouseButton::Right);
        assert_eq!(mac.modifiers, Modifiers::none());
        assert_eq!(mac.held, Some(MouseButton::Right));

        let other = chorded_button(true, MouseButton::Left, left, middle, control, false);
        assert_eq!(other.button, MouseButton::Left);
        assert_eq!(other.modifiers, control);
        assert_eq!(other.held, left);
    }

    #[test]
    fn control_click_on_apple_platforms_is_a_right_click() {
        let control = Modifiers::control();
        let none = Modifiers::none();
        let press = mouse_press(MouseButton::Left, control, true);
        assert_eq!(press, (MouseButton::Right, none));
        // Control may be let go before the button is.
        for modifiers in [control, none] {
            let release = mouse_release(Some(press.0), MouseButton::Left, modifiers, true);
            assert_eq!(release, (MouseButton::Right, none));
        }

        // A press without Control stays a left click when Control joins before the release.
        let release = mouse_release(Some(MouseButton::Left), MouseButton::Left, control, true);
        assert_eq!(release, (MouseButton::Left, control));
        // Elsewhere Ctrl+click is a left click with Control.
        let press = mouse_press(MouseButton::Left, control, false);
        assert_eq!(press, (MouseButton::Left, control));
        let press = mouse_press(MouseButton::Middle, control, true);
        assert_eq!(press, (MouseButton::Middle, control));
    }
}
