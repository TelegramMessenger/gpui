gpui_platform_linux: On X11, `Window::inner_window_bounds` leaves the client
inset out of the restore bounds of maximized and fullscreen windows that draw
their own decorations, as on Wayland. An app that saves these bounds and adds
its shadow back when it opens the window made it larger by the shadow.
