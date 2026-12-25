gpui_platform_linux: A panic in a background task or on the timer thread ends
the process, as on macOS and Windows, instead of removing that thread for the
rest of the app's run.
