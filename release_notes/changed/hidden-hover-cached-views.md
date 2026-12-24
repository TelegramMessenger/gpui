gpui: Switching between the keyboard and the mouse redraws only the views with
hover or `focus_visible` styles that change, and reuses the other cached views.
