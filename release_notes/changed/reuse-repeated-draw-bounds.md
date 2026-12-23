gpui: Reuse the draw-order index entry for consecutive primitives with the same
bounds, reducing index allocations when their draw orders differ.
