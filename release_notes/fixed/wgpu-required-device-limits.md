gpui_renderer_wgpu: Fixed device creation on adapters with lower limits for
dynamic storage buffers per pipeline layout or color attachment bytes per sample.
GPUI now caps both requests at the adapter's limits.
