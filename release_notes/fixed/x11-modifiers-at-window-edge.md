gpui_platform_linux: On X11, keep held modifiers in `Window::modifiers` when the pointer enters or
leaves a window. They were gone until another modifier was pressed or released, or the pointer moved
in the window.
