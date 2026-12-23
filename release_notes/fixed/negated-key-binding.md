gpui: `Keymap::bindings_for_action` now omits shortcuts bound under `!(mode == insert)` when a later `null` disables them under `mode != insert`.
