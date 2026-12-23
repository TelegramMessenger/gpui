gpui_platform_linux: On Wayland, restore the default arrow cursor after hiding
it during keyboard input even when no cursor style was set yet. Previously the
pointer could stay invisible after moving the mouse or losing keyboard focus,
and `wp_cursor_shape_device_v1.set_shape` could run without a pointer-focused
window.
