gpui: A key now reaches all its actions and all key and modifier listeners when one of them changes
the view and then calls `Window::dispatch_keystroke`. The rest were skipped, or gpui panicked.
