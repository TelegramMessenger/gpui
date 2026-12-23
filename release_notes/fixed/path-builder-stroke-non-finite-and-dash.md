gpui: Return an error from `PathBuilder::build` when a stroked path contains
non-finite coordinates, and return an empty path instead of stroking undashed
when applying a valid `dash_array` yields no dashed geometry.
