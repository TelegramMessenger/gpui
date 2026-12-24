gpui_platform_linux: On X11, a window with its own shadow that becomes fullscreen, maximized or tiled
tells the window manager at once that it has no shadow there. It kept the old margins and the old
blurred area until the app set its inset again.
