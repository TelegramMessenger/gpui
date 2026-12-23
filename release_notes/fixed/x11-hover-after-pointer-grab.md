gpui_platform_linux: On X11, update the cursor and `Window::is_window_hovered`
after a mouse button that was pressed in another app is released over a GPUI
window. They stayed unchanged until the pointer left the window and came back.
