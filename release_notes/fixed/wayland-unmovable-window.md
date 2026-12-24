gpui_platform_linux: A Wayland window opened with `is_movable: false` no longer asks the compositor to move it
when the app calls `start_window_move`, as the X11 and Windows windows already behave.
