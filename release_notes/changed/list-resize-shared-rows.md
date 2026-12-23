gpui: Changing the width of a `list` replaces only the rows that were drawn since the last change, so resizing a window with a long list takes less time and allocates less memory per frame.
