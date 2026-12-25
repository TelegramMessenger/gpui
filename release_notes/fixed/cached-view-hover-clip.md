gpui: Show the edges of a cached view again when the pointer leaves a parent that
hides its overflow and has a border only while hovered. If the view was first drawn or
changed while the pointer was over the parent, they stayed cut off by the width of that
border until something in the view changed.
