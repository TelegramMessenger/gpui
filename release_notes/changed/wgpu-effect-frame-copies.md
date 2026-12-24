gpui_renderer_wgpu: Copy less of the frame for backdrop effects. An effect
that reads the frame only in offscreen steps no longer reads a copy of it when
another effect in the window needs one.
