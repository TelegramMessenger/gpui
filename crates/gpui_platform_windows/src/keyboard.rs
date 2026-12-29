use crate::util::HiLoWord;
use anyhow::Result;
use gpui_util::collections::FxHashMap;
use std::rc::Rc;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        GetKeyState, GetKeyboardLayoutNameW, GetKeyboardState, MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC,
        MapVirtualKeyW, ToUnicode, VIRTUAL_KEY, VK_0, VK_1, VK_2, VK_3, VK_4, VK_5, VK_6, VK_7,
        VK_8, VK_9, VK_A, VK_ABNT_C1, VK_APPS, VK_BACK, VK_BROWSER_BACK, VK_BROWSER_FORWARD,
        VK_CAPITAL, VK_CLEAR, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F2,
        VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_F13, VK_F14,
        VK_F15, VK_F16, VK_F17, VK_F18, VK_F19, VK_F20, VK_F21, VK_F22, VK_F23, VK_F24, VK_HOME,
        VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LWIN, VK_MENU, VK_NEXT, VK_OEM_1, VK_OEM_2,
        VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_8, VK_OEM_102, VK_OEM_COMMA,
        VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_RCONTROL, VK_RETURN,
        VK_RIGHT, VK_RMENU, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
    },
    WindowsAndMessaging::KL_NAMELENGTH,
};

use gpui::{
    Capslock, KeybindingKeystroke, Keystroke, Modifiers, PlatformKeyboardLayout,
    PlatformKeyboardMapper,
};

pub(crate) struct WindowsKeyboardLayout {
    id: String,
    name: String,
}

pub(crate) struct WindowsKeyboardMapper {
    key_to_vkey: FxHashMap<String, (u16, bool)>,
    vkey_to_key: FxHashMap<u16, String>,
    vkey_to_shifted: FxHashMap<u16, String>,
}

impl PlatformKeyboardLayout for WindowsKeyboardLayout {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        Rc::new(WindowsKeyboardMapper::new())
    }
}

impl PlatformKeyboardMapper for WindowsKeyboardMapper {
    fn map_key_equivalent(
        &self,
        mut keystroke: Keystroke,
        use_key_equivalents: bool,
    ) -> KeybindingKeystroke {
        let Some((vkey, shifted_key)) = self.get_vkey_from_key(&keystroke.key, use_key_equivalents)
        else {
            return KeybindingKeystroke::from_keystroke(keystroke);
        };
        if shifted_key && keystroke.modifiers.shift {
            log::warn!(
                "Keystroke '{}' has both shift and a shifted key, this is likely a bug",
                keystroke.key
            );
        }

        let shift = shifted_key || keystroke.modifiers.shift;

        let Some(key) = self.vkey_to_key.get(&vkey).cloned() else {
            log::error!(
                "Failed to map key equivalent '{:?}' to a valid key",
                keystroke
            );
            return KeybindingKeystroke::from_keystroke(keystroke);
        };
        keystroke.modifiers.shift = false;

        keystroke.key = if shift {
            let Some(shifted_key) = self.vkey_to_shifted.get(&vkey).cloned() else {
                // Shift types nothing else with this key, so a key press keeps it as a modifier.
                keystroke.key = key;
                keystroke.modifiers.shift = true;
                return KeybindingKeystroke::from_keystroke(keystroke);
            };
            shifted_key
        } else {
            key.clone()
        };

        let modifiers = Modifiers {
            shift,
            ..keystroke.modifiers
        };

        KeybindingKeystroke::new(keystroke, modifiers, key)
    }

    fn get_key_equivalents(&self) -> Option<&FxHashMap<char, char>> {
        None
    }
}

impl WindowsKeyboardLayout {
    pub(crate) fn new() -> Result<Self> {
        let mut buffer = [0u16; KL_NAMELENGTH as usize]; // KL_NAMELENGTH includes the null terminator
        unsafe { GetKeyboardLayoutNameW(&mut buffer)? };
        let id = decode_layout_name(&buffer);
        let entry = windows_registry::LOCAL_MACHINE.open(format!(
            "System\\CurrentControlSet\\Control\\Keyboard Layouts\\{id}"
        ))?;
        let name = entry.get_string("Layout Text")?;
        Ok(Self { id, name })
    }

    pub(crate) fn unknown() -> Self {
        Self {
            id: "unknown".to_string(),
            name: "unknown".to_string(),
        }
    }
}

impl WindowsKeyboardMapper {
    pub(crate) fn new() -> Self {
        let mut key_to_vkey = FxHashMap::default();
        let mut vkey_to_key = FxHashMap::default();
        let mut vkey_to_shifted = FxHashMap::default();
        let mut aliases = Vec::new();
        let mut register = |key: String, vkey: VIRTUAL_KEY, shifted: bool| {
            let binding = (vkey.0, shifted);
            let name = latin_key(key.clone(), vkey, shifted);
            if name != key {
                aliases.push((name.clone(), binding));
            }
            // A key that types the character without shift wins over one that needs shift.
            if !shifted || key_to_vkey.get(&key).is_none_or(|(_, shifted)| *shifted) {
                key_to_vkey.insert(key, binding);
            }
            name
        };
        for vkey in CANDIDATE_VKEYS {
            if let Some(key) = get_layout_key(*vkey) {
                vkey_to_key.insert(vkey.0, register(key, *vkey, false));
            }
            let scan_code = unsafe { MapVirtualKeyW(vkey.0 as u32, MAPVK_VK_TO_VSC) };
            if scan_code == 0 {
                continue;
            }
            if let Some(key) = get_layout_shifted_key(*vkey, scan_code)
                && get_layout_key(*vkey).as_ref() != Some(&key)
            {
                vkey_to_shifted.insert(vkey.0, register(key, *vkey, true));
            }
        }
        // A shortcut like Ctrl+Shift+, needs the comma key, even when another
        // key on the layout types a comma with Shift.
        key_to_vkey.extend(aliases);
        Self {
            key_to_vkey,
            vkey_to_key,
            vkey_to_shifted,
        }
    }

    fn get_vkey_from_key(&self, key: &str, use_key_equivalents: bool) -> Option<(u16, bool)> {
        if use_key_equivalents {
            get_vkey_from_key_with_us_layout(key)
        } else {
            self.key_to_vkey.get(key).cloned()
        }
    }
}

fn parse_immutable(vkey: VIRTUAL_KEY) -> Option<String> {
    Some(
        match vkey {
            VK_SPACE => "space",
            VK_BACK => "backspace",
            VK_RETURN => "enter",
            VK_TAB => "tab",
            VK_UP => "up",
            VK_DOWN => "down",
            VK_RIGHT => "right",
            VK_LEFT => "left",
            VK_HOME => "home",
            VK_END => "end",
            VK_PRIOR => "pageup",
            VK_NEXT => "pagedown",
            VK_BROWSER_BACK => "back",
            VK_BROWSER_FORWARD => "forward",
            VK_ESCAPE => "escape",
            VK_INSERT => "insert",
            VK_DELETE => "delete",
            VK_APPS => "menu",
            VK_PAUSE => "pause",
            VK_CLEAR => "clear",
            VK_F1 => "f1",
            VK_F2 => "f2",
            VK_F3 => "f3",
            VK_F4 => "f4",
            VK_F5 => "f5",
            VK_F6 => "f6",
            VK_F7 => "f7",
            VK_F8 => "f8",
            VK_F9 => "f9",
            VK_F10 => "f10",
            VK_F11 => "f11",
            VK_F12 => "f12",
            VK_F13 => "f13",
            VK_F14 => "f14",
            VK_F15 => "f15",
            VK_F16 => "f16",
            VK_F17 => "f17",
            VK_F18 => "f18",
            VK_F19 => "f19",
            VK_F20 => "f20",
            VK_F21 => "f21",
            VK_F22 => "f22",
            VK_F23 => "f23",
            VK_F24 => "f24",
            _ => return None,
        }
        .to_string(),
    )
}

fn decode_layout_name(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// Keeps the extended bit, which tells the arrow keys from the number pad. Without it `ToUnicode`
/// reads Alt+Down as Alt and the digit 2, and Windows types `☻` when Alt is released.
fn scan_code_from_lparam(lparam: LPARAM) -> u16 {
    lparam.hiword() & 0x81FF
}

pub(crate) fn parse_normal_key(
    vkey: VIRTUAL_KEY,
    lparam: LPARAM,
    mut modifiers: Modifiers,
) -> Option<(Keystroke, bool)> {
    let scan_code = scan_code_from_lparam(lparam);
    let (key_char, prefer_character_input) = process_key(vkey, scan_code);

    let key = parse_immutable(vkey)
        .or_else(|| get_keystroke_key(vkey, (scan_code & 0xFF) as u32, &mut modifiers))?;

    Some((
        Keystroke {
            modifiers,
            key,
            key_char,
        },
        prefer_character_input,
    ))
}

/// Ends the pending dead key if this key types its accent and a control character, and returns
/// the accent.
///
/// `TranslateMessage` would end it, but it doesn't run for a key press that the app handles.
/// Backspace, Enter and Escape type both. The arrows and Ctrl+A leave a dead key pending in
/// Windows too. A key that types a printable character has the accent in its `key_char`, see
/// [`end_dead_key`]. Alt+F types one as well, but if the app handles it, the dead key stays
/// pending.
pub(crate) fn finish_dead_key(vkey: VIRTUAL_KEY, lparam: LPARAM) -> Option<String> {
    // Only a key that ends a dead key types an accent and a control character together.
    let text = translate_key(vkey, lparam, KEEP_DEAD_KEY)?;
    let accent = text.strip_suffix(char::is_control)?;
    if accent.is_empty() {
        return None;
    }
    translate_key(vkey, lparam, 0);
    Some(accent.to_string())
}

/// Ends the pending dead key after the app handled a key press that types a character.
///
/// The app got the accent with this character, so the next one must not get it again. A dead key
/// that the app handles types no character yet and doesn't become pending.
pub(crate) fn end_dead_key(vkey: VIRTUAL_KEY, lparam: LPARAM) {
    if translate_key(vkey, lparam, KEEP_DEAD_KEY).is_some_and(|text| !text.is_empty()) {
        translate_key(vkey, lparam, 0);
    }
}

/// A flag of `ToUnicode` that leaves the pending dead key as it is.
const KEEP_DEAD_KEY: u32 = 0x4;

/// The text that a key types with the current modifiers and dead key, or `None` for a dead key.
fn translate_key(vkey: VIRTUAL_KEY, lparam: LPARAM, flags: u32) -> Option<String> {
    let mut keyboard_state = [0u8; 256];
    // SAFETY: Windows writes the state of all 256 virtual keys to the array.
    unsafe { GetKeyboardState(&mut keyboard_state) }.ok()?;
    let mut buffer = [0u16; 8];
    // SAFETY: The state has 256 entries and the buffer is writable for its whole length.
    let len = unsafe {
        ToUnicode(
            vkey.0 as u32,
            lparam.hiword() as u32,
            Some(&keyboard_state),
            &mut buffer,
            flags,
        )
    };
    String::from_utf16(&buffer[..usize::try_from(len).ok()?]).ok()
}

fn process_key(vkey: VIRTUAL_KEY, scan_code: u16) -> (Option<String>, bool) {
    let mut keyboard_state = [0u8; 256];
    unsafe {
        if GetKeyboardState(&mut keyboard_state).is_err() {
            return (None, false);
        }
    }

    let mut buffer_c = [0u16; 8];
    let result_c = unsafe {
        ToUnicode(
            vkey.0 as u32,
            scan_code as u32,
            Some(&keyboard_state),
            &mut buffer_c,
            0x4,
        )
    };

    if result_c == 0 {
        return (None, false);
    }

    let c = &buffer_c[..result_c.unsigned_abs() as usize];
    let key_char = decode_key_char(c);

    if result_c < 0 {
        return (key_char, true);
    }

    if key_char.is_none() {
        return (None, false);
    }

    // Workaround for some bug that makes the compiler think keyboard_state is still zeroed out
    let keyboard_state = std::hint::black_box(keyboard_state);
    let ctrl_down = (keyboard_state[VK_CONTROL.0 as usize] & 0x80) != 0;
    let alt_down = (keyboard_state[VK_MENU.0 as usize] & 0x80) != 0;
    let win_down = (keyboard_state[VK_LWIN.0 as usize] & 0x80) != 0
        || (keyboard_state[VK_RWIN.0 as usize] & 0x80) != 0;

    let has_modifiers = ctrl_down || alt_down || win_down;
    if !has_modifiers {
        return (key_char, false);
    }

    let mut state_no_modifiers = keyboard_state;
    state_no_modifiers[VK_CONTROL.0 as usize] = 0;
    state_no_modifiers[VK_LCONTROL.0 as usize] = 0;
    state_no_modifiers[VK_RCONTROL.0 as usize] = 0;
    state_no_modifiers[VK_MENU.0 as usize] = 0;
    state_no_modifiers[VK_LMENU.0 as usize] = 0;
    state_no_modifiers[VK_RMENU.0 as usize] = 0;
    state_no_modifiers[VK_LWIN.0 as usize] = 0;
    state_no_modifiers[VK_RWIN.0 as usize] = 0;

    let mut buffer_c_no_modifiers = [0u16; 8];
    let result_c_no_modifiers = unsafe {
        ToUnicode(
            vkey.0 as u32,
            scan_code as u32,
            Some(&state_no_modifiers),
            &mut buffer_c_no_modifiers,
            0x4,
        )
    };

    let c_no_modifiers = &buffer_c_no_modifiers[..result_c_no_modifiers.unsigned_abs() as usize];
    (
        key_char,
        result_c != result_c_no_modifiers || c != c_no_modifiers,
    )
}

#[inline]
pub(crate) fn is_virtual_key_pressed(vkey: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vkey.0 as i32) < 0 }
}

#[inline]
pub(crate) fn current_modifiers() -> Modifiers {
    Modifiers {
        control: is_virtual_key_pressed(VK_CONTROL),
        alt: is_virtual_key_pressed(VK_MENU),
        shift: is_virtual_key_pressed(VK_SHIFT),
        platform: is_virtual_key_pressed(VK_LWIN) || is_virtual_key_pressed(VK_RWIN),
        function: false,
    }
}

#[inline]
pub(crate) fn current_capslock() -> Capslock {
    let on = unsafe { GetKeyState(VK_CAPITAL.0 as i32) & 1 } > 0;
    Capslock { on }
}

fn get_keystroke_key(
    vkey: VIRTUAL_KEY,
    scan_code: u32,
    modifiers: &mut Modifiers,
) -> Option<String> {
    let key = get_key_from_vkey(vkey);
    if modifiers.shift
        && need_to_convert_to_shifted_key(vkey)
        && let Some(shifted_key) = get_shifted_key(vkey, scan_code)
        && key.as_ref() != Some(&shifted_key)
    {
        modifiers.shift = false;
        return Some(shifted_key);
    }
    key
}

fn get_key_from_vkey(vkey: VIRTUAL_KEY) -> Option<String> {
    get_layout_key(vkey).map(|key| latin_key(key, vkey, false))
}

fn decode_key_char(buffer: &[u16]) -> Option<String> {
    String::from_utf16(buffer)
        .ok()
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

fn get_layout_key(vkey: VIRTUAL_KEY) -> Option<String> {
    let key_data = unsafe { MapVirtualKeyW(vkey.0 as u32, MAPVK_VK_TO_CHAR) };
    if key_data == 0 {
        return None;
    }

    // The high word contains dead key flag, the low word contains the character
    let key = char::from_u32(key_data & 0xFFFF)?;

    Some(key.to_ascii_lowercase().to_string())
}

#[inline]
fn need_to_convert_to_shifted_key(vkey: VIRTUAL_KEY) -> bool {
    matches!(
        vkey,
        VK_OEM_3
            | VK_OEM_MINUS
            | VK_OEM_PLUS
            | VK_OEM_4
            | VK_OEM_5
            | VK_OEM_6
            | VK_OEM_1
            | VK_OEM_7
            | VK_OEM_COMMA
            | VK_OEM_PERIOD
            | VK_OEM_2
            | VK_OEM_102
            | VK_OEM_8
            | VK_ABNT_C1
            | VK_0
            | VK_1
            | VK_2
            | VK_3
            | VK_4
            | VK_5
            | VK_6
            | VK_7
            | VK_8
            | VK_9
    )
}

fn get_shifted_key(vkey: VIRTUAL_KEY, scan_code: u32) -> Option<String> {
    get_layout_shifted_key(vkey, scan_code).map(|key| latin_key(key, vkey, true))
}

fn get_layout_shifted_key(vkey: VIRTUAL_KEY, scan_code: u32) -> Option<String> {
    generate_key_char(vkey, scan_code, false, true, false)
}

/// Names a key by its US layout character when the active layout has no Latin letters.
///
/// Windows already reports letter keys as `a` to `z` on every layout, but the other keys follow
/// the layout: without this, `ctrl-,` arrives as `ctrl-б` on a Russian keyboard. Latin layouts
/// keep their own keys, such as `ö` in German.
fn latin_key(key: String, vkey: VIRTUAL_KEY, shifted: bool) -> String {
    if key.is_ascii() || is_latin_layout() {
        return key;
    }
    match get_us_layout_key(vkey, shifted) {
        Some(us_key) => us_key.to_string(),
        None => key,
    }
}

fn is_latin_layout() -> bool {
    // SAFETY: Translating a virtual key only reads the active keyboard layout.
    let scan_code = unsafe { MapVirtualKeyW(VK_A.0 as u32, MAPVK_VK_TO_VSC) };
    generate_key_char(VK_A, scan_code, false, false, false).is_none_or(|key| key.is_ascii())
}

fn generate_key_char(
    vkey: VIRTUAL_KEY,
    scan_code: u32,
    control: bool,
    shift: bool,
    alt: bool,
) -> Option<String> {
    let mut state = [0; 256];
    if control {
        state[VK_CONTROL.0 as usize] = 0x80;
    }
    if shift {
        state[VK_SHIFT.0 as usize] = 0x80;
    }
    if alt {
        state[VK_MENU.0 as usize] = 0x80;
    }

    let mut buffer = [0; 8];
    let len = unsafe { ToUnicode(vkey.0 as u32, scan_code, Some(&state), &mut buffer, 0x5) };

    match len {
        len if len > 0 => decode_key_char(&buffer[..len as usize]),
        len if len < 0 => String::from_utf16(&buffer[..(-len as usize)]).ok(),
        _ => None,
    }
}

fn get_vkey_from_key_with_us_layout(key: &str) -> Option<(u16, bool)> {
    US_LAYOUT_KEYS.iter().find_map(|(vkey, base, shifted)| {
        (key == *base || key == *shifted).then(|| (vkey.0, key == *shifted))
    })
}

fn get_us_layout_key(vkey: VIRTUAL_KEY, shifted: bool) -> Option<&'static str> {
    US_LAYOUT_KEYS
        .iter()
        .find(|(candidate, _, _)| *candidate == vkey)
        .map(|(_, base, shifted_key)| if shifted { *shifted_key } else { *base })
}

/// The virtual keys whose characters depend on the layout, with their US characters without and
/// with shift.
const US_LAYOUT_KEYS: &[(VIRTUAL_KEY, &str, &str)] = &[
    (VK_OEM_3, "`", "~"),
    (VK_1, "1", "!"),
    (VK_2, "2", "@"),
    (VK_3, "3", "#"),
    (VK_4, "4", "$"),
    (VK_5, "5", "%"),
    (VK_6, "6", "^"),
    (VK_7, "7", "&"),
    (VK_8, "8", "*"),
    (VK_9, "9", "("),
    (VK_0, "0", ")"),
    (VK_OEM_MINUS, "-", "_"),
    (VK_OEM_PLUS, "=", "+"),
    (VK_OEM_4, "[", "{"),
    (VK_OEM_6, "]", "}"),
    (VK_OEM_5, "\\", "|"),
    (VK_OEM_1, ";", ":"),
    (VK_OEM_7, "'", "\""),
    (VK_OEM_COMMA, ",", "<"),
    (VK_OEM_PERIOD, ".", ">"),
    (VK_OEM_2, "/", "?"),
];

const CANDIDATE_VKEYS: &[VIRTUAL_KEY] = &[
    VK_OEM_3,
    VK_OEM_MINUS,
    VK_OEM_PLUS,
    VK_OEM_4,
    VK_OEM_5,
    VK_OEM_6,
    VK_OEM_1,
    VK_OEM_7,
    VK_OEM_COMMA,
    VK_OEM_PERIOD,
    VK_OEM_2,
    VK_OEM_102,
    VK_OEM_8,
    VK_ABNT_C1,
    VK_0,
    VK_1,
    VK_2,
    VK_3,
    VK_4,
    VK_5,
    VK_6,
    VK_7,
    VK_8,
    VK_9,
];

#[cfg(test)]
mod tests {
    use super::{
        WindowsKeyboardMapper, get_us_layout_key, get_vkey_from_key_with_us_layout,
        parse_normal_key,
    };
    use gpui::{Keystroke, Modifiers, PlatformKeyboardMapper};
    use windows::{
        Win32::{
            Foundation::LPARAM,
            UI::Input::KeyboardAndMouse::{
                ActivateKeyboardLayout, KLF_NOTELLSHELL, LoadKeyboardLayoutW, MAPVK_VK_TO_VSC,
                MapVirtualKeyW, SetKeyboardState, ToUnicode, VIRTUAL_KEY, VK_3, VK_DELETE, VK_DOWN,
                VK_END, VK_HOME, VK_INSERT, VK_LEFT, VK_LMENU, VK_MENU, VK_NEXT, VK_NUMPAD2,
                VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA,
                VK_OEM_PERIOD, VK_PRIOR, VK_RIGHT, VK_S, VK_UP,
            },
        },
        core::{PCWSTR, w},
    };

    /// Makes a layout active for the calling thread.
    fn activate_layout(id: PCWSTR) {
        // SAFETY: `id` is a static, null-terminated layout identifier.
        unsafe {
            let layout = LoadKeyboardLayoutW(id, KLF_NOTELLSHELL).unwrap();
            ActivateKeyboardLayout(layout, KLF_NOTELLSHELL).unwrap();
        }
    }

    fn press(vkey: VIRTUAL_KEY, modifiers: Modifiers) -> Keystroke {
        // SAFETY: Mapping a virtual key only reads the active keyboard layout.
        let scan_code = unsafe { MapVirtualKeyW(vkey.0 as u32, MAPVK_VK_TO_VSC) };
        parse_normal_key(vkey, LPARAM((scan_code as isize) << 16), modifiers)
            .unwrap()
            .0
    }

    #[test]
    fn test_shortcuts_on_russian_layout() {
        activate_layout(w!("00000419"));

        for (vkey, key, shifted_key) in [
            (VK_S, "s", "s"),
            (VK_OEM_COMMA, ",", "<"),
            (VK_OEM_PERIOD, ".", ">"),
            (VK_OEM_4, "[", "{"),
            (VK_OEM_6, "]", "}"),
            (VK_OEM_1, ";", ":"),
            (VK_OEM_7, "'", "\""),
            (VK_OEM_3, "`", "~"),
            // The layout's own ASCII characters stay.
            (VK_OEM_2, ".", ","),
            (VK_3, "3", "#"),
        ] {
            assert_eq!(press(vkey, Modifiers::control()).key, key);
            assert_eq!(press(vkey, Modifiers::control_shift()).key, shifted_key);
        }

        // Typing still produces the layout's character.
        let typed = press(VK_OEM_COMMA, Modifiers::none());
        assert_eq!(typed.key_char.as_deref(), Some("б"));
    }

    #[test]
    fn test_bindings_on_russian_layout() {
        activate_layout(w!("00000419"));
        let mapper = WindowsKeyboardMapper::new();

        for (binding, vkey, use_key_equivalents) in [
            ("ctrl-,", VK_OEM_COMMA, false),
            ("ctrl-,", VK_OEM_COMMA, true),
            ("ctrl-[", VK_OEM_4, false),
            ("ctrl-[", VK_OEM_4, true),
            // Bindings written with the layout's own letters keep working.
            ("ctrl-б", VK_OEM_COMMA, false),
            ("ctrl-х", VK_OEM_4, false),
        ] {
            let mapped =
                mapper.map_key_equivalent(Keystroke::parse(binding).unwrap(), use_key_equivalents);
            assert!(
                press(vkey, Modifiers::control()).should_match(&mapped),
                "{binding} with use_key_equivalents = {use_key_equivalents}"
            );
        }
    }

    #[test]
    fn shifted_punctuation_bindings_on_russian_layout() {
        activate_layout(w!("00000419"));
        let mapper = WindowsKeyboardMapper::new();

        for (binding, vkey) in [
            ("ctrl-shift-,", VK_OEM_COMMA),
            ("ctrl-shift-.", VK_OEM_PERIOD),
            ("ctrl-shift-;", VK_OEM_1),
        ] {
            let mapped = mapper.map_key_equivalent(Keystroke::parse(binding).unwrap(), false);
            assert!(
                press(vkey, Modifiers::control_shift()).should_match(&mapped),
                "{binding} mapped to {:?}",
                mapped.inner()
            );
            let plain = press(vkey, Modifiers::control());
            assert!(!plain.should_match(&mapped));
            assert_eq!(mapped.key(), plain.key);
            assert_eq!(*mapped.modifiers(), Modifiers::control_shift());
        }
    }

    #[test]
    fn shift_with_a_key_that_has_no_shifted_character() {
        // On the French layout, shift does nothing on the `²` key.
        activate_layout(w!("0000040c"));
        let mapper = WindowsKeyboardMapper::new();
        // SAFETY: Mapping a virtual key only reads the active keyboard layout.
        let scan_code = unsafe { MapVirtualKeyW(VK_OEM_7.0 as u32, MAPVK_VK_TO_VSC) };
        let press = |modifiers| {
            parse_normal_key(VK_OEM_7, LPARAM((scan_code as isize) << 16), modifiers)
                .map(|(keystroke, _)| keystroke)
        };
        let plain = press(Modifiers::control()).unwrap();
        assert_eq!(plain.key, "²");

        let binding = Keystroke::parse("ctrl-shift-²").unwrap();
        let mapped = mapper.map_key_equivalent(binding, false);
        assert!(!plain.should_match(&mapped));
        let shifted = press(Modifiers::control_shift()).expect("the key press is lost");
        assert!(shifted.should_match(&mapped));
        assert_eq!(*mapped.modifiers(), Modifiers::control_shift());
    }

    #[test]
    fn shift_with_a_key_that_types_the_same_character() {
        // On the Canadian French layout, the period key types `.` with and without shift.
        activate_layout(w!("00001009"));
        let mapper = WindowsKeyboardMapper::new();
        let plain = press(VK_OEM_PERIOD, Modifiers::control());
        let shifted = press(VK_OEM_PERIOD, Modifiers::control_shift());
        assert_eq!(plain.key, ".");

        for use_key_equivalents in [false, true] {
            let map = |binding| mapper.map_key_equivalent(binding, use_key_equivalents);
            let plain_binding = map(Keystroke::parse("ctrl-.").unwrap());
            let shifted_binding = map(Keystroke::parse("ctrl-shift-.").unwrap());

            assert!(plain.should_match(&plain_binding));
            assert!(!shifted.should_match(&plain_binding));
            assert!(shifted.should_match(&shifted_binding));
            assert!(!plain.should_match(&shifted_binding));
            assert_eq!(*plain_binding.modifiers(), Modifiers::control());
            assert_eq!(*shifted_binding.modifiers(), Modifiers::control_shift());
        }
    }

    #[test]
    fn a_character_typed_without_shift_is_preferred_to_another_key_with_shift() {
        // On the Icelandic layout, `'` has its own key and is also shift and the `´` key.
        activate_layout(w!("0000040f"));
        let mapped = WindowsKeyboardMapper::new()
            .map_key_equivalent(Keystroke::parse("ctrl-'").unwrap(), false);
        assert_eq!(mapped.key(), "'");
        assert_eq!(*mapped.modifiers(), Modifiers::control());
        assert!(press(VK_OEM_1, Modifiers::control()).should_match(&mapped));
    }

    #[test]
    fn test_us_layout_keys() {
        for (key, vkey, shifted) in [
            (",", VK_OEM_COMMA, false),
            ("<", VK_OEM_COMMA, true),
            ("#", VK_3, true),
        ] {
            assert_eq!(
                get_vkey_from_key_with_us_layout(key),
                Some((vkey.0, shifted))
            );
            assert_eq!(get_us_layout_key(vkey, shifted), Some(key));
        }
        assert_eq!(get_vkey_from_key_with_us_layout("a"), None);
        assert_eq!(get_us_layout_key(VK_S, false), None);
    }

    #[test]
    fn test_keyboard_mapper() {
        activate_layout(w!("00000409"));
        let mapper = WindowsKeyboardMapper::new();

        // Normal case
        let keystroke = Keystroke {
            modifiers: Modifiers::control(),
            key: "a".to_string(),
            key_char: None,
        };
        let mapped = mapper.map_key_equivalent(keystroke.clone(), true);
        assert_eq!(*mapped.inner(), keystroke);
        assert_eq!(mapped.key(), "a");
        assert_eq!(*mapped.modifiers(), Modifiers::control());

        // Shifted case, ctrl-$
        let keystroke = Keystroke {
            modifiers: Modifiers::control(),
            key: "$".to_string(),
            key_char: None,
        };
        let mapped = mapper.map_key_equivalent(keystroke.clone(), true);
        assert_eq!(*mapped.inner(), keystroke);
        assert_eq!(mapped.key(), "4");
        assert_eq!(*mapped.modifiers(), Modifiers::control_shift());

        // Shifted case, but shift is true
        let keystroke = Keystroke {
            modifiers: Modifiers::control_shift(),
            key: "$".to_string(),
            key_char: None,
        };
        let mapped = mapper.map_key_equivalent(keystroke, true);
        assert_eq!(mapped.inner().modifiers, Modifiers::control());
        assert_eq!(mapped.key(), "4");
        assert_eq!(*mapped.modifiers(), Modifiers::control_shift());

        // Windows style
        let keystroke = Keystroke {
            modifiers: Modifiers::control_shift(),
            key: "4".to_string(),
            key_char: None,
        };
        let mapped = mapper.map_key_equivalent(keystroke, true);
        assert_eq!(mapped.inner().modifiers, Modifiers::control());
        assert_eq!(mapped.inner().key, "$");
        assert_eq!(mapped.key(), "4");
        assert_eq!(*mapped.modifiers(), Modifiers::control_shift());
    }

    #[test]
    fn test_decode_layout_name() {
        use super::decode_layout_name;

        let full_nul: Vec<u16> = "00000409\0".encode_utf16().collect();
        assert_eq!(decode_layout_name(&full_nul), "00000409");

        let short_nul: Vec<u16> = "0409\0XXXX".encode_utf16().collect();
        assert_eq!(decode_layout_name(&short_nul), "0409");

        let no_nul: Vec<u16> = "00000419".encode_utf16().collect();
        assert_eq!(decode_layout_name(&no_nul), "00000419");

        assert_eq!(decode_layout_name(&[]), "");
    }

    #[test]
    fn test_scan_code_from_lparam() {
        use super::scan_code_from_lparam;
        use windows::Win32::Foundation::LPARAM;

        assert_eq!(scan_code_from_lparam(LPARAM(0x001E_0001)), 0x001E);
        assert_eq!(scan_code_from_lparam(LPARAM(0x611E_0001)), 0x011E);
        assert_eq!(scan_code_from_lparam(LPARAM(0x801E_0001)), 0x801E);
        assert_eq!(scan_code_from_lparam(LPARAM(0xE11E_0001)), 0x811E);
    }

    #[test]
    fn only_the_number_pad_enters_alt_codes() {
        /// What Windows types when Alt is released after a key with these `lParam` flags.
        fn typed_with_alt(vkey: VIRTUAL_KEY, scan_code: isize) -> String {
            let mut state = [0; 256];
            state[VK_MENU.0 as usize] = 0x80;
            state[VK_LMENU.0 as usize] = 0x80;
            // SAFETY: The state has an entry for each virtual key and belongs to this thread.
            unsafe { SetKeyboardState(&state) }.unwrap();
            parse_normal_key(vkey, LPARAM((0x2000 | scan_code) << 16), Modifiers::alt());

            let released = [0; 256];
            // SAFETY: As above.
            unsafe { SetKeyboardState(&released) }.unwrap();
            let mut buffer = [0; 8];
            // SAFETY: The state has 256 entries and the buffer is writable for its whole length.
            let len =
                unsafe { ToUnicode(VK_MENU.0.into(), 0x8038, Some(&released), &mut buffer, 0) };
            String::from_utf16(&buffer[..len as usize]).unwrap()
        }

        activate_layout(w!("00000409"));
        for (vkey, scan_code) in [
            (VK_DOWN, 0x50),
            (VK_UP, 0x48),
            (VK_LEFT, 0x4B),
            (VK_RIGHT, 0x4D),
            (VK_HOME, 0x47),
            (VK_END, 0x4F),
            (VK_PRIOR, 0x49),
            (VK_NEXT, 0x51),
            (VK_INSERT, 0x52),
            (VK_DELETE, 0x53),
        ] {
            assert_eq!(typed_with_alt(vkey, 0x100 | scan_code), "", "{vkey:?}");
        }
        assert_eq!(typed_with_alt(VK_NUMPAD2, 0x50), "☻");
        // The same key of the number pad without Num Lock.
        assert_eq!(typed_with_alt(VK_DOWN, 0x50), "☻");
    }

    #[test]
    fn test_parse_normal_key_ignores_repeat_and_altdown_flags() {
        use super::parse_normal_key;
        use windows::Win32::{
            Foundation::LPARAM,
            UI::Input::KeyboardAndMouse::{VK_3, VK_OEM_COMMA, VK_S},
        };

        for (vkey, scan_code) in [(VK_S, 0x1F_isize), (VK_3, 0x04), (VK_OEM_COMMA, 0x33)] {
            let unflagged = parse_normal_key(vkey, LPARAM(scan_code << 16), Modifiers::none());
            let flagged =
                parse_normal_key(vkey, LPARAM((0x6000 | scan_code) << 16), Modifiers::none());
            assert_eq!(flagged, unflagged);
        }
    }

    #[test]
    fn a_key_missing_from_the_layout_keeps_shift() {
        let mapper = WindowsKeyboardMapper {
            key_to_vkey: Default::default(),
            vkey_to_key: Default::default(),
            vkey_to_shifted: Default::default(),
        };
        let keystroke = Keystroke {
            modifiers: Modifiers::control_shift(),
            key: "-".to_string(),
            key_char: None,
        };
        let mapped = mapper.map_key_equivalent(keystroke.clone(), true);
        assert_eq!(*mapped.inner(), keystroke);
        assert_eq!(*mapped.modifiers(), Modifiers::control_shift());
    }

    #[test]
    fn decode_key_char_rejects_dead_key_plus_control_char() {
        use super::decode_key_char;

        assert_eq!(decode_key_char(&['a' as u16]).as_deref(), Some("a"));
        assert_eq!(
            decode_key_char(&['^' as u16, 'b' as u16]).as_deref(),
            Some("^b")
        );

        assert_eq!(decode_key_char(&['\r' as u16]), None);
        assert_eq!(decode_key_char(&['^' as u16, '\x08' as u16]), None);
        assert_eq!(decode_key_char(&['^' as u16, '\n' as u16]), None);
        assert_eq!(decode_key_char(&['^' as u16, '\x1b' as u16]), None);
        assert_eq!(decode_key_char(&[]), None);
    }
}
