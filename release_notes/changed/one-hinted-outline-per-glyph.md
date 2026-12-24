gpui_renderer_wgpu: Draw letters that aren't in the atlas yet faster on Linux and the
web. The outline of a glyph is hinted once and serves all of its subpixel positions. A
frame with a new text size takes a quarter to a third less time.
