gpui: The size and text color set by `hover` and `group_hover` follow the pointer
while a trackpad gesture still scrolls the pane where it started. They went back to
the place where the gesture had started, flickered, and could stay wrong until the
next mouse move.
