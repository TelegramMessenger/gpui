gpui_renderer_wgpu: Pool mapped staging buffers across frames for instance,
global uniform, and backdrop-effect uploads; reuse whole-buffer instance bind
groups and shared pipeline layouts with render-pass state deduplication; and
reduce per-step allocations and pipeline switches in backdrop effects.
