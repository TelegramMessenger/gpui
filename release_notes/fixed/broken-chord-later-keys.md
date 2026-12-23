gpui: Match every key of a broken-off multi-keystroke binding against the newly
focused element when an earlier key of it moved focus, and stop losing the key
that breaks it off.
