gpui: When an `on_focus_lost` listener moves focus to another control after
`Window::blur`, the new control now shows its focus style and receives focus
events without waiting for an unrelated redraw.
