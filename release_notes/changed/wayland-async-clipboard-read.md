gpui_platform_linux: On Wayland, `App::read_clipboard_async` now waits for the
application that owns the clipboard in the background. Use it instead of
`App::read_clipboard` to keep the UI responsive when that application hangs.
