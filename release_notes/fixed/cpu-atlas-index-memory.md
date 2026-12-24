gpui_renderer_cpu: Without a GPU, also release the memory for the list of
images and glyphs some time after a window with thousands of them empties.
