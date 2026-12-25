gpui_platform_linux: Forget the notifications on screen when the notification server
restarts or is replaced. The new server gives their ids to other notifications, so
dismissing or updating an old one closed or replaced one that belonged to something else.
Late signals from a replaced server no longer count for the notifications of the new one.
