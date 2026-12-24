gpui_renderer_wgpu, gpui_renderer_cpu: A picture with premultiplied texels adds the light that lies above its alpha, such as a
glow, instead of holding every colour to its alpha, and the software renderer draws it the same way.
