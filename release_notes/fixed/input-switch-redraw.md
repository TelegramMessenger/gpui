gpui: Stop drawing a frame when the user goes from the mouse to the keyboard or back
and nothing on screen shows hover or keyboard focus. The first key press after a mouse
move waited for that frame.
