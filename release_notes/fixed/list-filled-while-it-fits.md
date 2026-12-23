gpui: Show a top-aligned `list` from its start when `ListState::splice` adds rows to a
list that was empty or fit its viewport. It showed its end instead, or cut off the new
rows.
