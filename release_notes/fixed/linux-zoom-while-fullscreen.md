gpui_platform_linux: Ignore `Window::zoom_window` while the window is fullscreen. Before, the
window was maximized after it left fullscreen, or lost its maximized state.
