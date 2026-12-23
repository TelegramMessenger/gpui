gpui_platform_linux: Use the width or height that a Wayland compositor gives a
window when it leaves only the other one to the app. niri does this for windows
without a default column width, and they ignored the height of their column.
