gpui_platform_linux: Recognize `text/plain` clipboard offers with `charset=utf-8`
when additional MIME parameters, spaces around `=`, quoted values, or trailing
semicolons are present on X11 and Wayland.
