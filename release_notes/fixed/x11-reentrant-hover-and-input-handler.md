gpui_platform_linux: On X11, keep hover callbacks and input handlers replaced re-entrantly during hover, key input, or IME handling instead of overwriting them with the previous handler.
