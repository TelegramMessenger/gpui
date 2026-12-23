gpui_renderer_d3d11: Recognize software rendering on Windows machines without a
GPU, such as virtual machines. Their windows now redraw only what changed, fill
solid backgrounds faster and keep two swap chain buffers instead of three, and
`Window::gpu_specs` reports `is_software_emulated`.
