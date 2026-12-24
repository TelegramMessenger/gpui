gpui_renderer_wgpu: Fall back to `VULKAN | GL` adapter selection when a
Vulkan-only probe chooses a `DeviceType::Other` adapter, so an integrated
GLES GPU is not skipped.
