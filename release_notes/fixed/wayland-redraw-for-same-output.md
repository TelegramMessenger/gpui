gpui_platform_linux: On Wayland, don't draw a window again from scratch each time it enters or
leaves a monitor, for example when it opens, is minimized or comes back, unless the scale or the
order of the subpixels changes.
