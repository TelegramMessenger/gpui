gpui: Calling `App::stop_active_drag` from a `can_drop` or `drag_over` callback
now stops the drag instead of letting it come back after the callback.
