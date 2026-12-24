gpui_renderer_wgpu: Clamp non-positive surface dimensions to 1 pixel before
converting to `u32` so negative dimensions cannot wrap to `u32::MAX` and
allocate a maximum-size swapchain.
