gpui_platform_linux: Sync initial window focus and keep AT-SPI focus consistent
across callbacks on X11 and Wayland, and report scaled window size to AT-SPI on
Wayland so screen readers see active windows and valid root extents.
