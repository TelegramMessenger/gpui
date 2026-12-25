use std::{
    cell::Cell,
    ffi::{c_uint, c_void},
};

use gpui_util::ResultExt;
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES, SPI_SETWHEELSCROLLCHARS,
    SPI_SETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SystemParametersInfoW,
};

/// Windows settings pulled from SystemParametersInfo
/// https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-systemparametersinfow
#[derive(Default, Debug, Clone)]
pub(crate) struct WindowsSystemSettings {
    pub(crate) mouse_wheel_settings: MouseWheelSettings,
}

/// How far one wheel notch scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WheelScrollAmount {
    /// One screen, for the "One screen at a time" setting.
    Page,
    /// A number of lines, or characters for horizontal scrolling.
    Units(u32),
}

impl WheelScrollAmount {
    fn from_system_parameter(value: u32) -> Self {
        /// Not exposed by the `windows` crate.
        const WHEEL_PAGESCROLL: u32 = u32::MAX;

        match value {
            WHEEL_PAGESCROLL => Self::Page,
            units => Self::Units(units),
        }
    }
}

impl Default for WheelScrollAmount {
    fn default() -> Self {
        Self::Units(0)
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct MouseWheelSettings {
    /// SEE: SPI_GETWHEELSCROLLCHARS
    pub(crate) wheel_scroll_chars: Cell<WheelScrollAmount>,
    /// SEE: SPI_GETWHEELSCROLLLINES
    pub(crate) wheel_scroll_lines: Cell<WheelScrollAmount>,
}

impl WindowsSystemSettings {
    pub(crate) fn new() -> Self {
        let settings = Self::default();
        settings.mouse_wheel_settings.update();
        settings
    }

    pub(crate) fn update(&self, wparam: usize) {
        if matches!(
            SYSTEM_PARAMETERS_INFO_ACTION(wparam as u32),
            SPI_SETWHEELSCROLLLINES | SPI_SETWHEELSCROLLCHARS
        ) {
            self.mouse_wheel_settings.update();
        }
    }
}

impl MouseWheelSettings {
    fn update(&self) {
        for (action, setting) in [
            (SPI_GETWHEELSCROLLCHARS, &self.wheel_scroll_chars),
            (SPI_GETWHEELSCROLLLINES, &self.wheel_scroll_lines),
        ] {
            let mut value = c_uint::default();
            // SAFETY: Both actions write one UINT to the supplied buffer during the call.
            let result = unsafe {
                SystemParametersInfoW(
                    action,
                    0,
                    Some((&mut value) as *mut c_uint as *mut c_void),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS::default(),
                )
            };
            if result.log_err().is_some() {
                setting.set(WheelScrollAmount::from_system_parameter(value));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_setting_changes_refresh_both_axes() {
        let settings = WindowsSystemSettings::new();
        let wheel = &settings.mouse_wheel_settings;
        let stale = WheelScrollAmount::Units(u32::MAX);
        for action in [SPI_SETWHEELSCROLLCHARS, SPI_SETWHEELSCROLLLINES] {
            wheel.wheel_scroll_chars.set(stale);
            wheel.wheel_scroll_lines.set(stale);
            settings.update(action.0 as usize);
            assert_ne!(wheel.wheel_scroll_chars.get(), stale);
            assert_ne!(wheel.wheel_scroll_lines.get(), stale);
        }
    }

    #[test]
    fn page_scroll_parameter_is_not_a_unit_count() {
        for (value, expected) in [
            (0, WheelScrollAmount::Units(0)),
            (3, WheelScrollAmount::Units(3)),
            (u32::MAX, WheelScrollAmount::Page),
        ] {
            assert_eq!(WheelScrollAmount::from_system_parameter(value), expected);
        }
    }
}
