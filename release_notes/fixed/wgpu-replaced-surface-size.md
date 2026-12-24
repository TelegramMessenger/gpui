gpui_renderer_wgpu: Limit the size passed to `WgpuRenderer::replace_surface` to what the GPU supports.
The next frame panicked if the size was negative or larger than a texture.
