use gpui::WindowAppearance;
use objc2::{msg_send, rc::Retained};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAccessibilityHighContrastAqua,
    NSAppearanceNameAccessibilityHighContrastDarkAqua,
    NSAppearanceNameAccessibilityHighContrastVibrantDark,
    NSAppearanceNameAccessibilityHighContrastVibrantLight, NSAppearanceNameAqua,
    NSAppearanceNameDarkAqua, NSAppearanceNameVibrantDark, NSAppearanceNameVibrantLight,
};
use objc2_foundation::NSString;

pub(crate) fn window_appearance_from_native(appearance: Option<&NSAppearance>) -> WindowAppearance {
    let Some(appearance) = appearance else {
        return WindowAppearance::Light;
    };
    let name: Option<Retained<NSString>> = unsafe { msg_send![appearance, name] };
    name.map_or(WindowAppearance::Light, |name| {
        window_appearance_from_name(&name)
    })
}

fn window_appearance_from_name(name: &NSString) -> WindowAppearance {
    // SAFETY: The names are immutable AppKit constants.
    let appearances = unsafe {
        [
            (NSAppearanceNameAqua, WindowAppearance::Light),
            (NSAppearanceNameDarkAqua, WindowAppearance::Dark),
            (NSAppearanceNameVibrantLight, WindowAppearance::VibrantLight),
            (NSAppearanceNameVibrantDark, WindowAppearance::VibrantDark),
            // AppKit reports these while "Increase contrast" is on.
            (
                NSAppearanceNameAccessibilityHighContrastAqua,
                WindowAppearance::Light,
            ),
            (
                NSAppearanceNameAccessibilityHighContrastDarkAqua,
                WindowAppearance::Dark,
            ),
            (
                NSAppearanceNameAccessibilityHighContrastVibrantLight,
                WindowAppearance::VibrantLight,
            ),
            (
                NSAppearanceNameAccessibilityHighContrastVibrantDark,
                WindowAppearance::VibrantDark,
            ),
        ]
    };
    if let Some((_, appearance)) = appearances.into_iter().find(|(known, _)| *known == name) {
        appearance
    } else {
        println!("unknown appearance: {name:?}");
        WindowAppearance::Light
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_contrast_appearances_stay_light_or_dark() {
        for (name, expected) in [
            ("NSAppearanceNameAqua", WindowAppearance::Light),
            ("NSAppearanceNameDarkAqua", WindowAppearance::Dark),
            ("NSAppearanceNameAccessibilityAqua", WindowAppearance::Light),
            (
                "NSAppearanceNameAccessibilityDarkAqua",
                WindowAppearance::Dark,
            ),
            (
                "NSAppearanceNameAccessibilityVibrantLight",
                WindowAppearance::VibrantLight,
            ),
            (
                "NSAppearanceNameAccessibilityVibrantDark",
                WindowAppearance::VibrantDark,
            ),
        ] {
            assert_eq!(
                window_appearance_from_name(&NSString::from_str(name)),
                expected,
                "{name}"
            );
        }
    }
}
