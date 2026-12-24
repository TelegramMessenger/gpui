gpui_platform_linux: Open a file with the other launchers of the desktop, such as
`gio open`, in `App::open_with_system` when `xdg-open` is not installed, as for
links and folders. Nothing happened before.
