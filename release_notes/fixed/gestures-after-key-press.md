gpui: Keep calling `on_pinch`, `on_back_gesture`, `on_mouse_pressure` and
`on_mouse_exit` after a key press. They stayed silent until the mouse moved.
