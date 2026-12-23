gpui: Leave out a `Pane > Editor && mode == full` binding in `Keymap::bindings_for_action`
when a later `null` for the same keys uses `Pane > Editor`, `mode` or `mode != other`.
