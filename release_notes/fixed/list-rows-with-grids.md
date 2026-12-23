gpui: Rows of `list` and `uniform_list` that are grids of clipped or truncated
cells no longer collapse to a height of zero, which could leave the whole list
empty. Rows with a wrapping column, and tooltips, get their full height too.
