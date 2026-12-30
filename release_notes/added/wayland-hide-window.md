gpui, gpui_platform_linux: `Window::hide_window` takes a Wayland window off the
screen until `Window::activate_window` shows it again, so an application with a
tray icon can hide its window where the compositor doesn't offer to minimize it,
as in Sway. It returns `false` on other platforms.
