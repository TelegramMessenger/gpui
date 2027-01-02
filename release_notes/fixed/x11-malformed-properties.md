gpui_platform_linux: On X11, no longer panic when another program sets a malformed
`_GTK_EDGE_CONSTRAINTS` property on a window, and don't let the sender of a large
clipboard transfer choose how much memory to reserve.
