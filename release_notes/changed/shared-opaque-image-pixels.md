gpui, gpui_renderer_metal: Draw opaque images of at least 1 MiB from their decoded pixels
on Apple GPUs, instead of from a copy in a texture. This works if the width is a multiple
of the row alignment that the GPU asks for, which is 4 pixels on an M1.
