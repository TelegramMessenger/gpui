// Entry points for software adapters of Vulkan with subgroup operations. Concatenated after
// `shaders_storage.wgsl`.

// A software adapter shades several pixels of one triangle at a time. It reads memory for each
// of them on its own unless it can tell that they share the address, which it can't for a flat
// input. Taking the range from the first pixel keeps its value and lets the adapter read each
// curve once for all of them.
@fragment
fn fs_path_tile_shared(input: PathTileVarying) -> @location(0) vec4<f32> {
    return path_tile_color(input, subgroupBroadcastFirst(input.curve_range));
}
