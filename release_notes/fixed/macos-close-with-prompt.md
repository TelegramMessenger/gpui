gpui_platform_macos: Cancel the answer of an open `Window::prompt` when its
window closes, and free the window. Before, the answer never arrived and the
closed window stayed in memory.
