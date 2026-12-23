gpui: Keep a key or click handled, or not handled, as its own listeners decided when one of them sends
another event with `Window::dispatch_keystroke` or `Window::dispatch_event`.
