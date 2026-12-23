gpui_platform_macos, gpui_platform_windows: Keep a handler that
`Window::on_window_should_close` registers while the previous one is running.
The previous handler was restored over it.
