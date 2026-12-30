gpui: Speed up image, SVG, quad, and glyph drawing by caching SVG tiles in `WindowImageAtlasCache`, storing root painted image keys in a flat vector, and inserting common scene primitives directly.
