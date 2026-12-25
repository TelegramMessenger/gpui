gpui_renderer_wgpu: Text no longer crashes the app in fonts with a bitmap of no width for the space,
such as Anonymous Pro at 10 to 13 pixels. A letter that has no bitmap at a size with bitmaps gets its
outline instead of the bitmap of the next letter.
