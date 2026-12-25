gpui_renderer_metal: Reduce CPU time when drawing vector paths by writing their tiles, curves and paints directly into the instance upload buffer instead of copying them through temporary vectors.
