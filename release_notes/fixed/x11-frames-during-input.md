gpui_platform_linux: Keep drawing X11 windows while input arrives faster than it
is handled, for example from a mouse with a high polling rate. The window froze
until the pointer stopped.
