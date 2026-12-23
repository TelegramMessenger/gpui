gpui: Margins of `list` and `uniform_list` rows and of tooltips now take up
space. Rows with a margin no longer touch each other or run past the end of the
list, and a tooltip with a margin stays inside the window. The size that
`AnyElement::layout_as_root` returns includes the margins, so a custom element
that adds them itself has to stop doing that.
