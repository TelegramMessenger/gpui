gpui_platform_linux: On X11, a running app follows a change of
`Gdk/WindowScalingFactor`, the only setting that Xfce changes for the window
scaling. Before, it kept the scale that it started with until a restart.
