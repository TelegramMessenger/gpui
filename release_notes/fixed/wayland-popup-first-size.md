gpui_platform_linux: Open Wayland popups at the size they ask for. A popup that
was resized in its first draw kept its old size, and one that drew its own
shadow, with a client inset, became larger by that shadow.
