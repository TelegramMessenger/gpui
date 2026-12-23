gpui_renderer_wgpu: Parse each built-in shader once per device. A window that
draws its first shadow, underline or image in a later frame no longer parses
the shaders again, and its pipelines no longer keep separate copies of them.
