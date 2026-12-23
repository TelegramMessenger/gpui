gpui: Keep `Window::capture_pointer` active when the element is drawn again
during the drag. A slider or scrollbar that changed while it was dragged stopped
following the pointer outside its bounds.
