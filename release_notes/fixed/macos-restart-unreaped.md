gpui_platform_macos: Restart the app with `App::restart` when the program that started it has not
waited for it yet, for example because it reads the output of the app to the end first. The app
quit and did not come back.
