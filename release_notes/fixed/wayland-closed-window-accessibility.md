gpui_platform_linux: Take a closed Wayland window out of the accessibility tree
while a window that was opened from it is still open. Screen readers kept
listing it.
