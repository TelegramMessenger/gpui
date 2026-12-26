gpui_renderer_wgpu: On Linux, a window that redraws only what changed keeps its depth buffer and zeroes only the redrawn part, instead of clearing all of it for every pass.
