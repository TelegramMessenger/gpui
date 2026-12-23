gpui_renderer_wgpu: Clamp variable fallback font weights to each face's `wght` axis in `CosmicTextSystem` so out-of-range weights reuse the boundary `FontId` and report the clamped weight.
