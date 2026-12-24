gpui_platform_linux: On machines without a GPU, draw X11 windows on the
processor instead of running shaders through llvmpipe. They need no graphics
driver and less memory, but don't show what `Window::paint_backdrop_effect`
paints. Set `GPUI_RENDERER` to `cpu` or `wgpu` to
[choose the renderer](https://gpui.rs/docs/platforms/linux/#without-a-gpu).
