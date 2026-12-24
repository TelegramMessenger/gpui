gpui_platform_linux: Load the list of system fonts on another thread, so that a
Linux application shows its first window sooner when the font files are not in
memory yet.
