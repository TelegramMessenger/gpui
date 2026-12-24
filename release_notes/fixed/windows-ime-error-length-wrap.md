gpui_platform_windows: Check negative `ImmGetCompositionStringW` error codes
before casting to `usize` when querying IME cursor position and composition
attributes.
