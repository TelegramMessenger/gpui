gpui_platform_macos, gpui_platform_windows: `Application::run` now returns and
drops the app's state when a macOS app with windows quits, and when Windows ends
the session or closes the app for an update. Both used to end the process right
after the quit handlers, so code after `run` and destructors never ran. Check
that any code after `run` is meant to run at quit. Keep required cleanup in
`App::on_app_quit`, since the system can still end the process early.
