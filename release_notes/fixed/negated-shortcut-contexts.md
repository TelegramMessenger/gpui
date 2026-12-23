gpui: `Keymap::bindings_for_action` now omits shortcuts disabled by a
broader negated context, such as `!Menu` covering `!(Menu || Dialog)`.
