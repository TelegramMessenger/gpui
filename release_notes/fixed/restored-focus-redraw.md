gpui: Redraw the window when an `on_focus_lost` listener moves focus from an
element that is no longer rendered. The newly focused element now receives typed
text, shows its focus style and runs its `on_focus` listeners without waiting for
an unrelated redraw.
