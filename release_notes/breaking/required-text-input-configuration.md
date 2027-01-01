gpui: `PlatformWindow::set_text_input_configuration` no longer has a default
implementation. Custom platform implementations must add it, as an explicit
no-op if the platform has no equivalent.
