gpui_platform_linux: On X11, ignore an `Xft.dpi` resource that isn't a positive
number. `Xft.dpi: 0` gave windows a scale factor of zero.
