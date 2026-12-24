gpui: `Entity::update_in`, `WeakEntity::update_in` and `with_window` of async contexts no longer run
their callback in a window that is closing. They fail like the other async updates of such a window.
