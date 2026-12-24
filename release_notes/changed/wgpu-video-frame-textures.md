gpui_renderer_wgpu: Draw videos with less work per frame. An image larger than
512 pixels takes over the texture of an image of the same size that was just
released, instead of a new one.
