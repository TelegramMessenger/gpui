gpui: Scene draw-order sorting, occlusion culling, and sprite batching now do
less work per frame and avoid temporary sort allocations for paths, custom
passes, and surfaces.
