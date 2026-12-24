gpui: Emit borderless small (< 65.5 px) and translucent rounded quads as a single
primitive instead of splitting them into five quads, skip style chrome work for
unstyled wrapper divs in `Style::paint`, and skip `element_offset` snapping when
the offset stack is empty.
