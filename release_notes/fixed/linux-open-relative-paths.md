gpui_platform_linux: Open relative file names such as `-report.pdf` and `notes:today.txt` as local files in `App::open_with_system` instead of passing them to `xdg-open` as options or URLs.
