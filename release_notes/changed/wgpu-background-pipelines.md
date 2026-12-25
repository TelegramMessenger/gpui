gpui_renderer_wgpu: With a GPU and any backend but OpenGL, compile the other
built-in pipelines on another thread once a window of the device has shown its
first frame, for the formats of that window. A later frame with its first shadow,
path or image waits less or not at all for the shader compiler. A frame that
needs pipelines for another surface format, depth format or transparency still
compiles them itself.
