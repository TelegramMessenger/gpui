gpui_platform_linux: Withdraw an X11 attention request when the window is focused,
and ignore requests from the focused window, also under window managers that don't
support `_NET_WM_STATE_FOCUSED`.
