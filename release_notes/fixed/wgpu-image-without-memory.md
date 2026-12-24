gpui_renderer_wgpu: Keep drawing the rest of a window when the GPU has no memory left for an
image or for more glyphs. Before, every frame that used them failed.
