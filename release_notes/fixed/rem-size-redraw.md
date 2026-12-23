gpui: Redraw the window when `Window::set_rem_size` changes the rem size outside
a draw, instead of keeping the old sizes until something else redraws it.
