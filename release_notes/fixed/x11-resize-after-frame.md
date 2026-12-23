gpui_platform_linux: Keep the edges of a window painted while it is resized on X11
under window managers such as Mutter. GPUI asked for the next size before it had
drawn the last one.
