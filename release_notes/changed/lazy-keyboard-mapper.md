gpui_platform_linux: The keyboard map is read when the first key binding needs it instead of at start, which saves about 3.8 million instructions of the main thread of a starting app.
