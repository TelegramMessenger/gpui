gpui_platform_linux: On X11 and Wayland, drop a stale input handler and end
active IME sessions when text focus changes or is lost during key, IME, or
query callbacks.
