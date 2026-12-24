gpui: Clamp corner radii returned by `Corners::clamp_radii_for_quad_size` from
below at zero into `[0, max(0, min(width, height) / 2)]`, yielding zero for
negative radii and for quads with non-positive sides without modifying the quad
size.
