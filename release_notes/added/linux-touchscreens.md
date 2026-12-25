gpui_platform_linux: A finger on a touchscreen reaches the window on Wayland (`wl_touch`) and on X11 (XInput 2.2). A tap
clicks, a pan scrolls and coasts on, and views can claim long presses and touch drags, as on iOS and the web. Two fingers
are passed on as raw touches, but GPUI recognizes only one of them so far.
