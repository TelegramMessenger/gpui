gpui_platform_linux: Windows with nothing to draw no longer wake the app on
X11 at every refresh of the monitor, and the first frame after a pause is
drawn at once instead of at the next refresh.
