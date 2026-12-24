gpui: Fix a panic in debug builds when a screen reader is connected and nested
elements track the same focused handle. The inner element is reported as focused.
