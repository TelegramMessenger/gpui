gpui: Text cut with an ellipsis no longer wraps onto a second row when kerning
makes the cut text slightly wider than its element. The element was twice as tall at
such widths, so everything below it jumped while a window was resized.
