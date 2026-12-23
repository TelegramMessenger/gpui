gpui: Scale the stripes of `pattern_slash` and the squares of `checkerboard`
with the display. They kept their size in device pixels, so they were half as
big at 200% and stripes broke between stacked rows at 125% and 150%.
