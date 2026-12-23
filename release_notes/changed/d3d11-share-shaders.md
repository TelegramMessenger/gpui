gpui_renderer_d3d11: Create the shaders once per device instead of once per window, so
further windows open faster and take less memory, most of all without a GPU.
