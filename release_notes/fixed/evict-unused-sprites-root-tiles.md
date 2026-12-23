gpui: Keep glyphs and SVG icons streamed directly into the scene when evicting
unused sprite atlas entries. Previously only sprites stored in frame records
(cached views) were considered live, so uncached root and nested sprites could
be evicted while the current frame's scene still referenced their tiles.
