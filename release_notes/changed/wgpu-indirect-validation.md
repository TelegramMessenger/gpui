gpui_renderer_wgpu: Create Vulkan devices without wgpu's checks of indirect
draws and dispatches, which GPUI does not make. A process with a window uses
0.25 to 0.4 MB less memory.
