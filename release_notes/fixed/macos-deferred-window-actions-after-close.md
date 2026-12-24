gpui_platform_macos: Skip deferred `merge_all_windows`,
`move_tab_to_new_window`, and `show_character_palette` calls once a window has
closed instead of messaging a released `NSWindow`.
