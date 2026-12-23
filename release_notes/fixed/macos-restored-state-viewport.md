gpui_platform_macos: Lay out a window at its restored size after
`Window::restore_native_window_state`. It kept the size it was opened with until
the next resize.
