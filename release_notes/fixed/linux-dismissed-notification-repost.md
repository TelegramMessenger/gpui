gpui_platform_linux: Close an in-flight system notification that finishes showing
after `App::dismiss_system_notification` and a new post with the same tag, so it
no longer stays on screen or delivers stale responses.
