gpui: Stop calling `on_hover` listeners with `true` after a touch tap. The element stayed hovered with no finger on the screen, so a tooltip or popover opened from `on_hover` stayed open.
