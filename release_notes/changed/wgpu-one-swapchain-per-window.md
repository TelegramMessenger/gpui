gpui_renderer_wgpu: Show new windows on Wayland sooner by creating their swapchain with the first frame. Opaque windows created one before that and threw it away unused.
