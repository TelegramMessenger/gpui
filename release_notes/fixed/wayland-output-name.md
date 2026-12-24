gpui_platform_linux: Identify monitors on older Wayland compositors, such as GNOME 43.
`PlatformDisplay::uuid` always failed there, so apps could not remember the monitor of a window.
