gpui: `Window::default_prevented` is `false` when `on_mouse_up` runs for a touch tap on a focusable
element and when `on_scroll` runs for a step of a touch fling. Listeners that check it ignored
these events.
