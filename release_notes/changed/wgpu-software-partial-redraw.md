gpui_renderer_wgpu: Without a GPU, redraw only the parts of a window that changed
since its last frame. Drawing on the processor with llvmpipe takes most of the time
of such a frame.
