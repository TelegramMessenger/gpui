gpui: A key that waited for a longer binding no longer cancels the default action of the key
after it. If a listener called `Window::prevent_default` for the waiting key, a focused button
ignored the next press of Enter or Space.
