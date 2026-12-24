gpui_platform_linux: Clamp Wayland `xdg_toplevel.set_min_size` dimensions to
non-negative integers so negative or non-finite minimum sizes do not trigger a
fatal `invalid_size` protocol error.
