use std::{cell::OnceCell, rc::Rc};

use gpui::{
    KeybindingKeystroke, Keystroke, PlatformKeyboardLayout, PlatformKeyboardMapper, SharedString,
};
use gpui_util::collections::FxHashMap;
#[cfg(any(feature = "wayland", feature = "x11"))]
use gpui_util::collections::FxHashSet;
#[cfg(any(feature = "wayland", feature = "x11"))]
use xkbcommon::xkb;

#[cfg(any(feature = "wayland", feature = "x11"))]
pub(crate) enum ImeInput {
    InsertText(String),
    CommitOnPointerPress(String),
    SetMarkedText(String, Option<std::ops::Range<usize>>),
    /// Empties the marked text, and tells whether there was any.
    #[cfg(feature = "wayland")]
    CancelMarkedText(std::rc::Rc<std::cell::Cell<bool>>),
    UnmarkText,
    /// Leaves the marked text as typed, with the cursor behind it. An input method can have the
    /// cursor in front, as the Pinyin of fcitx 5.
    #[cfg(feature = "wayland")]
    CommitMarkedText,
    DeleteText,
    #[cfg(feature = "wayland")]
    ReplaceSurrounding {
        before: usize,
        after: usize,
        text: String,
    },
}

#[cfg(any(feature = "wayland", feature = "x11"))]
impl ImeInput {
    /// Whether this only ends a composition and types nothing new.
    pub(crate) fn ends_composition(&self) -> bool {
        match self {
            Self::UnmarkText | Self::DeleteText => true,
            #[cfg(feature = "wayland")]
            Self::CommitMarkedText => true,
            _ => false,
        }
    }

    pub(crate) fn dispatch(self, handler: &mut gpui::PlatformInputHandler) {
        match self {
            // An input method may end an update without text. It must not replace the selection.
            Self::InsertText(text) if text.is_empty() => Self::DeleteText.dispatch(handler),
            Self::InsertText(text) => handler.replace_text_in_range(None, &text),
            Self::CommitOnPointerPress(text) => handler.commit_text_on_pointer_press(&text),
            Self::SetMarkedText(text, selection) => {
                // An empty preedit can arrive after a pointer press has ended the composition.
                // Without marked text, it would replace the selection.
                if !text.is_empty() || handler.marked_text_range().is_some() {
                    handler.replace_and_mark_text_in_range(None, &text, selection);
                }
            }
            #[cfg(feature = "wayland")]
            Self::CancelMarkedText(cancelled) => {
                if handler.marked_text_range().is_some() {
                    handler.replace_and_mark_text_in_range(None, "", None);
                    cancelled.set(true);
                }
            }
            Self::UnmarkText => handler.unmark_text(),
            #[cfg(feature = "wayland")]
            Self::CommitMarkedText => {
                let text = handler
                    .marked_text_range()
                    .and_then(|marked| handler.text_for_range(marked, &mut None));
                match text {
                    Some(text) => handler.replace_text_in_range(None, &text),
                    None => handler.unmark_text(),
                }
            }
            Self::DeleteText => {
                if let Some(marked) = handler.marked_text_range() {
                    handler.replace_text_in_range(Some(marked), "");
                }
            }
            #[cfg(feature = "wayland")]
            Self::ReplaceSurrounding {
                before: 0,
                after: 0,
                text,
            } => Self::InsertText(text).dispatch(handler),
            #[cfg(feature = "wayland")]
            Self::ReplaceSurrounding {
                before,
                after,
                text,
            } => handler.replace_surrounding_text(before, after, &text),
        }
    }
}

/// The field with the focus, and whether it shows composed text.
#[cfg(any(feature = "wayland", feature = "x11"))]
#[derive(Clone, Copy, Default)]
pub(crate) struct ComposeField {
    focus: Option<gpui::FocusId>,
    is_marked: bool,
}

#[cfg(any(feature = "wayland", feature = "x11"))]
impl ComposeField {
    pub(crate) fn new(handler: &mut gpui::PlatformInputHandler) -> Self {
        Self {
            focus: handler.focus_id(),
            is_marked: handler.marked_text_range().is_some(),
        }
    }

    /// Whether a sequence that waits in this field goes on in the field that has the focus `now`.
    /// It ends when the app moves the focus or replaces the accent, for example after a shortcut.
    pub(crate) fn continues_in(self, now: Self) -> bool {
        self.focus == now.focus && (now.is_marked || !self.is_marked)
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct LinuxKeyboardLayout {
    name: SharedString,
    mapper: Rc<LinuxKeyboardMapper>,
}

impl PlatformKeyboardLayout for LinuxKeyboardLayout {
    fn id(&self) -> &str {
        &self.name
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        self.mapper.clone()
    }
}

impl LinuxKeyboardLayout {
    /// A layout without a keymap. Its mapper leaves bindings as written.
    pub(crate) fn new(name: SharedString) -> Self {
        Self {
            name,
            mapper: Rc::default(),
        }
    }

    /// The active layout of `state`.
    #[cfg(any(feature = "wayland", feature = "x11"))]
    pub(crate) fn from_xkb(state: &xkb::State) -> Self {
        let keymap = state.get_keymap();
        let layout = state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
        Self {
            name: keymap.layout_get_name(layout).to_string().into(),
            mapper: Rc::new(LinuxKeyboardMapper::new(keymap, layout)),
        }
    }
}

/// Whether keystrokes for `key` leave out the Shift that was held to type it.
pub(crate) fn shift_is_part_of_key(key: &str) -> bool {
    key.chars().count() == 1 && key.to_lowercase() == key.to_uppercase()
}

/// Rewrites bindings such as `alt-shift-1` to the `alt-!` that
/// `keystroke_from_xkb` reports for that key press. It reads the keymap when the
/// first binding with Shift needs it.
#[derive(Default)]
struct LinuxKeyboardMapper {
    #[cfg(any(feature = "wayland", feature = "x11"))]
    keymap: Option<(xkb::Keymap, xkb::LayoutIndex)>,
    tables: OnceCell<ShiftedKeyTables>,
}

#[derive(Default, PartialEq)]
struct ShiftedKeyTables {
    shifted_keys: ShiftedKeys,
    /// With several layouts, xkbcommon can take the character from another one
    /// while Ctrl is held.
    shifted_keys_with_control: ShiftedKeys,
}

impl PartialEq for LinuxKeyboardMapper {
    fn eq(&self, other: &Self) -> bool {
        self.tables() == other.tables()
    }
}

impl LinuxKeyboardMapper {
    #[cfg(any(feature = "wayland", feature = "x11"))]
    fn new(keymap: xkb::Keymap, layout: xkb::LayoutIndex) -> Self {
        Self {
            keymap: Some((keymap, layout)),
            tables: OnceCell::new(),
        }
    }

    fn tables(&self) -> &ShiftedKeyTables {
        self.tables.get_or_init(|| {
            #[cfg(any(feature = "wayland", feature = "x11"))]
            if let Some((keymap, layout)) = &self.keymap {
                return ShiftedKeyTables::new(keymap, *layout);
            }
            ShiftedKeyTables::default()
        })
    }
}

/// The key reported while Shift is held, by the digit or symbol of that key.
type ShiftedKeys = FxHashMap<String, String>;

impl PlatformKeyboardMapper for LinuxKeyboardMapper {
    // Linux still ignores `use_key_equivalents`. Both ß and - on a German
    // layout report -, so we can't identify a physical key from that alone.
    fn map_key_equivalent(
        &self,
        mut keystroke: Keystroke,
        _use_key_equivalents: bool,
    ) -> KeybindingKeystroke {
        if keystroke.modifiers.shift {
            let tables = self.tables();
            let shifted_keys = if keystroke.modifiers.control {
                &tables.shifted_keys_with_control
            } else {
                &tables.shifted_keys
            };
            if let Some(shifted_key) = shifted_keys.get(&keystroke.key) {
                keystroke.key.clone_from(shifted_key);
                keystroke.modifiers.shift = !shift_is_part_of_key(shifted_key);
            }
        }
        KeybindingKeystroke::from_keystroke(keystroke)
    }

    fn get_key_equivalents(&self) -> Option<&FxHashMap<char, char>> {
        None
    }
}

#[cfg(any(feature = "wayland", feature = "x11"))]
impl ShiftedKeyTables {
    fn new(keymap: &xkb::Keymap, layout: xkb::LayoutIndex) -> Self {
        let mask = |name: &str| 1u32.checked_shl(keymap.mod_get_index(name));
        let (Some(shift), Some(ctrl)) = (mask(xkb::MOD_NAME_SHIFT), mask(xkb::MOD_NAME_CTRL))
        else {
            return Self::default();
        };
        let press = |mask| {
            let mut state = xkb::State::new(keymap);
            state.update_mask(mask, 0, 0, 0, 0, layout);
            let modifiers = super::modifiers_from_xkb(&state);
            move |keycode| super::keystroke_from_xkb(&state, modifiers, keycode)
        };
        let plain = press(0);
        let shifted = press(shift);
        let control = press(ctrl);
        let control_shift = press(ctrl | shift);

        #[derive(Default)]
        struct Candidates {
            direct: ShiftedKeys,
            fallback: ShiftedKeys,
            symbols: Vec<String>,
            digit_row_symbols: FxHashSet<String>,
        }
        // XKB includes the extra ISO key even on ANSI keyboards. Use its
        // unshifted symbol only if no other key types it on either level.
        let iso = keymap.key_by_name("LSGT");
        let mut iso_symbol = iso.map(|code| plain(code).key);
        let mut keys = Candidates::default();
        let mut with_control = Candidates::default();
        keymap.key_for_each(|_, code| {
            if keymap.num_layouts_for_key(code) == 0 {
                return;
            }
            let text = plain(code);
            let shifted_text = shifted(code);
            if Some(code) != iso && shifted_text.key_char == iso_symbol {
                iso_symbol = None;
            }
            let record = |keys: &mut Candidates, base: &str, shifted: &str| {
                if Some(code) != iso && base != shifted && shift_is_part_of_key(base) {
                    let map = if text.key_char.as_deref() == Some(base) {
                        &mut keys.direct
                    } else {
                        &mut keys.fallback
                    };
                    map.entry(base.to_owned())
                        .or_insert_with(|| shifted.to_owned());
                }
                let digit_row = shifted.chars().any(|key| key.is_ascii_digit())
                    || base.chars().any(|key| key.is_ascii_digit());
                let shifted_direct = shifted_text.key_char.as_deref() == Some(shifted);
                if shift_is_part_of_key(shifted) && (shifted_direct || base != shifted) {
                    if digit_row {
                        keys.digit_row_symbols.insert(shifted.to_owned());
                    }
                    keys.symbols.push(shifted.to_owned());
                }
            };
            record(&mut keys, &text.key, &shifted_text.key);
            record(
                &mut with_control,
                &control(code).key,
                &control_shift(code).key,
            );
        });

        if let (Some(code), Some(key)) = (iso, iso_symbol)
            && key != shifted(code).key
            && shift_is_part_of_key(&key)
        {
            keys.direct
                .entry(key.clone())
                .or_insert_with(|| shifted(code).key);
            with_control
                .direct
                .entry(key)
                .or_insert_with(|| control_shift(code).key);
        }

        // Prefer a key that types the symbol without Shift, then a US fallback
        // such as German ö for ;. Number-row chords keep plain and shifted
        // bindings distinct instead of making one of them unreachable.
        let finish = |mut keys: Candidates| {
            for (key, shifted) in keys.fallback {
                keys.direct.entry(key).or_insert(shifted);
            }
            for key in keys.symbols {
                if keys.digit_row_symbols.contains(&key) {
                    continue;
                }
                keys.direct.entry(key.clone()).or_insert(key);
            }
            keys.direct
        };
        Self {
            shifted_keys: finish(keys),
            shifted_keys_with_control: finish(with_control),
        }
    }
}

#[cfg(all(test, any(feature = "wayland", feature = "x11")))]
mod mapper_tests {
    use super::*;
    use crate::linux::keystroke_from_xkb;
    use gpui::{Modifiers, OperatingSystem};

    const LAYOUTS: [(&str, &str, xkb::LayoutIndex); 9] = [
        ("us", "", 0),
        ("us", "intl", 0),
        ("de", "", 0),
        ("de", "neo", 0),
        ("fr", "", 0),
        ("ru", "", 0),
        ("us,ru", "", 0),
        ("us,ru", "", 1),
        ("us,de", "", 1),
    ];

    struct Keyboard {
        keymap: xkb::Keymap,
        group: xkb::LayoutIndex,
    }

    impl Keyboard {
        fn new(layouts: &str, variants: &str, group: xkb::LayoutIndex) -> Self {
            let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            let keymap = xkb::Keymap::new_from_names(
                &context,
                "",
                "pc105",
                layouts,
                variants,
                None,
                xkb::COMPILE_NO_FLAGS,
            )
            .expect("test keymap should compile");
            Self { keymap, group }
        }

        fn state(&self, modifiers: Modifiers, altgr: bool) -> xkb::State {
            let mut mask = 0;
            for (held, name) in [
                (modifiers.shift, xkb::MOD_NAME_SHIFT),
                (modifiers.control, xkb::MOD_NAME_CTRL),
                (modifiers.alt, xkb::MOD_NAME_ALT),
                (modifiers.platform, xkb::MOD_NAME_LOGO),
                (altgr, xkb::MOD_NAME_ISO_LEVEL3_SHIFT),
            ] {
                if held {
                    mask |= 1u32
                        .checked_shl(self.keymap.mod_get_index(name))
                        .expect(name);
                }
            }
            let mut state = xkb::State::new(&self.keymap);
            state.update_mask(mask, 0, 0, 0, 0, self.group);
            state
        }

        fn layout(&self) -> LinuxKeyboardLayout {
            LinuxKeyboardLayout::from_xkb(&self.state(Modifiers::none(), false))
        }

        fn press(&self, key_name: &str, modifiers: Modifiers, altgr: bool) -> Keystroke {
            let keycode = self.keymap.key_by_name(key_name).expect(key_name);
            keystroke_from_xkb(&self.state(modifiers, altgr), modifiers, keycode)
        }

        /// Maps a binding the way `KeyBinding::load` does.
        fn load(&self, binding: Keystroke) -> KeybindingKeystroke {
            KeybindingKeystroke::new_with_mapper(binding, false, &*self.layout().mapper())
        }
    }

    fn parse(binding: &str) -> Keystroke {
        Keystroke::parse_with_os(binding, OperatingSystem::Linux).expect(binding)
    }

    #[test]
    fn a_layout_reads_its_keymap_when_a_binding_needs_it() {
        let layout = Keyboard::new("us", "", 0).layout();
        KeybindingKeystroke::new_with_mapper(parse("ctrl-1"), false, &*layout.mapper());
        assert!(layout.mapper.tables.get().is_none());

        let binding =
            KeybindingKeystroke::new_with_mapper(parse("shift-1"), false, &*layout.mapper());
        assert_eq!(binding.inner().key, "!");
        assert!(layout.mapper.tables.get().is_some());
    }

    #[test]
    fn layouts_are_compared_by_what_their_mappers_do() {
        let us = Keyboard::new("us", "", 0).layout();
        assert!(us.mapper == Keyboard::new("us", "", 0).layout().mapper);
        assert!(us.mapper != Keyboard::new("de", "", 0).layout().mapper);
    }

    #[test]
    fn shift_space_is_named_space_when_it_types_another_character() {
        for (layouts, variants, group, text) in [
            ("fr", "bepo", 0, "\u{a0}"),
            ("ir", "", 0, "\u{200c}"),
            ("us,ir", "", 1, "\u{200c}"),
        ] {
            let keyboard = Keyboard::new(layouts, variants, group);
            let keystroke = keyboard.press("SPCE", Modifiers::shift(), false);
            assert_eq!(keystroke.key, "space", "{layouts}");
            assert_eq!(keystroke.modifiers, Modifiers::shift(), "{layouts}");
            assert_eq!(keystroke.key_char.as_deref(), Some(text), "{layouts}");
        }
    }

    #[test]
    fn letter_shortcuts_reach_keys_that_type_a_symbol() {
        for (layouts, group, key_name, expected) in [
            ("il", 0, "AD01", "ctrl-q"),
            ("us,il", 1, "AD01", "ctrl-q"),
            ("us,il", 1, "AD02", "ctrl-w"),
            ("us,gr", 1, "AD01", "ctrl-q"),
            ("us,th", 1, "AB01", "ctrl-shift-z"),
            // The Latin layout decides where the letters are.
            ("us(dvorak),ru", 1, "AB10", "ctrl-z"),
            // Keys without a Latin letter, and layouts with their own letters, keep the symbol.
            ("us,il", 1, "AC11", "ctrl-,"),
            ("us,ru", 1, "AB10", "ctrl-."),
            ("us(dvorak)", 0, "AD01", "ctrl-'"),
            ("fr", 0, "AB07", "ctrl-,"),
        ] {
            let expected = parse(expected);
            let keyboard = Keyboard::new(layouts, "", group);
            let typed = keyboard.press(key_name, expected.modifiers, false);
            assert_eq!(
                (typed.key, typed.modifiers),
                (expected.key, expected.modifiers),
                "{layouts} {key_name}"
            );
        }
    }

    #[test]
    fn bindings_match_the_keys_they_name() {
        let us = Keyboard::new("us", "", 0);
        let intl = Keyboard::new("us", "intl", 0);
        let german = Keyboard::new("de", "", 0);
        let turkish = Keyboard::new("tr", "", 0);
        let french = Keyboard::new("fr", "", 0);
        let russian = Keyboard::new("ru", "", 0);
        let us_then_russian = Keyboard::new("us,ru", "", 1);

        for (keyboard, binding, loaded, key_name) in [
            (&us, "alt-shift-1", "alt-!", "AE01"),
            (&us, "alt-!", "alt-!", "AE01"),
            (&us, "ctrl-shift-/", "ctrl-?", "AB10"),
            (&us, "ctrl-?", "ctrl-?", "AB10"),
            (&us, "ctrl-shift-<", "ctrl-<", "AB08"),
            (&us, "ctrl-shift->", "ctrl->", "AB09"),
            (&us, "ctrl-shift-,", "ctrl-<", "AB08"),
            (&us, "ctrl-shift-=", "ctrl-+", "AE12"),
            (&us, "shift-1", "!", "AE01"),
            (&us, "alt-shift-a", "alt-shift-a", "AC01"),
            (&us, "ctrl-shift-enter", "ctrl-shift-enter", "RTRN"),
            (&us, "shift-tab", "shift-tab", "TAB"),
            (&us, "shift-f5", "shift-f5", "FK05"),
            (&intl, "alt-shift-'", "alt-\"", "AC11"),
            // Turkish Shift+Ç is reported as < but types Ç.
            (&turkish, "ctrl-shift-<", "ctrl->", "LSGT"),
            (&german, "ctrl-shift-<", "ctrl->", "LSGT"),
            (&german, "alt-shift-1", "alt-!", "AE01"),
            // Number-row symbols are reported by their ASCII counterpart.
            (&german, "alt-shift-3", "alt-#", "AE03"),
            (&german, "alt-shift-7", "alt-/", "AE07"),
            // `ß` is reported as `-` too, but this layout has a real `-` key.
            (&german, "ctrl-shift--", "ctrl-_", "AB10"),
            // `ö` is reported as `;`.
            (&german, "ctrl-shift-;", "ctrl-:", "AC10"),
            (&french, "ctrl-shift-<", "ctrl->", "LSGT"),
            (&french, "alt-shift-;", "alt-.", "AB08"),
            (&french, "ctrl-shift-a", "ctrl-shift-a", "AD01"),
            (&russian, "alt-shift-1", "alt-!", "AE01"),
            (&russian, "alt-shift-2", "alt-\"", "AE02"),
            (&russian, "alt-shift-[", "alt-{", "AD11"),
            (&russian, "ctrl-shift-s", "ctrl-shift-s", "AC02"),
            (&us_then_russian, "alt-shift-3", "alt-#", "AE03"),
            (&us_then_russian, "ctrl-shift-3", "ctrl-#", "AE03"),
        ] {
            let name = keyboard.layout().name;
            let target = keyboard.load(parse(binding));
            assert_eq!(
                target.unparse(OperatingSystem::Linux),
                loaded,
                "{binding} on {name}"
            );
            let modifiers = Modifiers {
                shift: true,
                ..parse(binding).modifiers
            };
            let typed = keyboard.press(key_name, modifiers, false);
            assert!(
                typed.should_match(&target),
                "{binding} on {name}: {typed:?}"
            );
        }
    }

    #[test]
    fn shifted_bindings_use_the_base_key_reported_with_control() {
        let german = Keyboard::new("us,de", "", 1);
        let russian = Keyboard::new("de,ru", "", 1);
        for (keyboard, binding, key, expected) in [
            (&german, "ctrl-shift-=", "AE12", "ctrl-+"),
            (&russian, "ctrl-shift-+", "AD12", "ctrl-*"),
        ] {
            let stroke = parse(binding);
            let typed = keyboard.press(key, stroke.modifiers, false);
            let target = keyboard.load(stroke);
            assert_eq!(target.unparse(OperatingSystem::Linux), expected);
            assert!(typed.should_match(&target));
        }
        let bracket = russian.load(parse("ctrl-shift-]"));
        assert_eq!(bracket.unparse(OperatingSystem::Linux), "ctrl-shift-]");
    }

    #[test]
    fn a_digit_that_types_the_same_with_shift_still_matches_shift() {
        // Shift adds nothing to the 0 of a Japanese keyboard, nor to the keys that wtype sends.
        let japanese = Keyboard::new("jp", "", 0);
        let plain = japanese.load(parse("ctrl-0"));
        let shifted = japanese.load(parse("ctrl-shift-0"));
        let typed = japanese.press("AE10", parse("ctrl-shift-0").modifiers, false);
        assert!(typed.should_match(&shifted), "{typed:?}");
        assert!(!typed.should_match(&plain), "{typed:?}");
        let typed = japanese.press("AE10", parse("ctrl-0").modifiers, false);
        assert!(typed.should_match(&plain), "{typed:?}");
        assert!(!typed.should_match(&shifted), "{typed:?}");
        let other = japanese.press("AE02", parse("ctrl-shift-2").modifiers, false);
        assert!(other.should_match(&japanese.load(parse("ctrl-shift-2"))));
    }

    #[test]
    fn digit_and_symbol_bindings_loaded_together_do_not_collide() {
        let french = Keyboard::new("fr", "", 0);
        let plain = french.load(parse("alt-1"));
        let shifted = french.load(parse("alt-shift-1"));
        assert_eq!(shifted.unparse(OperatingSystem::Linux), "alt-shift-1");
        let typed = french.press("AE01", parse("alt-shift-1").modifiers, false);
        assert!(typed.should_match(&plain));
        assert!(
            !typed.should_match(&shifted),
            "alt-1 and alt-shift-1 both match {typed:?}"
        );

        let german = Keyboard::new("de", "", 0);
        let plain = german.load(parse("ctrl-/"));
        let shifted = german.load(parse("ctrl-shift-/"));
        assert_eq!(shifted.unparse(OperatingSystem::Linux), "ctrl-shift-/");
        let typed = german.press("AE07", parse("ctrl-shift-/").modifiers, false);
        assert!(typed.should_match(&plain));
        assert!(
            !typed.should_match(&shifted),
            "ctrl-/ and ctrl-shift-/ both match {typed:?}"
        );
    }

    #[test]
    fn shift_with_any_number_row_key_matches() {
        for (layouts, variants, group) in LAYOUTS {
            let keyboard = Keyboard::new(layouts, variants, group);
            let mapper = keyboard.layout().mapper();
            for number in 1..=12 {
                let key_name = format!("AE{number:02}");
                let plain = keyboard.press(&key_name, Modifiers::none(), false);
                if plain.key_char.as_ref() != Some(&plain.key) {
                    continue;
                }
                for prefix in ["shift", "ctrl-shift", "alt-shift", "super-shift"] {
                    let binding = format!("{prefix}-{}", plain.key);
                    let stroke = parse(&binding);
                    let typed = keyboard.press(&key_name, stroke.modifiers, false);
                    assert!(
                        typed.should_match(&mapper.map_key_equivalent(stroke, false)),
                        "{binding} on {layouts} {variants}: {typed:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn bindings_the_layout_cannot_type_with_shift_stay_as_written() {
        let german = Keyboard::new("de", "", 0);
        // `@` is AltGr+Q.
        let typed = german.press("AD01", Modifiers::control(), true);
        assert!(typed.should_match(&german.load(parse("ctrl-@"))));

        let unknown = LinuxKeyboardLayout::new("unknown".into());
        for (layout, binding) in [
            (german.layout(), "ctrl-shift-@"),
            (german.layout(), "ctrl-shift-nosuchkey"),
            (unknown, "alt-shift-1"),
        ] {
            let target =
                KeybindingKeystroke::new_with_mapper(parse(binding), false, &*layout.mapper());
            assert_eq!(target.inner(), &parse(binding));
        }
    }

    #[test]
    fn bindings_that_match_without_a_mapper_still_match() {
        for (layouts, variants, group) in LAYOUTS {
            let keyboard = Keyboard::new(layouts, variants, group);
            let mapper = keyboard.layout().mapper();
            let keymap = &keyboard.keymap;
            for held in 0..16 {
                let modifiers = Modifiers {
                    shift: held & 1 != 0,
                    control: held & 2 != 0,
                    alt: held & 4 != 0,
                    ..Modifiers::none()
                };
                let state = keyboard.state(modifiers, held & 8 != 0);
                for code in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
                    let typed = keystroke_from_xkb(&state, modifiers, code.into());
                    let binding = Keystroke {
                        key_char: None,
                        ..typed.clone()
                    };
                    for equivalents in [false, true] {
                        let target = mapper.map_key_equivalent(binding.clone(), equivalents);
                        assert!(
                            typed.should_match(&target),
                            "{layouts} {variants}: {typed:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn layout_changes_when_only_its_keys_do() {
        let mut keyboard = Keyboard::new("us,de", "", 0);
        let first = keyboard.layout();
        assert!(first == keyboard.layout());

        // Simulate two groups with the same name but different Shift+2.
        keyboard.group = 1;
        let mut second = keyboard.layout();
        second.name = first.name.clone();
        assert!(first != second);
    }
}

#[cfg(all(test, any(feature = "wayland", feature = "x11")))]
pub(super) mod tests {
    use super::ImeInput;
    use gpui::{
        App, Bounds, Empty, InputHandler, Pixels, PlatformInputHandler, Point, TestAppContext,
        UTF16Selection, Window,
    };
    use std::{cell::RefCell, ops::Range, rc::Rc};

    /// The text is ASCII, so bytes and UTF-16 units agree.
    #[derive(Clone, Default)]
    pub(in crate::linux) struct TextField(pub(in crate::linux) Rc<RefCell<State>>);

    #[derive(Default)]
    pub(in crate::linux) struct State {
        pub(in crate::linux) text: String,
        pub(in crate::linux) selected: Range<usize>,
        pub(in crate::linux) marked: Option<Range<usize>>,
    }

    impl TextField {
        /// Replaces the marked text, or else the selection, unless there is a range.
        fn replace(&self, range: Option<Range<usize>>, text: &str, mark: bool) {
            let mut state = self.0.borrow_mut();
            let marked = state.marked.take();
            let range = range.or(marked).unwrap_or(state.selected.clone());
            state.text.replace_range(range.clone(), text);
            let end = range.start + text.len();
            state.selected = end..end;
            state.marked = (mark && !text.is_empty()).then_some(range.start..end);
        }
    }

    impl InputHandler for TextField {
        fn text_length_utf16(&mut self, _: &mut Window, _: &mut App) -> Option<usize> {
            Some(self.0.borrow().text.encode_utf16().count())
        }

        fn selected_text_range(
            &mut self,
            _: bool,
            _: &mut Window,
            _: &mut App,
        ) -> Option<UTF16Selection> {
            Some(UTF16Selection {
                range: self.0.borrow().selected.clone(),
                reversed: false,
            })
        }

        fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
            self.0.borrow().marked.clone()
        }

        fn text_for_range(
            &mut self,
            range: Range<usize>,
            _: &mut Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) -> Option<String> {
            self.0.borrow().text.get(range).map(Into::into)
        }

        fn replace_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _: &mut Window,
            _: &mut App,
        ) {
            self.replace(range, text, false);
        }

        fn replace_and_mark_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _: Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) {
            self.replace(range, text, true);
        }

        fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
            self.0.borrow_mut().marked = None;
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

    #[gpui::test]
    fn an_empty_commit_ends_the_composition_but_keeps_the_selection(cx: &mut TestAppContext) {
        let field = TextField::default();
        let mut handler = cx
            .add_window(|_, _| Empty)
            .update(cx, |_, window, cx| {
                PlatformInputHandler::new(window.to_async(cx), Box::new(field.clone()))
            })
            .unwrap();
        let commits = [
            || ImeInput::InsertText(String::new()),
            #[cfg(feature = "wayland")]
            || ImeInput::ReplaceSurrounding {
                before: 0,
                after: 0,
                text: String::new(),
            },
        ];
        for commit in commits {
            *field.0.borrow_mut() = State {
                text: "ABCDE".into(),
                selected: 1..3,
                marked: None,
            };
            commit().dispatch(&mut handler);
            assert_eq!(field.0.borrow().text, "ABCDE");
            assert_eq!(field.0.borrow().selected, 1..3);

            field.0.borrow_mut().selected = 5..5;
            ImeInput::SetMarkedText("kana".into(), None).dispatch(&mut handler);
            commit().dispatch(&mut handler);
            assert_eq!(field.0.borrow().text, "ABCDE");
            assert_eq!(field.0.borrow().marked, None);
        }
    }

    #[gpui::test]
    fn an_empty_preedit_removes_the_composition_but_not_the_selection(cx: &mut TestAppContext) {
        let field = TextField::default();
        field.0.borrow_mut().text = "ABCDE".into();
        let mut handler = cx
            .add_window(|_, _| Empty)
            .update(cx, |_, window, cx| {
                PlatformInputHandler::new(window.to_async(cx), Box::new(field.clone()))
            })
            .unwrap();
        let preedit = |text: &str| ImeInput::SetMarkedText(text.into(), None);

        preedit("kana").dispatch(&mut handler);
        assert_eq!(field.0.borrow().text, "kanaABCDE");
        preedit("").dispatch(&mut handler);
        assert_eq!(field.0.borrow().text, "ABCDE");

        // Shift-click after the text while composing. The press ends the composition and the
        // click selects text before the input method clears its preedit.
        preedit("kana").dispatch(&mut handler);
        ImeInput::UnmarkText.dispatch(&mut handler);
        field.0.borrow_mut().selected = 4..9;
        preedit("").dispatch(&mut handler);
        assert_eq!(field.0.borrow().text, "kanaABCDE");
        assert_eq!(field.0.borrow().selected, 4..9);
    }
}

#[cfg(all(test, feature = "x11"))]
mod preedit_edit_tests {
    use super::ImeInput;
    use gpui::{
        App, Bounds, Empty, InputHandler, Pixels, PlatformInputHandler, Point, TestAppContext,
        UTF16Selection, Window,
    };
    use std::{cell::RefCell, ops::Range, rc::Rc};

    /// An ASCII field, so that bytes and UTF-16 units agree.
    #[derive(Clone, Debug, PartialEq)]
    struct Field {
        text: String,
        selected: Range<usize>,
        marked: Option<Range<usize>>,
    }

    #[derive(Debug, PartialEq)]
    enum Edit {
        Replace,
        ReplaceAndMark,
    }

    #[derive(Clone)]
    struct Handler {
        field: Rc<RefCell<Field>>,
        edits: Rc<RefCell<Vec<Edit>>>,
    }

    impl Handler {
        fn replace(&self, range: Option<Range<usize>>, text: &str, mark: bool) {
            let mut field = self.field.borrow_mut();
            let range = range
                .or(field.marked.take())
                .unwrap_or(field.selected.clone());
            field.text.replace_range(range.clone(), text);
            let end = range.start + text.len();
            field.selected = end..end;
            field.marked = (mark && !text.is_empty()).then_some(range.start..end);
        }
    }

    impl InputHandler for Handler {
        fn selected_text_range(
            &mut self,
            _: bool,
            _: &mut Window,
            _: &mut App,
        ) -> Option<UTF16Selection> {
            Some(UTF16Selection {
                range: self.field.borrow().selected.clone(),
                reversed: false,
            })
        }

        fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
            self.field.borrow().marked.clone()
        }

        fn text_for_range(
            &mut self,
            range: Range<usize>,
            _: &mut Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) -> Option<String> {
            self.field.borrow().text.get(range).map(Into::into)
        }

        fn replace_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _: &mut Window,
            _: &mut App,
        ) {
            self.edits.borrow_mut().push(Edit::Replace);
            self.replace(range, text, false);
        }

        fn replace_and_mark_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _: Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) {
            self.edits.borrow_mut().push(Edit::ReplaceAndMark);
            self.replace(range, text, true);
        }

        fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
            self.field.borrow_mut().marked = None;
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

    fn handler(cx: &mut TestAppContext, field: Field) -> (PlatformInputHandler, Handler) {
        let handler = Handler {
            field: Rc::new(RefCell::new(field)),
            edits: Rc::default(),
        };
        let window = cx.add_window(|_, _| Empty);
        let cx = window
            .update(cx, |_, window, cx| window.to_async(cx))
            .unwrap();
        (
            PlatformInputHandler::new(cx, Box::new(handler.clone())),
            handler,
        )
    }

    fn composing() -> Field {
        Field {
            text: "kanaABCDE".into(),
            selected: 4..4,
            marked: Some(0..4),
        }
    }

    #[gpui::test]
    fn clearing_the_preedit_after_a_press_keeps_the_selection(cx: &mut TestAppContext) {
        let (mut platform, handler) = handler(cx, composing());
        // A shift-click while composing: the press unmarks, the click selects,
        // and then the input method's answer to the reset arrives.
        ImeInput::UnmarkText.dispatch(&mut platform);
        handler.field.borrow_mut().selected = 4..9;
        ImeInput::SetMarkedText(String::new(), None).dispatch(&mut platform);
        let expected = Field {
            text: "kanaABCDE".into(),
            selected: 4..9,
            marked: None,
        };
        assert_eq!(*handler.field.borrow(), expected);
        assert_eq!(*handler.edits.borrow(), []);
    }

    /// Fields may report `replace_text_in_range` as an edit of the document,
    /// which cancelling a composition is not.
    #[gpui::test]
    fn clearing_the_preedit_removes_the_marked_text(cx: &mut TestAppContext) {
        let (mut platform, handler) = handler(cx, composing());
        ImeInput::SetMarkedText("kan".into(), None).dispatch(&mut platform);
        assert_eq!(handler.field.borrow().marked, Some(0..3));
        ImeInput::SetMarkedText(String::new(), None).dispatch(&mut platform);
        let expected = Field {
            text: "ABCDE".into(),
            selected: 0..0,
            marked: None,
        };
        assert_eq!(*handler.field.borrow(), expected);
        assert_eq!(
            *handler.edits.borrow(),
            [Edit::ReplaceAndMark, Edit::ReplaceAndMark]
        );
    }
}
