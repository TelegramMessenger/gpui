gpui: `ListState::remeasure` keeps a pending `ListState::scroll_to_reveal_item`, so
the row no longer jumps to the top of the list.
