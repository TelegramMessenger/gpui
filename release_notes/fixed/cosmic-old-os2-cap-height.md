gpui_renderer_wgpu: The cosmic-text backend now reports the cap height and
x-height of fonts whose OS/2 table predates version 2, such as DejaVu Sans
Mono, by measuring "H" and "x". They were 0.
