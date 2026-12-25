gpui: Give plain `div` elements a direct layout, prepaint, and paint path that
reads `base_style` without resolving or cloning a separate `Style`, move cold
interaction and accessibility fields out of `Interactivity`, and skip root
mouse/hover listener registration and quad building for clipped-out elements.
