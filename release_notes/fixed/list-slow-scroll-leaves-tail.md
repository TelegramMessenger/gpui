gpui: Let slow scrolling leave the end of a `list` with `FollowMode::Tail`. The list
returned to its end after every step of up to one pixel, so a slow trackpad gesture did
nothing.
