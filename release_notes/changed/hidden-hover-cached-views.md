gpui: Switching between the keyboard and the mouse, or moving the pointer out
of the window and back, redraws only the views with hover or `focus_visible`
styles that change, and reuses the other cached views.
