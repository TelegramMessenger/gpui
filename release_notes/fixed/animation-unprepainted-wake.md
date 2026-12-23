gpui: Cancel pending `with_steps` and `with_max_fps` animation timers when an
element is laid out without being prepainted (for example inside a `.hidden()`
parent or a scrolled-away `uniform_list` row).
