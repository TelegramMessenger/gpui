gpui_renderer_wgpu: Don't shape carriage returns and other paragraph separators.
On Linux, this speeds up showing text with CRLF line endings.
