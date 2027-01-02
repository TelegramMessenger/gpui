gpui_renderer_wgpu: Free the GPU memory of dropped images, glyph textures and
outdated depth textures right away on WebGPU. Apps that draw a new image each
frame could hold several gigabytes until the browser collected garbage, and
resizing the window could also build up memory.
