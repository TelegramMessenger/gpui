gpui: Large arcs from `PathBuilder::arc_to` and `relative_arc_to` stay on their
circle or ellipse. They bulged by 0.3% of the radius between every eighth of a turn,
more than a device pixel for a radius of 200 on a Retina display, so a ring around an
image or a rounded box didn't follow its edge.
