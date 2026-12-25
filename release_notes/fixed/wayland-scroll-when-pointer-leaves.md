gpui_platform_linux: Report `TouchPhase::Cancelled` when the pointer leaves a window during a
touchpad scroll on Wayland, such as when another window opens under it. The scroll never ended.
