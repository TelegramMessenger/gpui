gpui_platform_linux, gpui_renderer_wgpu: The first window on Linux shows a few
milliseconds sooner. The compose table of the locale is loaded with the first key
press that can use it, and Fontconfig is asked for the default UI font on a thread
of its own.
