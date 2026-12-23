gpui_platform_linux: An event for a hidden X11 window, such as a request to
close it, is handled at once also while Mesa still presents the last frame.
Before, it could wait until another event arrived.
