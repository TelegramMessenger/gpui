gpui: Return `false` from `Bounds::intersects` when either bounds is empty
(non-positive width or height), instead of reporting an intersection when an
empty or negatively sized bounds lies inside a non-empty one.
