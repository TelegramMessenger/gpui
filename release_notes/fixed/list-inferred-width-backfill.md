gpui: Include backfilled, top-padding, and leading-overdraw items when computing
the inferred width of a `list` with `ListSizingBehavior::Infer`. Bottom-aligned,
tail-following, and end-scrolled lists no longer collapse to zero width, and
scrolled lists no longer clip wider rows above the scroll anchor.
