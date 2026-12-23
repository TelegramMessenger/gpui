gpui: Stop animations, springs and animated images from redrawing the window
inside a `.hidden()` element, or in the first row of a `uniform_list` that is
scrolled away.
