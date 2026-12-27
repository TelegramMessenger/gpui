gpui_platform_linux: On Wayland, run timers and foreground tasks while several windows
draw on the GPU. Two animated windows that together needed about a frame's time could
hold them back until an animation ended, so the app stopped responding.
