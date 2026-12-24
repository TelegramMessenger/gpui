gpui_platform_linux: Reject negative initial X11 window sizes, clamp oversized
initial dimensions to `u16::MAX`, and clamp X11 resize dimensions to at least 1
device pixel.
