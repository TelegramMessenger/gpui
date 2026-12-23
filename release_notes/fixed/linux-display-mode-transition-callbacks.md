gpui_platform_linux: Stop invoking keyboard layout and display change callbacks
when `LinuxPlatform` drops, and clear pending display mode transitions before
running those callbacks so they can call `App::request_windowing`.
