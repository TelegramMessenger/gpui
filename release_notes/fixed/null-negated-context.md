gpui: Keep a binding for `Pane > !Editor` in `Keymap::bindings_for_action` when
a later `null` or `Unbind` binding uses `!Editor`. The binding still runs inside
an `Editor`, where the later one does not apply.
