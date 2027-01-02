gpui: Return an error when a sprite atlas gets fewer bytes than a tile needs.
With wgpu, the next frame panicked. With Direct3D 11, the tile was cached and
drawn without its pixels.
