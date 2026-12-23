gpui_platform_linux: Wait for the notification server to answer the close
request before completing `App::dismiss_system_notification` when the server
hasn't returned the notification ID yet.
