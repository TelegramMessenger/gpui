gpui: Pass the visible item indices to `UniformListDecoration::compute` on
vertically flipped lists. If your decoration reversed the range to get item
indices, use the supplied range directly.
