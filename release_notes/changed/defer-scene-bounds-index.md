gpui: Drawing a grid of quads takes less CPU work. GPUI can assign the quads
the same draw order without building a spatial index for the scene.
