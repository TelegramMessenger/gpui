gpui_renderer_wgpu: On Linux machines without a GPU, windows that are drawn on
the processor open without loading a software Vulkan driver first, which saves
the memory of the driver. Nothing changes when the environment chooses drivers,
for example with `VK_DRIVER_FILES`. An NVIDIA card now counts as a GPU before
its driver has created its device files.
