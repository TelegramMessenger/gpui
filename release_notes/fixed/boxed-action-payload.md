gpui: Pass the dispatched action to `on_boxed_action` listeners instead of the
value used to register them. If a listener needs the registered value, clone it
with `boxed_clone` and capture the clone in the listener.
