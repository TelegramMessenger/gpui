gpui, gpui_platform_linux: Raising the minimum size of a tiled Wayland window
no longer makes it grow past the edges of its tile, even when the compositor
draws the frame.
