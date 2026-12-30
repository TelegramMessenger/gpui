gpui, gpui_platform_linux: `App::clipboard_formats` gives an app the clipboard with
all its formats on Wayland, where only the connection of a window can use it without
data control: list what can be pasted, read one format in the background, copy several,
and hear when something else was copied. It is `None` on other platforms.
