gpui_platform_linux: On X11, return the newly focused window from
`App::active_window` in activation observers. It returned `None` when a window
was activated and the old window when it was deactivated.
