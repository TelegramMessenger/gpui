gpui_platform_windows: Bring back a window with its dialog in `Window::activate_window` and
`App::activate` while a file dialog, a prompt or a modal window is open on it.
`Window::activate_window` did nothing. If the window was minimized or the dialog was a native one,
`App::activate` did nothing either, or it activated another window. While the app is in the
background, `App::activate` still prefers a window of the app in front of the blocked one, such as
a floating one, but not a popup.
