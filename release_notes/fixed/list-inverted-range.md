gpui: Guard `ListState::remeasure_items` and `ListState::splice` against
empty or inverted ranges instead of panicking while seeking the item tree.
