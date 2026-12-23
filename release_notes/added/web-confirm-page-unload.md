gpui_platform_web: `Window::on_window_should_close` now works in the browser.
When the callback returns `false`, the browser asks before the tab is closed,
reloaded or navigated away.
