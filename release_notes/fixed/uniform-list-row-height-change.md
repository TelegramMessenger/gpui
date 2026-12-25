gpui: Keep the rows of a `uniform_list` in view when their height changes, for
example with the text size or in a window that moves to a display with another
scale factor. A list that is flipped vertically keeps the rows at its bottom edge.
