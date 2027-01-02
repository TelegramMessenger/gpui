gpui: An element with several `on_drop` listeners for the same type runs all of
them instead of panicking on drop. When `can_drop` rejects a drop, the drag
preview disappears right away instead of staying until the next redraw.
