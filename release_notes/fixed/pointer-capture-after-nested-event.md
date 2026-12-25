gpui: Keep a captured pointer tied to its mouse button when a mouse-down
listener dispatches another mouse event before it calls `capture_pointer`.
