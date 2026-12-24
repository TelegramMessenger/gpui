gpui_renderer_cpu, gpui_platform_linux: Skip occluded clears and layers behind opaque sharp quads in `CpuRenderer::draw_region`, and copy only unpainted pending rows in `WaylandCpuSurface::draw`.
