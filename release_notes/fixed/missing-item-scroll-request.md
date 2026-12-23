gpui: Scrolling away cancels a `ScrollHandle::scroll_to_item` request for an item
that does not exist yet, so the view no longer jumps when the item is added.
