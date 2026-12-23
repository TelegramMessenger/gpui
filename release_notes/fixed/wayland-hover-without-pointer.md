gpui_platform_linux: Don't hover the element in the top left corner of a Wayland window
that opens while the pointer is elsewhere. `Window::mouse_position` is now outside of a
window that the pointer is not over, not `(0, 0)` or the position in another window.
