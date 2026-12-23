gpui_renderer_wgpu: `WgpuRenderer::replace_surface` falls back to `Fifo` when the
new surface doesn't support the preferred present mode. The surface was left
unconfigured, and the next frame panicked.
