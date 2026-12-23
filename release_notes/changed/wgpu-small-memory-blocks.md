gpui_renderer_wgpu: Give GPU memory back after a window has shown many
pictures. Two small textures could keep 80 MB of it reserved.
