gpui_platform_linux: Cancel unfinished X11 preedit before notifying
window deactivation observers, so a save triggered by deactivation sees only
committed text.
