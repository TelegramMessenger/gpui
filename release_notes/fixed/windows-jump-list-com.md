gpui_platform_windows: Update the taskbar jump list even if nothing else in the
app has initialized COM for background threads. `App::set_dock_menu` and
`App::update_jump_list` could have no effect.
