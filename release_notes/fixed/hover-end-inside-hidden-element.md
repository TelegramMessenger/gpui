gpui: Call `on_hover` listeners with `false` when an element around the hovered one turns
invisible, for example a toolbar that only `group_hover` shows. The element inside stayed hovered
even after the pointer had left it.
