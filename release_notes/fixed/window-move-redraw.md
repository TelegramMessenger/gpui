gpui: Stop drawing the window again on every step while the user moves it across the
screen, unless a view reads `Window::bounds` while it is drawn.
