gpui_renderer_wgpu: Without a GPU, clear the depth buffer once per frame instead of in every render pass, which makes partial redraws and backdrop effects cheaper.
