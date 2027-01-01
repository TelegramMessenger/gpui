gpui_platform_linux: On Wayland, `App::read_clipboard` now gives up after four
seconds in total, as another application controls the data. Previously, each
clipboard format had its own limit of thirty seconds, so a slow application could
freeze GPUI. Background reads and file drops may still take thirty seconds if the
data keeps arriving.
