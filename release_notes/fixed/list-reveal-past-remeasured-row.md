gpui: Bring the row into view when `ListState::scroll_to_reveal_item` scrolls past a row
that grew since it was last laid out. The revealed row could stay below the viewport.
