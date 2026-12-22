gpui_renderer_wgpu: Draw COLRv1 color glyphs, such as the emoji of Fedora, in color on Linux
and the web. They were empty, and uploading those with a plain outline failed with a wgpu
validation error. Fonts with `CFF` outlines draw them as text, in the text color.
