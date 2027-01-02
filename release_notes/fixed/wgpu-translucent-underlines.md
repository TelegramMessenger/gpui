gpui_renderer_wgpu: Translucent underlines and strikethroughs are as opaque as
their color says, as on macOS and Windows. Their alpha was applied twice, so a
50% underline was drawn at 25%.
