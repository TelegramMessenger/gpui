@group(1) @binding(0) var t_instances: texture_2d<u32>;

// Each texel of `t_instances` packs four 32-bit words of instance data.
// Keep every fixed-layout decoder explicit and step coordinates without extra
// divisions so WebGL2 and OpenGL ES shader compilers avoid cursor branches,
// dynamic vector indexing, and per-texel integer division/modulo.
fn instance_texel_coord(texel_index: u32, width: u32) -> vec2<i32> {
    let mask = width - 1u;
    if ((width & mask) == 0u) {
        // Every exact power-of-two u32 is exact in f32, so its biased exponent
        // gives log2(width) without `countTrailingZeros` (`findLSB` is ES 3.10).
        let shift = (bitcast<u32>(f32(width)) >> 23u) - 127u;
        return vec2<i32>(i32(texel_index & mask), i32(texel_index >> shift));
    }
    let row = texel_index / width;
    let column = texel_index - row * width;
    return vec2<i32>(i32(column), i32(row));
}

fn next_texel_coord(coord: vec2<i32>, width: i32) -> vec2<i32> {
    let next_x = coord.x + 1;
    let wrap = next_x == width;
    return vec2<i32>(select(next_x, 0, wrap), coord.y + select(0, 1, wrap));
}

fn load_quad(instance_id: u32) -> Quad {
    let first_texel_index = instance_id * 10u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord0 = instance_texel_coord(first_texel_index, width);
    let coord1 = next_texel_coord(coord0, width_i32);
    let coord2 = next_texel_coord(coord1, width_i32);
    let coord3 = next_texel_coord(coord2, width_i32);
    let coord4 = next_texel_coord(coord3, width_i32);
    let coord5 = next_texel_coord(coord4, width_i32);
    let coord6 = next_texel_coord(coord5, width_i32);
    let coord7 = next_texel_coord(coord6, width_i32);
    let coord8 = next_texel_coord(coord7, width_i32);
    let coord9 = next_texel_coord(coord8, width_i32);

    let texel0 = textureLoad(t_instances, coord0, 0);
    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);
    let texel3 = textureLoad(t_instances, coord3, 0);
    let texel7 = textureLoad(t_instances, coord7, 0);
    let texel8 = textureLoad(t_instances, coord8, 0);
    let texel9 = textureLoad(t_instances, coord9, 0);

    var texel4 = vec4<u32>(0u);
    var texel5 = vec4<u32>(0u);
    var texel6 = vec4<u32>(0u);
    if (texel2.z != 0u) {
        texel4 = textureLoad(t_instances, coord4, 0);
        texel5 = textureLoad(t_instances, coord5, 0);
        texel6 = textureLoad(t_instances, coord6, 0);
    }

    let values0 = bitcast<vec4<f32>>(texel0);
    let values1 = bitcast<vec4<f32>>(texel1);
    let values2 = bitcast<vec4<f32>>(texel2);
    let values3 = bitcast<vec4<f32>>(texel3);
    let values4 = bitcast<vec4<f32>>(texel4);
    let values5 = bitcast<vec4<f32>>(texel5);
    let values6 = bitcast<vec4<f32>>(texel6);
    let values7 = bitcast<vec4<f32>>(texel7);
    let values8 = bitcast<vec4<f32>>(texel8);
    let values9 = bitcast<vec4<f32>>(texel9);

    return Quad(
        texel0.x,
        texel0.y,
        Bounds(values0.zw, values1.xy),
        Bounds(values1.zw, values2.xy),
        Background(
            texel2.z,
            texel2.w,
            Hsla(values3.x, values3.y, values3.z, values3.w),
            values4.x,
            array<LinearColorStop, 2>(
                LinearColorStop(
                    Hsla(values4.y, values4.z, values4.w, values5.x),
                    values5.y,
                ),
                LinearColorStop(
                    Hsla(values5.z, values5.w, values6.x, values6.y),
                    values6.z,
                ),
            ),
            texel6.w,
        ),
        Hsla(values7.x, values7.y, values7.z, values7.w),
        Corners(values8.x, values8.y, values8.z, values8.w),
        Edges(values9.x, values9.y, values9.z, values9.w),
    );
}

fn load_shadow(instance_id: u32) -> Shadow {
    let first_texel_index = instance_id * 7u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord0 = instance_texel_coord(first_texel_index, width);
    let coord1 = next_texel_coord(coord0, width_i32);
    let coord2 = next_texel_coord(coord1, width_i32);
    let coord3 = next_texel_coord(coord2, width_i32);
    let coord4 = next_texel_coord(coord3, width_i32);
    let coord5 = next_texel_coord(coord4, width_i32);
    let coord6 = next_texel_coord(coord5, width_i32);

    let texel0 = textureLoad(t_instances, coord0, 0);
    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);
    let texel3 = textureLoad(t_instances, coord3, 0);
    let texel4 = textureLoad(t_instances, coord4, 0);
    let texel5 = textureLoad(t_instances, coord5, 0);
    let texel6 = textureLoad(t_instances, coord6, 0);

    let values0 = bitcast<vec4<f32>>(texel0);
    let values1 = bitcast<vec4<f32>>(texel1);
    let values2 = bitcast<vec4<f32>>(texel2);
    let values3 = bitcast<vec4<f32>>(texel3);
    let values4 = bitcast<vec4<f32>>(texel4);
    let values5 = bitcast<vec4<f32>>(texel5);
    let values6 = bitcast<vec4<f32>>(texel6);

    return Shadow(
        texel0.x,
        values0.y,
        Bounds(values0.zw, values1.xy),
        Corners(values1.z, values1.w, values2.x, values2.y),
        Bounds(values2.zw, values3.xy),
        Hsla(values3.z, values3.w, values4.x, values4.y),
        Bounds(values4.zw, values5.xy),
        Corners(values5.z, values5.w, values6.x, values6.y),
        texel6.z,
        texel6.w,
    );
}

fn load_path_tile(instance_id: u32) -> PathTile {
    let first_texel_index = (instance_id * 7u) >> 1u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord0 = instance_texel_coord(first_texel_index, width);
    let coord1 = next_texel_coord(coord0, width_i32);
    let coord2 = next_texel_coord(coord1, width_i32);
    let coord3 = next_texel_coord(coord2, width_i32);

    let texel0 = textureLoad(t_instances, coord0, 0);
    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);
    let texel3 = textureLoad(t_instances, coord3, 0);

    let odd = (instance_id & 1u) != 0u;
    let words0 = select(texel0, vec4<u32>(texel0.zw, texel1.xy), odd);
    let words1 = select(texel1, vec4<u32>(texel1.zw, texel2.xy), odd);
    let words2 = select(texel2, vec4<u32>(texel2.zw, texel3.xy), odd);
    let words3 = select(texel3.xy, texel3.zw, odd);

    let values1 = bitcast<vec4<f32>>(words1);
    let values2 = bitcast<vec4<f32>>(words2);
    let values3 = bitcast<vec2<f32>>(words3);

    return PathTile(
        words0.x,
        words0.y,
        words0.z,
        bitcast<i32>(words0.w),
        values1.xy,
        values1.zw,
        values2.xy,
        values2.zw,
        values3,
    );
}

// Tiles index this frame's paint and curve arrays, which start at the bases in `globals`.
fn load_path_curve(index: u32) -> PathCurve {
    let curve_index = globals.path_curve_base + index;
    let first_texel_index = (curve_index * 5u) >> 1u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord0 = instance_texel_coord(first_texel_index, width);
    let coord1 = next_texel_coord(coord0, width_i32);
    let coord2 = next_texel_coord(coord1, width_i32);

    let texel0 = textureLoad(t_instances, coord0, 0);
    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);

    let odd = (curve_index & 1u) != 0u;
    let words0 = select(texel0, vec4<u32>(texel0.zw, texel1.xy), odd);
    let words1 = select(texel1, vec4<u32>(texel1.zw, texel2.xy), odd);
    let words2 = select(texel2.xy, texel2.zw, odd);

    let values0 = bitcast<vec4<f32>>(words0);
    let values1 = bitcast<vec4<f32>>(words1);

    return PathCurve(
        values0.xy,
        values0.zw,
        values1.xy,
        values1.zw,
        bitcast<f32>(words2.x),
        words2.y,
    );
}

fn load_path_paint(index: u32) -> PathPaint {
    let first_texel_index = (globals.path_paint_base + index) * 7u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord0 = instance_texel_coord(first_texel_index, width);
    let coord1 = next_texel_coord(coord0, width_i32);
    let coord2 = next_texel_coord(coord1, width_i32);
    let coord3 = next_texel_coord(coord2, width_i32);
    let coord4 = next_texel_coord(coord3, width_i32);
    let coord5 = next_texel_coord(coord4, width_i32);
    let coord6 = next_texel_coord(coord5, width_i32);

    let texel0 = textureLoad(t_instances, coord0, 0);
    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);
    let texel3 = textureLoad(t_instances, coord3, 0);
    let texel6 = textureLoad(t_instances, coord6, 0);

    var texel4 = vec4<u32>(0u);
    var texel5 = vec4<u32>(0u);
    if (texel2.x != 0u) {
        texel4 = textureLoad(t_instances, coord4, 0);
        texel5 = textureLoad(t_instances, coord5, 0);
    }

    let values0 = bitcast<vec4<f32>>(texel0);
    let values1 = bitcast<vec4<f32>>(texel1);
    let values2 = bitcast<vec4<f32>>(texel2);
    let values3 = bitcast<vec4<f32>>(texel3);
    let values4 = bitcast<vec4<f32>>(texel4);
    let values5 = bitcast<vec4<f32>>(texel5);
    let values6 = bitcast<vec4<f32>>(texel6);

    return PathPaint(
        Bounds(values0.xy, values0.zw),
        Bounds(values1.xy, values1.zw),
        Background(
            texel2.x,
            texel2.y,
            Hsla(values2.z, values2.w, values3.x, values3.y),
            values3.z,
            array<LinearColorStop, 2>(
                LinearColorStop(
                    Hsla(values3.w, values4.x, values4.y, values4.z),
                    values4.w,
                ),
                LinearColorStop(
                    Hsla(values5.x, values5.y, values5.z, values5.w),
                    values6.x,
                ),
            ),
            texel6.y,
        ),
        texel6.z,
        texel6.w,
    );
}

fn load_underline(instance_id: u32) -> Underline {
    let first_texel_index = instance_id * 4u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord0 = instance_texel_coord(first_texel_index, width);
    let coord1 = next_texel_coord(coord0, width_i32);
    let coord2 = next_texel_coord(coord1, width_i32);
    let coord3 = next_texel_coord(coord2, width_i32);

    let texel0 = textureLoad(t_instances, coord0, 0);
    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);
    let texel3 = textureLoad(t_instances, coord3, 0);

    let values0 = bitcast<vec4<f32>>(texel0);
    let values1 = bitcast<vec4<f32>>(texel1);
    let values2 = bitcast<vec4<f32>>(texel2);
    let values3 = bitcast<vec4<f32>>(texel3);

    return Underline(
        texel0.x,
        values0.y,
        Bounds(values0.zw, values1.xy),
        Bounds(values1.zw, values2.xy),
        Hsla(values2.z, values2.w, values3.x, values3.y),
        values3.z,
        texel3.w,
    );
}

fn load_mono_sprite(instance_id: u32) -> MonochromeSprite {
    // Texel 0 holds `order`, `pad`, and `tile.texture_id`, none of which
    // `vs_mono_sprite` reads; start at texel 1 to avoid an unused texture fetch.
    let first_texel_index = instance_id * 7u + 1u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord1 = instance_texel_coord(first_texel_index, width);
    let coord2 = next_texel_coord(coord1, width_i32);
    let coord3 = next_texel_coord(coord2, width_i32);
    let coord4 = next_texel_coord(coord3, width_i32);
    let coord5 = next_texel_coord(coord4, width_i32);
    let coord6 = next_texel_coord(coord5, width_i32);

    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);
    let texel3 = textureLoad(t_instances, coord3, 0);
    let texel4 = textureLoad(t_instances, coord4, 0);
    let texel5 = textureLoad(t_instances, coord5, 0);
    let texel6 = textureLoad(t_instances, coord6, 0);

    let values2 = bitcast<vec4<f32>>(texel2);
    let values3 = bitcast<vec4<f32>>(texel3);
    let values4 = bitcast<vec4<f32>>(texel4);
    let values5 = bitcast<vec4<f32>>(texel5);
    let values6 = bitcast<vec4<f32>>(texel6);

    return MonochromeSprite(
        0u,
        0u,
        AtlasTile(
            AtlasTextureId(0u, 0u),
            texel1.x,
            texel1.y,
            AtlasBounds(
                bitcast<vec2<i32>>(texel1.zw),
                bitcast<vec2<i32>>(texel2.xy),
            ),
        ),
        Bounds(values2.zw, values3.xy),
        Bounds(values3.zw, values4.xy),
        Hsla(values4.z, values4.w, values5.x, values5.y),
        TransformationMatrix(
            mat2x2<f32>(values5.zw, values6.xy),
            values6.zw,
        ),
    );
}

fn load_poly_sprite(instance_id: u32) -> PolychromeSprite {
    let first_texel_index = instance_id * 6u;
    let width = textureDimensions(t_instances).x;
    let width_i32 = i32(width);
    let coord0 = instance_texel_coord(first_texel_index, width);
    let coord1 = next_texel_coord(coord0, width_i32);
    let coord2 = next_texel_coord(coord1, width_i32);
    let coord3 = next_texel_coord(coord2, width_i32);
    let coord4 = next_texel_coord(coord3, width_i32);
    let coord5 = next_texel_coord(coord4, width_i32);

    let texel0 = textureLoad(t_instances, coord0, 0);
    let texel1 = textureLoad(t_instances, coord1, 0);
    let texel2 = textureLoad(t_instances, coord2, 0);
    let texel3 = textureLoad(t_instances, coord3, 0);
    let texel4 = textureLoad(t_instances, coord4, 0);
    let texel5 = textureLoad(t_instances, coord5, 0);

    let values2 = bitcast<vec4<f32>>(texel2);
    let values3 = bitcast<vec4<f32>>(texel3);
    let values4 = bitcast<vec4<f32>>(texel4);
    let values5 = bitcast<vec4<f32>>(texel5);

    return PolychromeSprite(
        texel0.x,
        texel0.y,
        AtlasTile(
            AtlasTextureId(texel0.z, texel0.w),
            texel1.x,
            texel1.y,
            AtlasBounds(
                bitcast<vec2<i32>>(texel1.zw),
                bitcast<vec2<i32>>(texel2.xy),
            ),
        ),
        texel2.z,
        values2.w,
        Bounds(values3.xy, values3.zw),
        Bounds(values4.xy, values4.zw),
        Corners(values5.x, values5.y, values5.z, values5.w),
    );
}
