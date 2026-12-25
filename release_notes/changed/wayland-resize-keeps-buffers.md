gpui_platform_linux: Resize Wayland windows more smoothly on a GPU. While the
user drags an edge, a window keeps its buffers and shows the part of them that
it needs, instead of making new ones for every size. It gets buffers of the
exact size when the resize ends or pauses.
