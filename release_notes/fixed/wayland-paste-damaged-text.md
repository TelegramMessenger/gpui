gpui_platform_linux: Text with a byte that is not UTF-8, as a terminal can copy it, is pasted on Wayland with a
replacement character for that byte, as on X11, instead of not at all.
