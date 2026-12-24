gpui_platform_linux: On X11, `Window::window_bounds` gives the right place to restore a maximized
or fullscreen window to after the scale changed. A window reopened with it could be on another
monitor.
