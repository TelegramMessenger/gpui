gpui_renderer_wgpu: On Linux, a small change next to overlapping backdrop effects redraws the pixels of those effects, not the rectangle around all of them, which could be the whole window.
