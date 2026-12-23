gpui_renderer_wgpu: Emit `LineLayout` directly from cosmic-text `ShapeLine` spans in `CosmicTextSystem::layout_line`, skipping `layout_to_buffer` and intermediate `LayoutGlyph` allocations.
