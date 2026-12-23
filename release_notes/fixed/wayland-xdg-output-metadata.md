gpui_platform_linux: Read `zxdg_output_v1` logical position and output name on
Wayland so display bounds reflect logical positions and `PlatformDisplay::uuid`
works when `wl_output.name` is absent.
