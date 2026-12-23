gpui: Pressing or releasing a mouse button on an element that has a click or
drag listener or an active style redraws only the view that contains it, and
reuses the other cached views. Click listeners that change what another cached
view shows must call `cx.notify()` for it, or `cx.refresh_windows()` after a
change that all views read, such as a theme.
