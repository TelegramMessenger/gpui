gpui: Measure the rows of a `list` again when the window's scale factor or rem
size changes, so that `ListState::scroll_to_reveal_item` and the scroll range
are right.
