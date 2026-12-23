gpui: Fill the whole `list` when rows shrink before
`ListState::scroll_to_reveal_item`. The bottom of the list could stay blank until
the next redraw.
