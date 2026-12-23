gpui_platform_linux: Coalesce queued resize notifications on headless windows so `Window::resize` bursts notify bounds observers once and skip net no-ops.
