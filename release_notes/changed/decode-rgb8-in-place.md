gpui: Decode RGB8 still images that need no rotation or reflection in a
single pixel buffer, saving three bytes per pixel during conversion to BGRA.
