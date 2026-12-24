# gpui_renderer_cpu

This renderer draws [GPUI](https://gpui.rs) scenes on the processor, into memory
that a platform backend shows in a window. It needs no graphics driver. On a
machine without a GPU it is much cheaper than running the shaders of
[gpui_renderer_wgpu](https://crates.io/crates/gpui_renderer_wgpu) through a
software implementation of Vulkan, and draws the same pixels up to rounding.

It draws every primitive of a scene that isn't a program for a GPU. Custom
passes and backdrop effects are shaders, so it leaves them out and logs that
once. What else is in the scene is drawn as if they weren't there. Surfaces and
native views only exist on macOS and are left out as well.

Applications normally use [gpui_platform](https://crates.io/crates/gpui_platform)
to select a backend rather than constructing the renderer directly.
The `headless-renderer` feature supports drawing scenes into images.

[API reference](https://docs.rs/gpui_renderer_cpu)
