// --- subpixel sprites --- //

// Subpixel sprites share the monochrome sprite layout and vertex shader.

struct SubpixelSpriteFragmentOutput {
    @location(0) @blend_src(0) foreground: vec4<f32>,
    @location(0) @blend_src(1) alpha: vec4<f32>,
}

@fragment
fn fs_subpixel_sprite(input: MonoSpriteVarying) -> SubpixelSpriteFragmentOutput {
    if (any(input.clip_distances < vec4<f32>(0.0))) {
        discard;
        return SubpixelSpriteFragmentOutput(vec4<f32>(0.0), vec4<f32>(0.0));
    }

    // A sprite drawn bigger than its tile, or rotated, samples past its outermost texel centers.
    let tile_position = clamp(
        input.tile_position, input.tile_texel_centers.xy, input.tile_texel_centers.zw);
    // Atlas textures have a single mip level and identical min/mag filtering, so level 0
    // matches `textureSample` without requiring uniform control flow for implicit derivatives.
    var sample = textureSampleLevel(t_sprite, s_sprite, tile_position, 0.0).rgb;
    // The subpixel pipeline writes only RGB (`ColorWrites::COLOR`), so zero-coverage texels
    // leave the render target unchanged and can be discarded before gamma correction and blending.
    if (all(sample == vec3<f32>(0.0))) {
        discard;
        return SubpixelSpriteFragmentOutput(vec4<f32>(0.0), vec4<f32>(0.0));
    }

    if (gamma_params.is_bgr != 0u) {
        sample = sample.bgr;
    }
    let alpha_corrected = apply_contrast_and_gamma_correction3(sample, input.color.rgb, gamma_params.subpixel_enhanced_contrast, gamma_params.gamma_ratios);

    var out = SubpixelSpriteFragmentOutput();
    out.foreground = vec4<f32>(input.color.rgb, 1.0);
    out.alpha = vec4<f32>(input.color.a * alpha_corrected, 1.0);
    return out;
}
