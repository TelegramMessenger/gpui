gpui_renderer_wgpu: Draw again after the GPU ran out of memory for the depth
texture, the instance data or a backdrop effect. The failed allocation was
kept for later frames, so the window stayed blank even once memory was free.
