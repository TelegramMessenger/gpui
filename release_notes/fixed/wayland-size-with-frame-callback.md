gpui_platform_linux: Stop a window on Sway from switching between two sizes
without end after a resize, when its frames take long to draw. A Wayland frame
now has the size that arrives together with its frame callback.
