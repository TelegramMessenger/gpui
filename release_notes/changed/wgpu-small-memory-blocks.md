gpui_renderer_wgpu: Give GPU memory back after a window has shown many
pictures. One small texture could keep a block of up to 64 MiB reserved.
