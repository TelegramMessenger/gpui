gpui_renderer_cpu: Without a GPU, draw monochrome glyphs faster by blending each
row inside one call and computing transformed glyph bounds once per sprite.
