use gpui::PlatformKeyboardLayout;

/// The browser reports the key for each event, but not the name or ID of
/// the active system layout. Use [`gpui::App::platform_info`] for the host
/// operating system's shortcut conventions.
pub struct WebKeyboardLayout;

impl PlatformKeyboardLayout for WebKeyboardLayout {
    fn id(&self) -> &str {
        "web-default"
    }

    fn name(&self) -> &str {
        "Web Default"
    }
}
