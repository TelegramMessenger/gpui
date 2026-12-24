gpui: Without a GPU, redraw only the images that changed when more than 32
animated ones are visible at once. This used to redraw the whole window.
