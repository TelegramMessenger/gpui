gpui_platform_macos: Include floating windows and dialogs in `App::window_stack`. They were left out,
so the active window could be missing from the list.
