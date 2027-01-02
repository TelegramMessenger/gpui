gpui: `Window::refresh` and `Context::notify` called from a focus listener,
such as `on_blur` or `on_focus_lost`, schedule another frame. `notify` also
reaches the entity's observers.
