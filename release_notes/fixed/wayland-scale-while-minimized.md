gpui_platform_linux: Keep the scale of a window that is minimized or on a hidden workspace on
Wayland compositors without fractional scales, such as GNOME 42. It was drawn again for a scale of
1, and was blurry when it came back.
