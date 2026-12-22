gpui_renderer_d3d11: Use 16-bit depth buffers (`DXGI_FORMAT_D16_UNORM`) when
scene quad ordering depths remain distinct after unorm16 quantization, halving
depth attachment memory in typical scenes.
