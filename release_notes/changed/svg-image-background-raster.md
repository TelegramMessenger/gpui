gpui: Resizing a large SVG drawn by `img()` no longer rasterizes it on the UI
thread for every size it passes through. GPUI stretches the closest raster it
has until the one for the new size is ready.
