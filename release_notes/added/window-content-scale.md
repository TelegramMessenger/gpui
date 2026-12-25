gpui: `Window::set_content_scale` enlarges or shrinks everything a window
shows, as the zoom of a browser does. The window keeps its size, text and
shapes stay sharp, and pointer events, drags, input methods, insets and
anchored popups follow the scale. `Window::content_scale` returns it, 1 by
default, and `Window::scale_factor` includes it.
