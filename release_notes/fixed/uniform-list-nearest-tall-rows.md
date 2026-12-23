gpui: Keep `ScrollStrategy::Nearest` from jumping between the edges of a tall
`uniform_list` row or scrolling it out of view when the requested offset
no longer fits in the viewport.
