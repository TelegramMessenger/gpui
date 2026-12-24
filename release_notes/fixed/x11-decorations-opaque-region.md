gpui_platform_linux: On X11, a window that switches between its own and the system's decorations draws
itself again at once. It kept its old shadow, corners and opaque area until something else in it
changed.
