gpui_platform_linux: Name a key that has no US symbol after the character it
types, such as `ü` and `ó` on a Hungarian keyboard, so that bindings like
`alt-ü` work. It was reported by its X keysym name, `udiaeresis`: write bindings
that used such a name with the character instead.
