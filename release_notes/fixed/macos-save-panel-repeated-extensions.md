gpui_platform_macos: Keep the full name chosen in the save dialog when it repeats its
extension. `photo.jpg.jpg` was returned as `photo.jpg` on macOS 15 and later. Remove the
extension that macOS adds to a name with several dots, such as `foo.html.haml`.
