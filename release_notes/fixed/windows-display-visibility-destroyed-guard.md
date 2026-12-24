gpui_platform_windows: Skip deferred display-change and visibility callbacks
after the native window has been destroyed so they do not query a destroyed
`HWND` or restore cleared callbacks.
