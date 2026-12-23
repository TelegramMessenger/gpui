gpui_platform_linux: Keep background tasks running while programs started by
`App::open_with_system` are open. Without a desktop environment, each of them occupied a
background thread until it was closed.
