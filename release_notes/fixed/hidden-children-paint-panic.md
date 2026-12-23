gpui: Fix a panic when `group_hover`, `in_focus` or `group_drag_over` shows a
`hidden` element whose style first applies while painting, such as the buttons
of a row that appears under a still pointer.
