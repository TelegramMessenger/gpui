gpui: End a multi-key binding that waits without a timeout, such as
`ctrl-k ctrl-s` after `ctrl-k`, when the window stops being active. A key typed
after coming back could still complete it.
