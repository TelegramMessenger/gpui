gpui: Skip text, shadows, paths, images and SVGs with zero opacity before they
are rasterized, uploaded and drawn. An animated SVG with zero opacity no longer
keeps the window presenting.
