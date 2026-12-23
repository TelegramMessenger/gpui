gpui_platform_web: Verify adjusted UTF-16 ranges in the IME mirror and keep the
`move_selection_within_window` fast path instead of falling back to full window
recalculation in `sync` when a non-BMP character immediately follows the
mirrored window.
