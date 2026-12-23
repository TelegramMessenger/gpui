gpui_renderer_wgpu: Create the GPU device on Vulkan drivers that allow fewer than
four color attachments, storage buffers or storage textures, such as the software
renderer of Mesa 21.2. Windows failed to open there.
