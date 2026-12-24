gpui: Stop drawing a frame for every step of a drag that brings files from another
application over a window. Only `drag_over` styles still follow the pointer, as the
platform draws the files.
