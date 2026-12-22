gpui: Static images that leave the window for more than one frame are
removed from the sprite atlas, so a media-grid fling no longer keeps every
tile that still fits in the inactive byte budget.
