gpui_platform_macos: Return `false` from `Window::is_maximized` for windows that
can't be resized. It was always `true` for them.
