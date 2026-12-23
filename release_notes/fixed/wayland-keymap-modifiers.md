gpui_platform_linux: Keep the held modifiers and the active layout when a Wayland
compositor sends the keymap again. The first shortcut after the focus left a text field
could lose its Shift with an input method such as Fcitx 5, so Ctrl+Shift+6 was Ctrl+6.
