gpui: Fit text with an ellipsis to its width when a highlight starts or ends
inside an Arabic word. Such text could be wider than its element, be cut too
early, or lose its last words after `text_ellipsis_start` with `line_clamp`.
