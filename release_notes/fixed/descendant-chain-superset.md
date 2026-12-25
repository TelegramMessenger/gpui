gpui: Leave out bindings for multi-level `>` context chains such as
`Workspace > Pane > Editor` in `Keymap::bindings_for_action` when a later
`null` or `Unbind` disables the same keys in a wider chain such as
`Workspace > Editor` or with different grouping like `Workspace > (Pane > Editor)`.
