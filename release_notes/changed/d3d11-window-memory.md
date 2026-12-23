gpui_renderer_d3d11: Use less memory for windows. The depth buffer takes 16 bits per
pixel unless a frame has more than 32,767 quads, and windows drawn without a GPU keep
two swap chain buffers instead of three.
