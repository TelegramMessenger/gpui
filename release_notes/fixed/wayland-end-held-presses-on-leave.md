gpui_platform_linux: Cancel held mouse presses on Wayland when the pointer leaves the
window without sending button releases (such as during an interactive move, resize, popup,
compositor shortcut, or pointer disconnect), so buttons and drags do not stay stuck.
