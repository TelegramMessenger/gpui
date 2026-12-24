gpui_renderer_wgpu: Use less memory for backdrop effects that change their size
or close. A frame that draws the whole window releases the textures that no
effect in it used. A window that went idle after that kept them.
