gpui_platform_linux: When Wayland removes a seat, GPUI stops returning its
clipboard and primary selection. Copying on a replacement seat now waits
for a key or button press on that seat.
