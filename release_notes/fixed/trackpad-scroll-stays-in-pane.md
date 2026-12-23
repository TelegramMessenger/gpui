gpui: Keep a trackpad scroll and its momentum in the pane where the gesture started when the
pointer moves over another one. Elements that call `Hitbox::should_handle_scroll` get this too.
