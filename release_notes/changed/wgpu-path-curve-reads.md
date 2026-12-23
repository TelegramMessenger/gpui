gpui_renderer_wgpu: Speed up drawing paths without a GPU. A software adapter of Vulkan with
subgroup operations now reads each curve once for all pixels it shades together.
