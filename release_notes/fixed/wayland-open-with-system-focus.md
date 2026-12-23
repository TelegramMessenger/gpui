gpui_platform_linux: On Wayland, `App::open_with_system` lets the program that
opens the file take the focus, as `App::open_url` does. If it was already running,
its window stayed behind the app's window.
