gpui: Lay out the contents of a `container_query` inside its border and
padding. Padding had no effect, and the border was painted over the contents.
The size passed to the callback no longer includes the border and padding.
