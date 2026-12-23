gpui: Keep a multi-key binding such as `ctrl-k ctrl-s` waiting when a modifier
key is tapped between its keys. The tap ended it, so the next key ran on its own.
