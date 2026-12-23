gpui_renderer_wgpu: Avoid an out-of-bounds panic in `CosmicTextSystem::layout_line`
when `font_runs` is empty before any font has been resolved.
