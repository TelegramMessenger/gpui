//! Rendering behavior that every platform's renderer must share.
//!
//! These tests draw scenes with [`gpui_platform::current_headless_renderer`]: Metal on macOS,
//! Direct3D 11 on Windows and wgpu on Linux, and read back the pixels.

use std::{borrow::Cow, sync::Arc};

use anyhow::{Context as _, Result};
use gpui::{
    AtlasKey, AtlasTile, Background, BgraImage, BorderStyle, Bounds, ColorSpace, ContentMask,
    CornerCurve, Corners, DevicePixels, Edges, Hsla, ImageId, MonochromeSprite, PaintedPath,
    PathBuilder, PlatformAtlas, PlatformHeadlessRenderer, Point, PolychromeSprite, Quad,
    RenderImageParams, RenderSvgParams, ScaledPixels, Scene, Shadow, SharedString, Size,
    TransformationMatrix, Underline, linear_color_stop, linear_gradient, point, px, size,
};

/// Channels may differ by this much from the expected value, so the assertions hold across
/// drivers and gradient dithering without pinning exact rasterizer output.
const TOLERANCE: u8 = 3;

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

fn headless_renderer() -> Result<Box<dyn PlatformHeadlessRenderer>> {
    gpui_platform::current_headless_renderer()?.context("this platform has no headless renderer")
}

#[test]
fn a_bottom_border_leaves_the_top_corners_clear() -> Result<()> {
    let mut quad = solid_quad(0., 0., 12., 12., gpui::transparent_black());
    quad.corner_radii = Corners::all(ScaledPixels(4.));
    quad.border_widths.bottom = ScaledPixels(2.);
    quad.border_color = gpui::white();

    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., 12., 12., gpui::black()));
    scene.insert_primitive(quad);
    scene.finish();
    let image = headless_renderer()?.render_scene_to_image(&scene, device_size(12, 12))?;
    for y in 0..3 {
        for x in 0..12 {
            assert_pixel(&image, x, y, BLACK);
        }
    }
    assert_pixel(&image, 6, 11, WHITE);
    Ok(())
}

#[test]
fn a_border_color_without_a_border_leaves_the_corners_clear() -> Result<()> {
    let mut quad = solid_quad(0., 0., 12., 12., gpui::black());
    quad.corner_radii = Corners::all(ScaledPixels(4.));
    quad.border_color = gpui::white();

    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., 12., 12., gpui::black()));
    scene.insert_primitive(quad);
    scene.finish();
    let image = headless_renderer()?.render_scene_to_image(&scene, device_size(12, 12))?;
    for y in 0..12 {
        for x in 0..12 {
            assert_pixel(&image, x, y, BLACK);
        }
    }
    Ok(())
}

fn render_gradient(
    renderer: &mut dyn PlatformHeadlessRenderer,
    width: i32,
    height: i32,
    background: Background,
) -> Result<BgraImage> {
    let mut quad = solid_quad(0., 0., width as f32, height as f32, gpui::black());
    quad.background = background;
    let mut scene = Scene::default();
    scene.insert_primitive(quad);
    scene.finish();
    renderer.render_scene_to_image(&scene, device_size(width, height))
}

/// Draws a horizontal gradient from `from` to `to` and returns the pixel halfway along it.
fn gradient_midpoint(
    renderer: &mut dyn PlatformHeadlessRenderer,
    from: Hsla,
    to: Hsla,
    color_space: ColorSpace,
) -> Result<[u8; 4]> {
    // An odd width puts the middle pixel's center exactly halfway along the gradient.
    let (width, height) = (65, 4);
    let background = linear_gradient(90., linear_color_stop(from, 0.), linear_color_stop(to, 1.))
        .color_space(color_space);
    let image = render_gradient(renderer, width, height, background)?;
    Ok(rgba_pixel(&image, width as usize / 2, height as usize / 2))
}

#[track_caller]
fn assert_color(actual: [u8; 4], expected: [u8; 4]) {
    assert!(
        colors_match(actual, expected),
        "pixel was {actual:?}, expected {expected:?}"
    );
}

fn colors_match(actual: [u8; 4], expected: [u8; 4]) -> bool {
    actual
        .iter()
        .zip(expected)
        .all(|(actual, expected)| actual.abs_diff(expected) <= TOLERANCE)
}

#[test]
fn slash_patterns_preserve_wide_gaps_in_quads_and_paths() -> Result<()> {
    use gpui::{PaintedPath, PathBuilder, Primitive, pattern_slash, px, size};

    let (width, height) = (440, 32);
    let background = pattern_slash(gpui::white(), 8., 400.);
    let base = solid_quad(0., 0., width as f32, height as f32, gpui::black());
    let quad = Quad { background, ..base };

    let bounds = Bounds::new(Point::default(), size(px(width as f32), px(height as f32)));
    let mut path = PathBuilder::fill();
    path.move_to(bounds.origin);
    path.line_to(bounds.top_right());
    path.line_to(bounds.bottom_right());
    path.line_to(bounds.bottom_left());
    path.close();
    let path = PaintedPath::new(path.build()?, 1., ContentMask { bounds }, background);

    let mut renderer = headless_renderer()?;
    for primitive in [Primitive::from(quad), Primitive::from(path)] {
        let mut scene = Scene::default();
        scene.insert_primitive(base);
        scene.insert_primitive(primitive);
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, device_size(width, height))?;
        // При наклоне 45° сумма координат центра пикселя на следующей полосе равна 408.
        assert_color(rgba_pixel(&image, 399, 8), WHITE);
        assert_color(rgba_pixel(&image, 142, 8), BLACK);
    }
    Ok(())
}

#[test]
fn gradients_interpolate_in_their_color_space() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let renderer = renderer.as_mut();

    // Halfway between red and blue, as CSS `color-mix()` gives it in each space.
    let (red, blue) = (gpui::red(), gpui::blue());
    let midpoint = gradient_midpoint(renderer, red, blue, ColorSpace::Srgb)?;
    assert_color(midpoint, [128, 0, 128, 255]);
    let midpoint = gradient_midpoint(renderer, red, blue, ColorSpace::Oklab)?;
    assert_color(midpoint, [140, 83, 162, 255]);

    // Red and blue have only 0 and 1 channels, which every transfer function leaves alone.
    // Mid-tone stops check that the stops are read in the right space: mixing them as linear
    // values gives 118 in sRGB and 117 in Oklab.
    let dark: Hsla = gpui::rgb(0x404040).into();
    let light: Hsla = gpui::rgb(0xc0c0c0).into();
    let midpoint = gradient_midpoint(renderer, dark, light, ColorSpace::Srgb)?;
    assert_color(midpoint, [128, 128, 128, 255]);
    let midpoint = gradient_midpoint(renderer, dark, light, ColorSpace::Oklab)?;
    assert_color(midpoint, [125, 125, 125, 255]);
    Ok(())
}

#[test]
fn dark_oklab_gradients_use_the_srgb_transfer_function() -> Result<()> {
    let mut renderer = headless_renderer()?;
    // CSS `color-mix(in oklab, #000, #333)`. A plain 2.2 gamma gives 20.
    let midpoint = gradient_midpoint(
        renderer.as_mut(),
        gpui::black(),
        gpui::rgb(0x333333).into(),
        ColorSpace::Oklab,
    )?;
    assert_color(midpoint, [13, 13, 13, 255]);
    Ok(())
}

#[test]
fn translucent_borders_blend_with_oklab_colors_outside_srgb() -> Result<()> {
    let mut renderer = headless_renderer()?;
    // Halfway from blue to lime, Oklab has less red than sRGB can show.
    let mut quad = solid_quad(0., 0., 65., 4., gpui::black());
    quad.background = linear_gradient(
        90.,
        linear_color_stop(gpui::blue(), 0.),
        linear_color_stop(gpui::rgb(0x00ff00), 1.),
    )
    .color_space(ColorSpace::Oklab);
    quad.border_color = gpui::white().opacity(0.5);
    quad.border_widths = Edges::all(2.0.into());
    let mut scene = Scene::default();
    scene.insert_primitive(quad);
    scene.finish();
    let image = renderer.render_scene_to_image(&scene, device_size(65, 4))?;
    assert_pixel(&image, 32, 1, [128, 212, 223, 255]);
    Ok(())
}

#[test]
fn gradient_angle_is_independent_of_aspect_ratio() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let background = linear_gradient(
        45.,
        linear_color_stop(gpui::red(), 0.),
        linear_color_stop(gpui::blue(), 1.),
    );
    for (width, height, dx, dy) in [(81, 23, 21, 5), (23, 81, 5, 21)] {
        let image = render_gradient(renderer.as_mut(), width, height, background)?;
        let (x, y) = (width as usize / 2, height as usize / 2);
        assert_pixel(&image, x + 5, y + 5, [128, 0, 128, 255]);
        assert_pixel(&image, x + dx, y - dy, [64, 0, 191, 255]);
        assert_pixel(&image, 0, height as usize - 1, [253, 0, 2, 255]);
        assert_pixel(&image, width as usize - 1, 0, [2, 0, 253, 255]);
    }
    Ok(())
}

#[test]
fn opaque_gradient_hides_what_is_behind_it() -> Result<()> {
    let mut card = solid_quad(0., 0., 32., 32., gpui::black());
    card.corner_radii = Corners::all(ScaledPixels(4.));
    card.background = linear_gradient(
        180.,
        linear_color_stop(gpui::black(), 0.),
        linear_color_stop(gpui::blue(), 1.),
    );
    let mut renderer = headless_renderer()?;
    let mut render_over = |behind| {
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., 32., 32., behind));
        scene.insert_primitive(card);
        scene.finish();
        renderer.render_scene_to_image(&scene, device_size(32, 32))
    };
    let over_black = render_over(gpui::black())?;
    let over_white = render_over(gpui::white())?;
    // The rounded corners do show it.
    for y in 4..28 {
        for x in 0..32 {
            assert_eq!(
                rgba_pixel(&over_white, x, y),
                rgba_pixel(&over_black, x, y),
                "pixel at {x}, {y}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_fade_preserves_its_transparent_and_opaque_ends() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let mut fade = solid_quad(0., 0., 65., 4., gpui::black());
    fade.background = linear_gradient(
        90.,
        linear_color_stop(gpui::transparent_black(), 0.25),
        linear_color_stop(gpui::black(), 0.75),
    );
    let mut draw = |behind| {
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., 65., 4., behind));
        scene.insert_primitive(fade);
        scene.finish();
        renderer.render_scene_to_image(&scene, device_size(65, 4))
    };
    let white = draw(gpui::white())?;
    let black = draw(gpui::black())?;
    for y in 0..4 {
        for x in 0..16 {
            assert_eq!(rgba_pixel(&white, x, y), WHITE, "clear at {x}, {y}");
        }
        assert_pixel(&white, 32, y, [128, 128, 128, 255]);
        for x in 49..65 {
            assert_eq!(
                rgba_pixel(&white, x, y),
                rgba_pixel(&black, x, y),
                "solid at {x}, {y}"
            );
        }
    }
    Ok(())
}

#[test]
fn gradient_interpolates_between_stop_positions() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let background = linear_gradient(
        90.,
        linear_color_stop(gpui::red(), 0.125),
        linear_color_stop(gpui::blue(), 0.625),
    );
    let image = render_gradient(renderer.as_mut(), 68, 5, background)?;
    assert_pixel(&image, 0, 2, RED);
    assert_pixel(&image, 8, 2, RED);
    assert_pixel(&image, 25, 2, [128, 0, 128, 255]);
    assert_pixel(&image, 42, 2, BLUE);
    assert_pixel(&image, 67, 2, BLUE);
    Ok(())
}

// Checked only with the Metal renderer so far.
#[cfg(target_os = "macos")]
#[test]
fn gradient_hard_stop_through_pixel_centers_is_a_straight_edge() -> Result<()> {
    let mut renderer = headless_renderer()?;
    // The centers of a whole row, column or diagonal of pixels lie exactly on each stop.
    for (angle, direction, width, height, stop) in [
        (0., (0., -1.), 200, 45, 0.5),
        (180., (0., 1.), 200, 45, 0.5),
        (180., (0., 1.), 200, 90, 0.25),
        (270., (-1., 0.), 65, 40, 0.5),
        (315., (-1., -1.), 32, 32, 0.5),
    ] {
        let background = linear_gradient(
            angle,
            linear_color_stop(gpui::red(), stop),
            linear_color_stop(gpui::blue(), stop),
        );
        let image = render_gradient(renderer.as_mut(), width, height, background)?;
        let distance = |pixel: i32, size: i32, direction: f32| {
            let stop = if direction < 0. { 1. - stop } else { stop };
            (pixel as f32 + 0.5 - stop * size as f32) * direction
        };
        for y in 0..height {
            for x in 0..width {
                let past_stop =
                    distance(x, width, direction.0) + distance(y, height, direction.1) >= 0.;
                let expected = if past_stop { BLUE } else { RED };
                assert_pixel(&image, x as usize, y as usize, expected);
            }
        }
    }
    Ok(())
}

#[test]
fn gradient_preserves_hard_stop_order() -> Result<()> {
    let mut renderer = headless_renderer()?;
    for to in [0.625, 0.25] {
        let background = linear_gradient(
            90.,
            linear_color_stop(gpui::red(), 0.625),
            linear_color_stop(gpui::blue(), to),
        );
        let image = render_gradient(renderer.as_mut(), 68, 5, background)?;
        assert_pixel(&image, 41, 2, RED);
        assert_pixel(&image, 42, 2, BLUE);
        assert_pixel(&image, 43, 2, BLUE);
    }
    Ok(())
}

#[test]
fn diagonal_gradient_keeps_a_hard_stop_sharp() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let background = linear_gradient(
        135.,
        linear_color_stop(gpui::red(), 0.5),
        linear_color_stop(gpui::blue(), 0.5),
    );
    let image = render_gradient(renderer.as_mut(), 512, 8, background)?;
    assert_pixel(&image, 255, 3, RED);
    assert_pixel(&image, 256, 3, BLUE);
    assert_pixel(&image, 255, 4, BLUE);
    assert_pixel(&image, 256, 4, BLUE);
    Ok(())
}

#[test]
fn quads_draw_with_distinct_colors() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., 32., 32., gpui::red()));
    scene.insert_primitive(solid_quad(32., 0., 32., 32., gpui::blue()));
    scene.finish();

    let image = renderer.render_scene_to_image(&scene, device_size(64, 32))?;
    assert_eq!(image.size(), device_size(64, 32));
    assert_pixel(&image, 8, 16, RED);
    assert_pixel(&image, 24, 16, RED);
    assert_pixel(&image, 40, 16, BLUE);
    assert_pixel(&image, 56, 16, BLUE);
    Ok(())
}

/// The first rows of a white box of 120 by 120 pixels whose corners have a radius of 20, as
/// `CARenderer` draws a `CALayer` with `kCACornerCurveContinuous`. Later columns are opaque.
const CONTINUOUS_CORNER: [[u8; 30]; 5] = [
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 17, 62, 96, 127, 153, 172, 189, 201, 212, 219,
        226, 231, 237, 242, 247, 251,
    ],
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 40, 107, 168, 226, 255, 255, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 255, 255, 255,
    ],
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 47, 135, 216, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 255, 255, 255, 255,
    ],
    [
        0, 0, 0, 0, 0, 0, 0, 2, 106, 205, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 255, 255, 255, 255, 255,
    ],
    [
        0, 0, 0, 0, 0, 0, 25, 143, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 255, 255, 255, 255, 255,
    ],
];

/// The same box with a border of 2 pixels and no fill.
const CONTINUOUS_BORDER: [[u8; 30]; 5] = [
    CONTINUOUS_CORNER[0],
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 40, 107, 168, 226, 255, 255, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 255, 255, 254,
    ],
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 47, 135, 217, 255, 255, 244, 194, 157, 124, 97, 77, 59, 48, 37,
        30, 24, 18, 13, 8, 3, 1,
    ],
    [
        0, 0, 0, 0, 0, 0, 0, 2, 106, 205, 255, 243, 170, 102, 38, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0,
    ],
    [
        0, 0, 0, 0, 0, 0, 25, 143, 255, 255, 165, 75, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0,
    ],
];

/// The first row of a box of 44 by 44 pixels with the same radius, which leaves no room for the
/// whole curve.
const SHORTENED_CONTINUOUS_CORNER: [u8; 22] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 62, 113, 156, 189, 219, 232, 242, 244,
];

/// The largest difference that Core Animation's own derivatives make from exact ones.
const CORNER_TOLERANCE: u8 = 8;

fn continuous_quad(side: f32) -> Quad {
    Quad {
        corner_curve: CornerCurve::Continuous,
        corner_radii: Corners::all(ScaledPixels(20.)),
        ..solid_quad(0., 0., side, side, gpui::white())
    }
}

/// Draws the primitive in the top left corner of a black square.
fn render_on_black(primitive: impl Into<gpui::Primitive>, side: i32) -> Result<BgraImage> {
    render_on_black_with(&mut *headless_renderer()?, primitive, side)
}

fn render_on_black_with(
    renderer: &mut dyn PlatformHeadlessRenderer,
    primitive: impl Into<gpui::Primitive>,
    side: i32,
) -> Result<BgraImage> {
    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., side as f32, side as f32, gpui::black()));
    scene.insert_primitive(primitive);
    scene.finish();
    renderer.render_scene_to_image(&scene, device_size(side, side))
}

/// Checks each corner of the image, mirrored into the top left one.
#[track_caller]
fn assert_corners<const COLUMNS: usize>(image: &BgraImage, rows: &[[u8; COLUMNS]]) {
    let last = usize::from(image.size().width) - 1;
    for (y, row) in rows.iter().enumerate() {
        for (x, &expected) in row.iter().enumerate() {
            for (x, y) in [
                (x, y),
                (y, x),
                (last - x, y),
                (last - y, x),
                (x, last - y),
                (last - x, last - y),
            ] {
                let [actual, ..] = rgba_pixel(image, x, y);
                assert!(
                    actual.abs_diff(expected) <= CORNER_TOLERANCE,
                    "pixel ({x}, {y}) was {actual}, expected {expected}"
                );
            }
        }
    }
}

#[test]
fn continuous_corners_match_core_animation() -> Result<()> {
    assert_corners(
        &render_on_black(continuous_quad(120.), 120)?,
        &CONTINUOUS_CORNER,
    );
    assert_corners(
        &render_on_black(continuous_quad(44.), 44)?,
        &[SHORTENED_CONTINUOUS_CORNER],
    );
    Ok(())
}

#[test]
fn wide_borders_extend_past_the_middle_of_a_quad() -> Result<()> {
    let mut renderer = headless_renderer()?;
    for (curve, radius) in [
        (CornerCurve::Circular, 4.),
        (CornerCurve::Circular, 16.),
        (CornerCurve::Continuous, 16.),
    ] {
        for reverse in [false, true] {
            let mut quad = solid_quad(0., 0., 32., 32., gpui::blue());
            quad.corner_curve = curve;
            quad.corner_radii = Corners::all(ScaledPixels(radius));
            quad.border_color = gpui::white();
            if reverse {
                quad.border_widths.right = ScaledPixels(24.);
                quad.border_widths.bottom = ScaledPixels(20.5);
            } else {
                quad.border_widths.left = ScaledPixels(24.);
                quad.border_widths.top = ScaledPixels(20.5);
            }
            let image = render_on_black_with(renderer.as_mut(), quad, 32)?;
            let at = |p| if reverse { 31 - p } else { p };
            assert_pixel(&image, at(23), at(25), WHITE);
            assert_pixel(&image, at(24), at(25), BLUE);
            assert_pixel(&image, at(26), at(19), WHITE);
            assert_pixel(&image, at(26), at(20), [128, 128, 255, 255]);
            assert_pixel(&image, at(26), at(21), BLUE);
        }
    }
    Ok(())
}

#[test]
fn wide_borders_keep_the_same_dashes_across_the_middle() -> Result<()> {
    let mut quad = solid_quad(0., 0., 8., 72., gpui::black());
    quad.border_color = gpui::white();
    quad.border_style = BorderStyle::Dashed;
    quad.corner_radii.top_right = ScaledPixels(1.);
    quad.border_widths.left = ScaledPixels(6.);
    let image = render_on_black(quad, 72)?;
    // The 6 px gap and 12 px dash must span the entire left border.
    for x in 0..6 {
        assert_pixel(&image, x, 21, BLACK);
        assert_pixel(&image, x, 29, WHITE);
    }
    Ok(())
}

#[test]
fn continuous_borders_match_core_animation() -> Result<()> {
    let border = Quad {
        background: gpui::transparent_black().into(),
        border_widths: Edges::all(ScaledPixels(2.)),
        ..continuous_quad(120.)
    };
    assert_corners(&render_on_black(border, 120)?, &CONTINUOUS_BORDER);
    Ok(())
}

#[test]
fn continuous_corners_shape_images_and_shadows() -> Result<()> {
    let quad = continuous_quad(120.);
    let mut renderer = headless_renderer()?;
    let tile = insert_image(
        &*renderer.sprite_atlas(),
        1,
        device_size(120, 120),
        &bgra(WHITE).repeat(120 * 120),
    )?;
    let image = PolychromeSprite {
        order: 0,
        corner_curve: CornerCurve::Continuous,
        pad: 0,
        tile,
        grayscale: false.into(),
        opacity: 1.0,
        bounds: quad.bounds,
        content_mask: quad.content_mask,
        corner_radii: quad.corner_radii,
    };
    assert_corners(
        &render_on_black_with(&mut *renderer, image, 120)?,
        &CONTINUOUS_CORNER,
    );

    let shadow = Shadow {
        order: 0,
        blur_radius: ScaledPixels(0.),
        bounds: quad.bounds,
        corner_radii: Corners::default(),
        content_mask: quad.content_mask,
        color: gpui::white(),
        shape_bounds: quad.bounds,
        shape_corner_radii: quad.corner_radii,
        inset: false.into(),
        corner_curve: CornerCurve::Continuous,
        pad: 0,
    };
    assert_corners(&render_on_black(shadow, 120)?, &CONTINUOUS_CORNER);
    Ok(())
}

#[test]
fn each_continuous_corner_has_its_own_radius() -> Result<()> {
    let image = render_on_black(
        Quad {
            corner_radii: Corners {
                top_left: ScaledPixels(20.),
                top_right: ScaledPixels(0.),
                bottom_right: ScaledPixels(8.),
                bottom_left: ScaledPixels(0.),
            },
            ..continuous_quad(120.)
        },
        120,
    )?;
    for (x, &expected) in CONTINUOUS_CORNER[0].iter().enumerate() {
        let [actual, ..] = rgba_pixel(&image, x, 0);
        assert!(actual.abs_diff(expected) <= CORNER_TOLERANCE);
    }
    assert_pixel(&image, 119, 0, WHITE);
    assert_pixel(&image, 0, 119, WHITE);
    assert_pixel(&image, 119, 119, BLACK);
    assert_pixel(&image, 112, 112, WHITE);
    Ok(())
}

/// A translucent underline or strikethrough is as strong as its color's alpha, whether it
/// is straight or wavy.
#[test]
fn underlines_apply_their_color_alpha_once() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., 64., 64., gpui::white()));
    for (y, wavy) in [(0., false), (32., true)] {
        let bounds = Bounds {
            origin: Point::new(ScaledPixels(0.), ScaledPixels(y)),
            size: Size::new(ScaledPixels(64.), ScaledPixels(16.)),
        };
        scene.insert_primitive(Underline {
            order: 0,
            wave_thickness: ScaledPixels(4.),
            bounds,
            content_mask: ContentMask { bounds },
            color: gpui::black().opacity(0.5),
            thickness: ScaledPixels(4.),
            wavy: wavy.into(),
        });
    }
    scene.finish();

    let image = renderer.render_scene_to_image(&scene, device_size(64, 64))?;
    let half_black = [128, 128, 128, 255];
    assert_pixel(&image, 32, 8, half_black);
    // The darkest pixel of the wave is one it covers completely.
    let darkest = (32..48)
        .flat_map(|y| (0..64).map(move |x| (x, y)))
        .map(|(x, y)| rgba_pixel(&image, x, y))
        .min_by_key(|[red, ..]| *red)
        .context("the wavy underline has no pixels")?;
    assert_color(darkest, half_black);
    Ok(())
}

/// The tiles of a path that lie wholly inside it have no curves to upload.
#[test]
fn a_path_fills_a_clip_that_none_of_its_edges_reach() -> Result<()> {
    let mut path = PathBuilder::fill();
    path.add_polygon(
        &[
            point(px(-100.), px(-100.)),
            point(px(200.), px(-100.)),
            point(px(200.), px(200.)),
            point(px(-100.), px(200.)),
        ],
        true,
    );
    let clip = ContentMask {
        bounds: Bounds::new(point(px(8.), px(8.)), size(px(16.), px(16.))),
    };
    let path = PaintedPath::new(path.build()?, 1., clip, gpui::white().into());
    let image = render_on_black(path, 32)?;
    for (at, expected) in [(7, BLACK), (8, WHITE), (23, WHITE), (24, BLACK)] {
        assert_pixel(&image, at, 16, expected);
        assert_pixel(&image, 16, at, expected);
    }
    Ok(())
}

#[test]
fn opposite_sides_space_their_dashes_by_their_own_width() -> Result<()> {
    // 112 pixels fit both patterns exactly, including a dash at either end.
    let mut quad = solid_quad(0., 0., 112., 112., gpui::black());
    quad.border_style = BorderStyle::Dashed;
    quad.border_color = gpui::white();
    quad.border_widths = Edges {
        top: ScaledPixels(2.),
        right: ScaledPixels(8.),
        bottom: ScaledPixels(8.),
        left: ScaledPixels(2.),
    };
    let image = render_on_black(quad, 112)?;

    // A thin side has a 4 px dash and a 2 px gap, a thick one 16 and 8.
    for (offset, thin, thick) in [(10, BLACK, WHITE), (18, WHITE, BLACK)] {
        assert_pixel(&image, offset, 0, thin);
        assert_pixel(&image, offset, 111, thick);
        assert_pixel(&image, 0, offset, thin);
        assert_pixel(&image, 111, offset, thick);
    }
    Ok(())
}

// The Metal shader doesn't have this fix yet.
#[cfg(not(target_os = "macos"))]
#[test]
fn one_sided_dashed_borders_have_square_ends() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let width = ScaledPixels(6.);
    for vertical in [false, true] {
        // Rounding the corner away from the border lays the dashes out around the perimeter
        // instead of along each side.
        for radius in [0., 8.] {
            let mut quad = solid_quad(0., 0., 40., 40., gpui::black());
            quad.border_color = gpui::white();
            quad.border_style = BorderStyle::Dashed;
            quad.corner_radii.top_right = ScaledPixels(radius);
            if vertical {
                quad.border_widths.left = width;
            } else {
                quad.border_widths.bottom = width;
            }
            let image = render_on_black_with(renderer.as_mut(), quad, 40)?;

            let position = |along, depth| {
                if vertical {
                    (depth, along)
                } else {
                    (along, 39 - depth)
                }
            };
            // Every column of a horizontal border, and every row of a vertical one, is a
            // single color, so no dash has a slanted end.
            for along in 0..40 {
                let (x, y) = position(along, 0);
                let outer = rgba_pixel(&image, x, y);
                for depth in 1..6 {
                    let (x, y) = position(along, depth);
                    assert_pixel(&image, x, y, outer);
                }
            }
            // The border is drawn: a dash starts or ends at this corner in both layouts.
            let (x, y) = position(39, 0);
            assert_pixel(&image, x, y, WHITE);
        }
    }
    Ok(())
}

#[test]
fn images_have_each_requested_size() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(2., 2., 4., 3., gpui::red()));
    scene.finish();

    // 13 px rows are 52 bytes, so readback must strip any row padding the GPU adds.
    let image = renderer.render_scene_to_image(&scene, device_size(13, 7))?;
    assert_eq!(image.size(), device_size(13, 7));
    assert_pixel(&image, 0, 0, BLACK);
    assert_pixel(&image, 3, 3, RED);
    assert_pixel(&image, 12, 6, BLACK);

    let image = renderer.render_scene_to_image(&scene, device_size(17, 9))?;
    assert_eq!(image.size(), device_size(17, 9));
    assert_pixel(&image, 3, 3, RED);
    assert_pixel(&image, 16, 8, BLACK);

    let image = renderer.render_scene_to_image(&Scene::default(), device_size(13, 7))?;
    assert_eq!(image.size(), device_size(13, 7));
    assert!(image.pixels().iter().all(|pixel| *pixel == BLACK));
    Ok(())
}

/// Where the sides of a border have different widths, its inner edge at a rounded corner is a
/// quarter of an ellipse.
#[test]
fn borders_of_different_widths_have_a_smooth_inner_edge() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let mut quad = solid_quad(0., 0., 64., 64., gpui::black());
    quad.border_color = gpui::white();
    quad.corner_radii = Corners::all(ScaledPixels(20.));
    quad.border_widths = Edges::all(ScaledPixels(2.));
    quad.border_widths.top = ScaledPixels(17.);
    let mut scene = Scene::default();
    scene.insert_primitive(quad);
    scene.finish();
    let image = renderer.render_scene_to_image(&scene, device_size(64, 64))?;

    // The ellipse is 18 pixels wide and 3 high, so the first row below the border goes from white
    // to black over many columns. How soft an edge is differs between the backends, but not where
    // its middle is.
    let levels = (5..20)
        .map(|x| rgba_pixel(&image, x, 17)[0])
        .collect::<Vec<_>>();
    assert!(levels[0] > 250 && levels[14] < 25, "{levels:?}");
    for pair in levels.windows(2) {
        assert!(pair[0] >= pair[1] && pair[0] - pair[1] < 50, "{levels:?}");
    }
    for x in 8..12 {
        let from_center = (19.5 - x as f32) / 18.;
        let depth = 3. * (1. - (1. - from_center * from_center).sqrt());
        let expected = (depth * 255.).round() as u8;
        let [actual, ..] = rgba_pixel(&image, x, 17);
        assert!(
            actual.abs_diff(expected) <= 10,
            "pixel ({x}, 17) was {actual}, expected {expected}"
        );
    }

    // A border that reaches the center of the corner leaves no ellipse.
    let mut quad = solid_quad(0., 0., 64., 64., gpui::black());
    quad.border_color = gpui::white();
    quad.corner_radii = Corners::all(ScaledPixels(12.));
    quad.border_widths = Edges::all(ScaledPixels(2.));
    quad.border_widths.top = ScaledPixels(20.);
    let mut scene = Scene::default();
    scene.insert_primitive(quad);
    scene.finish();
    let image = renderer.render_scene_to_image(&scene, device_size(64, 64))?;
    assert_pixel(&image, 11, 11, WHITE);
    assert_pixel(&image, 6, 19, WHITE);
    assert_pixel(&image, 6, 21, BLACK);
    Ok(())
}

/// A dashed border on one side of a box that is rounded at the other end of that side.
#[cfg(target_os = "macos")]
#[test]
fn metal_squares_the_ends_of_one_sided_dashed_borders() -> Result<()> {
    let mut renderer = headless_renderer()?;
    for vertical in [false, true] {
        let mut quad = solid_quad(0., 0., 40., 40., gpui::black());
        quad.border_color = gpui::white();
        quad.border_style = BorderStyle::Dashed;
        quad.corner_radii.top_right = ScaledPixels(8.);
        if vertical {
            quad.border_widths.left = ScaledPixels(6.);
        } else {
            quad.border_widths.bottom = ScaledPixels(6.);
        }
        let mut scene = Scene::default();
        scene.insert_primitive(quad);
        scene.finish();
        let image = renderer.render_scene_to_image(&scene, device_size(40, 40))?;

        // Every column of a horizontal border, and every row of a vertical one, is a single
        // color, so no dash has a slanted end.
        for along in 0..40 {
            let position = |depth| {
                if vertical {
                    (depth, along)
                } else {
                    (along, 39 - depth)
                }
            };
            let (x, y) = position(0);
            let outer = rgba_pixel(&image, x, y);
            for depth in 1..6 {
                let (x, y) = position(depth);
                assert_pixel(&image, x, y, outer);
            }
        }
        // The border is drawn: a dash starts or ends at this corner.
        let (x, y) = if vertical { (0, 39) } else { (39, 39) };
        assert_pixel(&image, x, y, WHITE);
    }
    Ok(())
}

#[test]
fn invalid_sizes_are_rejected() -> Result<()> {
    let mut renderer = headless_renderer()?;
    // Larger than any GPU's texture size limit.
    let too_large = 1 << 16;

    for size in [
        device_size(0, 8),
        device_size(8, 0),
        device_size(-1, 8),
        device_size(too_large, 8),
    ] {
        assert!(
            renderer.render_scene(&Scene::default(), size).is_err(),
            "render_scene should reject {size:?}"
        );
        assert!(
            renderer
                .render_scene_to_image(&Scene::default(), size)
                .is_err(),
            "render_scene_to_image should reject {size:?}"
        );
    }

    let image = renderer.render_scene_to_image(&Scene::default(), device_size(4, 4))?;
    assert_eq!(
        image.size(),
        device_size(4, 4),
        "a rejected size leaves the renderer usable"
    );
    Ok(())
}

/// Uploading them anyway would read past the end of the bytes.
#[test]
fn tiles_with_too_few_bytes_are_rejected() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let size = device_size(2, 2);
    assert!(insert_image(&*atlas, 1, size, &bgra(RED).repeat(3)).is_err());
    assert!(insert_svg(&*atlas, "short", size, &[255; 3]).is_err());

    // The rejected tile isn't cached, so the same image can still be added.
    let tile = insert_image(&*atlas, 1, size, &bgra(RED).repeat(4))?;
    let image = renderer.render_scene_to_image(&sprite_scene(tile, 8.), device_size(8, 8))?;
    assert_pixel(&image, 4, 4, RED);
    Ok(())
}

/// An image drawn bigger than it is shows only its own pixels, up to its edges, where
/// filtering could otherwise blend in the image next to it in the atlas.
#[test]
fn images_sample_only_inside_their_tile() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let red = insert_image(&*atlas, 1, device_size(2, 2), &bgra(RED).repeat(4))?;
    let blue = insert_image(&*atlas, 2, device_size(2, 2), &bgra(BLUE).repeat(4))?;
    assert_eq!(red.texture_id, blue.texture_id);

    let image = renderer.render_scene_to_image(&sprite_scene(red, 64.), device_size(64, 64))?;
    for along in [0, 32, 63] {
        for (x, y) in [(along, 0), (along, 63), (0, along), (63, along)] {
            assert_pixel(&image, x, y, RED);
        }
    }
    Ok(())
}

/// Filtering weights each texel by its own alpha before blending over black.
#[test]
fn enlarged_images_filter_colors_in_proportion_to_alpha() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let transparent = [0; 4];
    let quarter_blue = [0, 0, 64, 64];
    let bytes = [RED, transparent, RED, quarter_blue].map(bgra).concat();
    let tile = insert_image(&*atlas, 1, device_size(2, 2), &bytes)?;

    // An odd width puts the center pixel halfway between the two columns.
    let mut scene = Scene::default();
    scene.insert_primitive(square_sprite(tile, 65.).with_premultiplied_alpha());
    scene.finish();
    let image = renderer.render_scene_to_image(&scene, device_size(65, 65))?;
    assert_pixel(&image, 32, 4, [128, 0, 0, 255]);
    assert_pixel(&image, 32, 60, [128, 0, 32, 255]);
    Ok(())
}

/// Opacity, rounded corners and grayscale scale a translucent image's color and alpha alike.
#[test]
fn translucent_images_blend_with_opacity_corners_and_grayscale() -> Result<()> {
    const SIDE: f32 = 32.;
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let size = device_size(2, 2);
    let white = insert_image(&*atlas, 1, size, &bgra([128, 128, 128, 128]).repeat(4))?;
    let red = insert_image(&*atlas, 2, size, &bgra([128, 0, 0, 128]).repeat(4))?;
    let mut render_over_blue = |sprite: PolychromeSprite| {
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., SIDE, SIDE, gpui::blue()));
        scene.insert_primitive(sprite);
        scene.finish();
        renderer.render_scene_to_image(&scene, device_size(SIDE as i32, SIDE as i32))
    };

    let faded = PolychromeSprite {
        opacity: 0.5,
        ..square_sprite(white, SIDE).with_premultiplied_alpha()
    };
    // A quarter of white over blue.
    let blended = [64, 64, 255, 255];
    assert_pixel(&render_over_blue(faded)?, 16, 16, blended);

    let rounded = render_over_blue(PolychromeSprite {
        corner_radii: Corners::all(ScaledPixels(12.)),
        ..faded
    })?;
    assert_pixel(&rounded, 16, 16, blended);
    assert_pixel(&rounded, 0, 0, BLUE);
    // The corner's edge passes almost through this pixel's center and covers 48% of it.
    assert_pixel(&rounded, 3, 3, [31, 31, 255, 255]);

    let grayscale = render_over_blue(PolychromeSprite {
        grayscale: true.into(),
        opacity: 0.5,
        ..square_sprite(red, SIDE).with_premultiplied_alpha()
    })?;
    // Red's luminance is 54, a quarter of which goes over three quarters of blue.
    assert_pixel(&grayscale, 16, 16, [14, 14, 205, 255]);
    Ok(())
}

/// A translucent underline covers what is behind it exactly as much as a quad of its color does.
/// Strikethroughs are straight underlines to the renderer.
#[test]
fn translucent_underlines_blend_like_quads() -> Result<()> {
    const SIDE: f32 = 32.;
    let mut renderer = headless_renderer()?;
    for (opacity, blended) in [
        (1., BLACK),
        (0.5, [128, 128, 128, 255]),
        (0.25, [191, 191, 191, 255]),
    ] {
        let color = gpui::black().opacity(opacity);
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., 3. * SIDE, SIDE, gpui::white()));
        scene.insert_primitive(solid_quad(0., 0., SIDE, SIDE, color));
        scene.insert_primitive(underline(SIDE, SIDE, false, color));
        scene.insert_primitive(underline(2. * SIDE, SIDE, true, color));
        scene.finish();

        let image =
            renderer.render_scene_to_image(&scene, device_size(3 * SIDE as i32, SIDE as i32))?;
        for (kind, x) in [("quad", 16), ("straight", 48), ("wavy", 80)] {
            let actual = rgba_pixel(&image, x, 16);
            assert!(
                colors_match(actual, blended),
                "{kind} at opacity {opacity} was {actual:?}, expected {blended:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn svg_dimensions_follow_the_atlas_tile() -> Result<()> {
    let renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let key = RenderSvgParams {
        path: "fractional".into(),
        size: device_size(20, 20),
    };
    for intrinsic_size in [Size::new(3., 1.), Size::new(3.1, 1.)] {
        let entry = atlas
            .get_or_insert_svg_with(key.clone(), &mut || {
                Ok(Some(gpui::SvgAlphaMask {
                    intrinsic_size,
                    size: device_size(20, 6),
                    bytes: vec![255; 120],
                }))
            })?
            .context("missing SVG tile")?;
        assert_eq!(entry.svg_size, Some(intrinsic_size));
        let hit = atlas
            .get_or_insert_svg_with(key.clone(), &mut || anyhow::bail!("unexpected rebuild"))?
            .context("missing cached SVG tile")?;
        assert_eq!(hit.tile, entry.tile);
        assert_eq!(hit.svg_size, Some(intrinsic_size));
        atlas.remove(&AtlasKey::Svg(key.clone()));
    }
    Ok(())
}

/// A monochrome sprite, such as an SVG icon, drawn bigger than its tile shows only its own
/// coverage up to its edges, where filtering could otherwise blend in the coverage of the
/// sprite next to it in the atlas.
#[test]
fn monochrome_sprites_sample_only_inside_their_tile() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let blank = insert_svg(&*atlas, "blank", device_size(2, 2), &[0; 4])?;
    let solid = insert_svg(&*atlas, "solid", device_size(2, 2), &[255; 4])?;
    assert_eq!(blank.texture_id, solid.texture_id);

    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., 128., 64., gpui::black()));
    for (tile, x) in [(blank, 0.), (solid, 64.)] {
        let bounds = Bounds {
            origin: Point::new(ScaledPixels(x), ScaledPixels(0.)),
            size: Size::new(ScaledPixels(64.), ScaledPixels(64.)),
        };
        scene.insert_primitive(MonochromeSprite {
            order: 1,
            animation: Default::default(),
            tile,
            bounds,
            content_mask: ContentMask { bounds },
            color: gpui::red(),
            transformation: TransformationMatrix::unit(),
        });
    }
    scene.finish();

    let image = renderer.render_scene_to_image(&scene, device_size(128, 64))?;
    for along in [0, 32, 63] {
        for (x, y) in [(along, 0), (along, 63), (0, along), (63, along)] {
            assert_pixel(&image, x, y, BLACK);
            assert_pixel(&image, x + 64, y, RED);
        }
    }
    Ok(())
}

/// Image bytes are BGRA rows from the top, and the drawn image keeps that orientation and
/// channel order.
#[test]
fn images_draw_their_pixels_in_place() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let bytes = [RED, GREEN, BLUE, WHITE].map(bgra).concat();
    let tile = insert_image(&*atlas, 1, device_size(2, 2), &bytes)?;

    let image = renderer.render_scene_to_image(&sprite_scene(tile, 64.), device_size(64, 64))?;
    assert_pixel(&image, 4, 4, RED);
    assert_pixel(&image, 59, 4, GREEN);
    assert_pixel(&image, 4, 59, BLUE);
    assert_pixel(&image, 59, 59, WHITE);
    Ok(())
}

#[test]
fn scaled_premultiplied_sprites_keep_their_edge_color() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let bytes = [WHITE, [0; 4]].map(bgra).concat();
    let tile = insert_image(&*atlas, 1, device_size(2, 1), &bytes)?;
    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., 65., 65., gpui::black()));
    let sprite = square_sprite(tile, 65.).with_premultiplied_alpha();
    scene.insert_primitive(sprite);
    scene.finish();
    let image = renderer.render_scene_to_image(&scene, device_size(65, 65))?;
    assert_pixel(&image, 0, 32, WHITE);
    assert_pixel(&image, 64, 32, BLACK);
    assert_pixel(&image, 32, 32, [128, 128, 128, 255]);
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn continuous_corners_of_a_wide_box_have_no_steps() -> Result<()> {
    use gpui::{
        App, Context, IntoElement, Pixels, Render, Styled as _, TestAppContext, Window, canvas,
        fill,
    };

    const RADIUS: f32 = 60.;

    struct Banner;

    impl Render for Banner {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let paint = |bounds: Bounds<Pixels>, _, window: &mut Window, _: &mut App| {
                window.paint_quad(fill(bounds, gpui::black()));
                window.with_corner_curve(CornerCurve::Continuous, |window| {
                    window.paint_quad(fill(bounds, gpui::white()).corner_radii(px(RADIUS)));
                });
            };
            canvas(|_, _, _| (), paint).size_full()
        }
    }

    let mut cx = TestAppContext::builder()
        .with_text_system(gpui_platform::current_text_system())
        .with_renderer_factory(gpui_platform::current_headless_renderer)
        .build();
    let window = cx.open_window(size(px(1000.), px(200.)), |_, _| Banner);
    let banner = cx.capture_screenshot(window.into())?;
    let [width, height] = [banner.size().width, banner.size().height].map(|side| side.0);

    // The window draws the inside of a large box apart from its corners.
    let mut scene = Scene::default();
    let [right, bottom] = [width as f32, height as f32];
    scene.insert_primitive(solid_quad(0., 0., right, bottom, gpui::black()));
    scene.insert_primitive(Quad {
        corner_curve: CornerCurve::Continuous,
        corner_radii: Corners::all(ScaledPixels(RADIUS * right / 1000.)),
        ..solid_quad(0., 0., right, bottom, gpui::white())
    });
    scene.finish();
    let whole = headless_renderer()?.render_scene_to_image(&scene, device_size(width, height))?;
    for y in 0..height as usize {
        for x in 0..width as usize {
            assert_pixel(&banner, x, y, rgba_pixel(&whole, x, y));
        }
    }
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn scaled_content_looks_the_same_as_on_a_display_with_that_scale() -> Result<()> {
    use gpui::{
        AppContext as _, Context, IntoElement, ParentElement as _, PathBuilder, Render,
        Styled as _, TestAppContext, VisualTestContext, Window, canvas, div,
    };

    struct Page;

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let circle = |bounds: gpui::Bounds<gpui::Pixels>, _, window: &mut Window, _: &mut _| {
                let mut path = PathBuilder::stroke(px(1.5));
                path.move_to(bounds.origin);
                path.curve_to(bounds.bottom_right(), bounds.top_right());
                let path = path.build().expect("the path has a segment");
                window.paint_path(path, gpui::red());
            };
            div()
                .flex()
                .flex_col()
                .size_full()
                .p(px(7.))
                .gap(px(3.))
                .bg(gpui::white())
                .font_family("IBM Plex Sans")
                .text_size(px(13.))
                .child("Sharp text, not an enlarged picture")
                .child(
                    div()
                        .h(px(31.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(gpui::black())
                        .bg(gpui::blue())
                        .shadow_md(),
                )
                .child(div().h(px(1.)).bg(gpui::black()))
                .child(canvas(|_, _, _| (), circle).size(px(40.)))
        }
    }

    let screenshot = |points: Size<gpui::Pixels>, display: f32, content: f32| {
        let text_system = gpui_platform::current_text_system();
        let plex = include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
        text_system.add_fonts(vec![Cow::Borrowed(plex)])?;
        let mut cx = TestAppContext::builder()
            .with_text_system(text_system)
            .with_renderer_factory(gpui_platform::current_headless_renderer)
            .build();
        let window = cx.open_window(points, |_, _| Page);
        let mut cx = VisualTestContext::from_window(window.into(), &cx);
        cx.platform_window().simulate_scale_factor_change(display);
        cx.update(|window, cx| window.set_content_scale(content, cx));
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| window.capture_screenshot(cx))?
    };
    // The same pixels of a display each time, so also the same pictures.
    let plain = screenshot(size(px(320.), px(160.)), 1.5, 1.)?;
    let scaled = screenshot(size(px(480.), px(240.)), 1., 1.5)?;
    assert_eq!(plain.size(), device_size(480, 240));
    assert_eq!(scaled.size(), plain.size());
    assert!(scaled.pixels() == plain.pixels(), "the pictures differ");
    let unscaled = screenshot(size(px(480.), px(240.)), 1., 1.)?;
    assert!(
        unscaled.pixels() != plain.pixels(),
        "the scale changes nothing"
    );
    Ok(())
}

// Painting takes a window, and `TestAppContext` needs `test-support`, which dev-dependencies
// leave off.
#[cfg(feature = "test-support")]
#[test]
fn enlarged_images_hide_the_color_of_transparent_pixels() -> Result<()> {
    use gpui::{
        Context, ImageFrame, IntoElement, ParentElement as _, Render, RenderImage, Styled as _,
        TestAppContext, Window, div, img, px, size,
    };
    use std::{sync::Arc, time::Duration};

    struct Enlarged {
        image: Arc<RenderImage>,
    }

    impl Render for Enlarged {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .bg(gpui::black())
                .child(img(self.image.clone()).size_full())
        }
    }

    // The color of a transparent pixel is whatever the image editor left there.
    let hidden_green = [0, 255, 0, 0];
    let frame =
        ImageFrame::from_bgra(2, 1, [RED, hidden_green].map(bgra).concat(), Duration::ZERO)?;
    let image = Arc::new(RenderImage::from_frames([frame]));
    let mut cx = TestAppContext::builder()
        .with_text_system(gpui_platform::current_text_system())
        .with_renderer_factory(gpui_platform::current_headless_renderer)
        .build();
    let window = cx.open_window(size(px(64.), px(32.)), |_, _| Enlarged { image });
    let screenshot = cx.capture_screenshot(window.into())?;

    let right = screenshot.size().width.0 as usize - 1;
    assert_pixel(&screenshot, 0, 0, RED);
    assert_pixel(&screenshot, right, 0, BLACK);
    let greenest = screenshot
        .pixels()
        .iter()
        .map(|[_, green, _, _]| *green)
        .max();
    assert_eq!(greenest, Some(0), "the transparent pixel's green shows");
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn image_cover_keeps_both_colors_when_cropping_between_texels() -> Result<()> {
    use gpui::{
        Context, ImageFrame, IntoElement, ObjectFit, ParentElement as _, Render, RenderImage,
        Styled as _, StyledImage as _, TestAppContext, Window, div, img,
    };
    use std::{sync::Arc, time::Duration};

    struct Cover(Arc<RenderImage>);

    impl Render for Cover {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().bg(gpui::white()).child(
                img(self.0.clone())
                    .size(px(64.))
                    .object_fit(ObjectFit::Cover),
            )
        }
    }

    let frame = ImageFrame::from_bgra(2, 1, [RED, BLUE].map(bgra).concat(), Duration::ZERO)?;
    let image = Arc::new(RenderImage::from_frames([frame]));
    let mut cx = TestAppContext::builder()
        .with_text_system(gpui_platform::current_text_system())
        .with_renderer_factory(gpui_platform::current_headless_renderer)
        .build();
    let window = cx.open_window(size(px(128.), px(64.)), |_, _| Cover(image));
    let screenshot = cx.capture_screenshot(window.into())?;

    // Cover samples the interval between the two texel centers.
    let width = screenshot.size().width.0 as usize / 2;
    assert_pixel(&screenshot, 0, 0, RED);
    assert_pixel(&screenshot, width / 4, 0, [191, 0, 64, 255]);
    assert_pixel(&screenshot, width - 1, 0, BLUE);
    assert_pixel(&screenshot, width, 0, WHITE);
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn cover_keeps_the_filtered_edges_of_an_enlarged_bitmap() -> Result<()> {
    use gpui::{
        Context, ImageFrame, IntoElement, ObjectFit, ParentElement as _, Render, RenderImage,
        Styled as _, StyledImage as _, TestAppContext, Window, div, img,
    };

    struct Page(Arc<RenderImage>);

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let image = || img(self.0.clone()).h(px(64.)).object_fit(ObjectFit::Cover);
            div()
                .child(image().w(px(128.)))
                .child(image().w(px(64.)))
                .child(image().w(px(64.)).rounded(px(8.)))
        }
    }

    let row = [RED, BLUE, BLUE, RED].map(bgra).concat();
    let frame = ImageFrame::from_bgra(4, 2, row.repeat(2), std::time::Duration::ZERO)?;
    let mut cx = TestAppContext::builder()
        .with_text_system(gpui_platform::current_text_system())
        .with_renderer_factory(gpui_platform::current_headless_renderer)
        .build();
    let window = cx.open_window(size(px(128.), px(192.)), |_, _| {
        Page(Arc::new(RenderImage::from_frames([frame])))
    });
    let page = cx.capture_screenshot(window.into())?;
    let side = usize::from(page.size().width) / 2;
    for x in 0..side {
        let expected = rgba_pixel(&page, x + side / 2, side / 2);
        assert_pixel(&page, x, side + side / 2, expected);
        assert_pixel(&page, x, 2 * side + side / 2, expected);
    }
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn cropping_a_downscaled_bitmap_keeps_its_pixels_in_place() -> Result<()> {
    use gpui::{
        Context, ImageFrame, IntoElement, Render, RenderImage, Styled as _, TestAppContext, Window,
        canvas,
    };

    struct Page(Arc<RenderImage>);

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let image = self.0.clone();
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    for (y, radius) in [(0., 0.), (16., 0.), (32., 4.)] {
                        let whole = Bounds::new(point(px(0.), px(y)), size(px(33.), px(16.)));
                        let crop = Bounds::new(point(px(8.25), px(y)), size(px(16.5), px(16.)));
                        let bounds = if y == 0. { whole } else { crop };
                        window
                            .paint_image(
                                bounds,
                                whole,
                                Corners::all(px(radius)),
                                image.clone(),
                                0,
                                false,
                            )
                            .unwrap();
                    }
                },
            )
            .size_full()
        }
    }

    let pixels = [RED, BLUE, BLUE, RED].map(bgra).concat().repeat(33 * 64);
    let frame = ImageFrame::from_bgra(132, 64, pixels, std::time::Duration::ZERO)?;
    let mut cx = TestAppContext::builder()
        .with_text_system(gpui_platform::current_text_system())
        .with_renderer_factory(gpui_platform::current_headless_renderer)
        .build();
    let window = cx.open_window(size(px(33.), px(48.)), |_, _| {
        Page(Arc::new(RenderImage::from_frames([frame])))
    });
    let page = cx.capture_screenshot(window.into())?;
    let width = usize::from(page.size().width);
    let height = usize::from(page.size().height) / 3;
    for x in width / 3..2 * width / 3 {
        let expected = rgba_pixel(&page, x, height / 2);
        assert_pixel(&page, x, height + height / 2, expected);
        assert_pixel(&page, x, 2 * height + height / 2, expected);
    }
    Ok(())
}

#[cfg(feature = "test-support")]
#[test]
fn rounded_corners_leave_the_rest_of_a_cropped_image_in_place() -> Result<()> {
    use gpui::{
        App, Context, ImageFrame, IntoElement, Pixels, Render, RenderImage, Styled as _,
        TestAppContext, Window, canvas,
    };
    use std::{sync::Arc, time::Duration};

    const RADIUS: f32 = 16.;

    struct Cropped {
        image: Arc<RenderImage>,
        radius: f32,
    }

    impl Render for Cropped {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let Self { image, radius } = self;
            let (image, radii) = (image.clone(), Corners::all(px(*radius)));
            let paint = move |bounds: Bounds<Pixels>, _, window: &mut Window, _: &mut App| {
                let whole = Bounds::new(point(px(-70.), px(-30.)), size(px(410.), px(270.)));
                window
                    .paint_image(bounds, whole, radii, image, 0, false)
                    .expect("the image has a frame");
            };
            canvas(|_, _, _| (), paint).size_full()
        }
    }

    let mut cx = TestAppContext::builder()
        .with_text_system(gpui_platform::current_text_system())
        .with_renderer_factory(gpui_platform::current_headless_renderer)
        .build();
    for (columns, rows) in [(2, 1), (5, 3), (40, 27), (320, 241)] {
        let texels = (0..rows).flat_map(|y| {
            (0..columns).flat_map(move |x| {
                let [column, row] = [(x, columns), (y, rows)]
                    .map(|(position, length)| (255 * position / length) as u8);
                bgra([column, row, if x * 2 < columns { 255 } else { 0 }, 255])
            })
        });
        let frame =
            ImageFrame::from_bgra(columns, rows, texels.collect::<Vec<_>>(), Duration::ZERO)?;
        let image = Arc::new(RenderImage::from_frames([frame]));
        let [square, rounded] = [0., RADIUS].map(|radius| {
            let image = image.clone();
            let window = cx.open_window(size(px(300.), px(200.)), |_, _| Cropped { image, radius });
            cx.capture_screenshot(window.into())
        });
        let (square, rounded) = (square?, rounded?);

        let [width, height] =
            [square.size().width, square.size().height].map(|side| side.0 as usize);
        let corner = RADIUS as usize * width / 300;
        for y in 0..height {
            for x in 0..width {
                if (corner..width - corner).contains(&x) || (corner..height - corner).contains(&y) {
                    assert_pixel(&rounded, x, y, rgba_pixel(&square, x, y));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn alpha_mode_leaves_the_corner_curve_alone() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let tile = insert_image(&*atlas, 1, device_size(1, 1), &bgra(WHITE))?;
    let mut images = Vec::new();
    for corner_curve in [CornerCurve::Circular, CornerCurve::Continuous] {
        for premultiplied in [false, true] {
            let mut sprite = square_sprite(tile, 64.);
            sprite.corner_curve = corner_curve;
            sprite.corner_radii = Corners::all(ScaledPixels(20.));
            if premultiplied {
                sprite = sprite.with_premultiplied_alpha();
            }
            let mut scene = Scene::default();
            scene.insert_primitive(sprite);
            scene.finish();
            images.push(renderer.render_scene_to_image(&scene, device_size(64, 64))?);
        }
    }
    assert_eq!(images[0], images[1]);
    assert_eq!(images[2], images[3]);
    assert_ne!(images[0], images[2]);
    Ok(())
}

#[test]
fn alpha_mode_is_per_sprite_and_precedes_opacity() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let tile = insert_image(&*atlas, 1, device_size(1, 1), &bgra([0, 128, 0, 128]))?;
    let mut scene = Scene::default();
    scene.insert_primitive(solid_quad(0., 0., 64., 32., gpui::black()));
    let straight = square_sprite(tile, 32.);
    scene.insert_primitive(straight);
    let mut grayscale = straight.with_premultiplied_alpha();
    grayscale.bounds.origin.x = ScaledPixels(32.);
    grayscale.content_mask.bounds = grayscale.bounds;
    grayscale.opacity = 0.5;
    grayscale.grayscale = true.into();
    scene.insert_primitive(grayscale);
    scene.finish();
    let image = renderer.render_scene_to_image(&scene, device_size(64, 32))?;
    assert_pixel(&image, 16, 16, [0, 64, 0, 255]);
    assert_pixel(&image, 48, 16, [46, 46, 46, 255]);
    Ok(())
}

#[test]
fn replacing_images_before_the_first_draw_preserves_neighbors() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let small = device_size(64, 64);
    let first = insert_image(&*atlas, 1, small, &bgra(RED).repeat(64 * 64))?;
    let second = insert_image(&*atlas, 2, small, &bgra(GREEN).repeat(64 * 64))?;
    insert_image(&*atlas, 3, small, &bgra(BLUE).repeat(64 * 64))?;
    atlas.remove(&image_key(3));
    let large = device_size(192, 64);
    let replacement = insert_image(&*atlas, 3, large, &bgra(WHITE).repeat(192 * 64))?;
    for (tile, color) in [(replacement, WHITE), (second, GREEN), (first, RED)] {
        let image = renderer.render_scene_to_image(&sprite_scene(tile, 64.), small)?;
        for x in [1, 16, 32, 63] {
            for y in [0, 31, 63] {
                assert_pixel(&image, x, y, color);
            }
        }
    }
    Ok(())
}

/// Some atlases draw opaque images from the pixels of the image, without a copy.
#[test]
fn a_shared_opaque_image_draws_like_a_copy() -> Result<()> {
    let mut renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let mut id = 0;
    for (width, height) in [(1024, 301), (1023, 301), (640, 1500)] {
        let size = device_size(width, height);
        let pixels: Vec<u8> = (0..width as u32 * height as u32)
            .flat_map(|index| {
                let [blue, green, red, _] = index.wrapping_mul(0x9e37_79b1).to_le_bytes();
                [blue, green, red, 255]
            })
            .collect();
        let pixels = Arc::new(pixels);
        let mut draw = |share: bool, side: f32| {
            id += 1;
            let key = RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            };
            let shared = if share {
                atlas.share_image(key, size, &pixels, false)?
            } else {
                None
            };
            let tile = match shared {
                Some(tile) => tile,
                None => insert_image(&*atlas, id, size, &pixels)?,
            };
            assert_eq!(tile.bounds.size, size);
            renderer.render_scene_to_image(&sprite_scene(tile, side), device_size(400, 400))
        };
        // Magnified, at about its own size and minified.
        for side in [3000., 1000., 170.] {
            assert!(draw(true, side)? == draw(false, side)?, "{size:?}, {side}");
        }
    }
    Ok(())
}

#[test]
fn removing_a_tile_frees_its_space_for_reuse() -> Result<()> {
    let renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let size = device_size(300, 300);

    // The first texture has a different size in each backend. It is full once a tile lands in
    // another one, which goes away with that tile.
    let mut tiles = vec![insert_blank_image(&*atlas, 1, size)?];
    while tiles[tiles.len() - 1].texture_id == tiles[0].texture_id {
        tiles.push(insert_blank_image(&*atlas, tiles.len() + 1, size)?);
    }
    atlas.remove(&image_key(tiles.len()));

    atlas.remove(&image_key(1));
    let replacement = insert_blank_image(&*atlas, tiles.len() + 1, size)?;
    assert_eq!(
        (replacement.texture_id, replacement.bounds),
        (tiles[0].texture_id, tiles[0].bounds)
    );
    Ok(())
}

#[test]
fn removing_a_missing_tile_does_nothing() -> Result<()> {
    let renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    atlas.remove(&image_key(1));

    let tile = insert_blank_image(&*atlas, 1, device_size(4, 4))?;
    atlas.remove(&image_key(2));
    assert_eq!(insert_blank_image(&*atlas, 1, device_size(4, 4))?, tile);
    Ok(())
}

#[test]
fn tiles_too_wide_for_a_shared_texture_get_their_own() -> Result<()> {
    let renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let wide_size = device_size(1400, 300);

    let wide = insert_blank_image(&*atlas, 1, wide_size)?;
    let small = insert_blank_image(&*atlas, 2, device_size(32, 32))?;
    assert_ne!(wide.texture_id, small.texture_id);
    assert_eq!(wide.bounds.size, wide_size);
    Ok(())
}

/// Removing many tiny tiles and adding another never hands out the place of a tile that is
/// still in the atlas.
#[test]
fn tiny_tile_churn_does_not_overlap_a_live_tile() -> Result<()> {
    let renderer = headless_renderer()?;
    let atlas = renderer.sprite_atlas();
    let total = 65_535;

    let tiny = device_size(1, 1);
    let mut keeper = None;
    for id in 1..=total {
        keeper = Some(insert_image(&*atlas, id, tiny, &bgra(BLACK))?);
    }
    let keeper = keeper.context("no tiles were added")?;
    for id in 1..total {
        atlas.remove(&image_key(id));
    }
    let replacement = insert_image(&*atlas, total + 1, tiny, &bgra(RED))?;
    assert_ne!(
        (replacement.texture_id, replacement.bounds.origin),
        (keeper.texture_id, keeper.bounds.origin)
    );

    let mono_size = device_size(1, 8);
    let mono_bytes = [255; 8];
    let svg_key = |name: String| {
        AtlasKey::Svg(RenderSvgParams {
            path: SharedString::from(name),
            size: mono_size,
        })
    };
    let insert_svg = |name: String| -> Result<AtlasTile> {
        atlas
            .get_or_insert_with(svg_key(name), &mut || {
                Ok(Some((mono_size, Cow::Borrowed(&mono_bytes))))
            })?
            .context("the glyph wasn't added to the atlas")
    };
    let mut keeper = None;
    for index in 0..total {
        keeper = Some(insert_svg(format!("g{index}"))?);
    }
    let keeper = keeper.context("no glyphs were added")?;
    for index in 0..total - 1 {
        atlas.remove(&svg_key(format!("g{index}")));
    }
    let replacement = insert_svg("replacement".to_string())?;
    assert_ne!(
        (replacement.texture_id, replacement.bounds.origin),
        (keeper.texture_id, keeper.bounds.origin)
    );
    Ok(())
}

/// Metal doesn't build effects in the background, so it has no generated shaders.
#[cfg(not(target_os = "macos"))]
mod generated_shaders {
    use super::*;
    use gpui::{
        BackdropEffect, EffectFormat, EffectProgram, EffectState, EffectStep, PaintCustom,
        test_effects::{generated, generated_fill, generated_image, green_image, image_over},
    };
    use std::rc::Rc;

    const SIZE: [u32; 2] = [64, 64];

    /// `effect` over a red frame.
    fn scene_of(effect: BackdropEffect) -> Scene {
        let red = solid_quad(0., 0., 64., 64., gpui::red());
        let clip = red.content_mask;
        let mut scene = Scene::default();
        scene.insert_primitive(red);
        scene.insert_primitive(PaintCustom::backdrop_effect(Rc::new(effect), clip));
        scene.finish();
        scene
    }

    /// Builds what `effect` lacks and returns the state after that.
    fn built(renderer: &dyn PlatformHeadlessRenderer, effect: &BackdropEffect) -> EffectState {
        if let (_, Some(build)) = renderer.prepare_backdrop_effect(effect) {
            build();
        }
        let (state, build) = renderer.prepare_backdrop_effect(effect);
        assert!(build.is_none());
        state
    }

    #[test]
    fn each_instance_is_drawn_once_the_shader_is_ready() -> Result<()> {
        let mut renderer = headless_renderer()?;
        let program = generated("color");
        let effect = |instances| generated_fill(&program, instances, SIZE);
        let (state, build) = renderer.prepare_backdrop_effect(&effect(0..2));
        assert_eq!(state, EffectState::Building);
        assert!(build.is_some());
        build.context("nothing to build")?();
        for (instances, left, right) in [
            (0..1, GREEN, RED),
            (0..2, GREEN, GREEN),
            (1..2, RED, GREEN),
            (0..0, RED, RED),
        ] {
            assert_eq!(
                built(&*renderer, &effect(instances.clone())),
                EffectState::Ready
            );
            let scene = scene_of(effect(instances));
            let image = renderer.render_scene_to_image(&scene, device_size(64, 64))?;
            assert_pixel(&image, 16, 32, left);
            assert_pixel(&image, 48, 32, right);
        }
        Ok(())
    }

    #[test]
    fn one_that_is_not_valid_only_fails_its_effect() -> Result<()> {
        let mut renderer = headless_renderer()?;
        let valid = &generated("color").source;
        let unwritten = "fn fragment(@location(0) unwritten: vec2f)";
        for source in [
            generated("missing").source.clone(),
            valid.replace("fn fragment()", unwritten),
        ] {
            assert_ne!(source, *valid);
            let program = Arc::new(EffectProgram {
                label: "generated".into(),
                source,
            });
            let broken = generated_fill(&program, 0..1, SIZE);
            let EffectState::Failed(reason) = built(&*renderer, &broken) else {
                anyhow::bail!("a broken shader isn't refused");
            };
            assert!(reason.starts_with("generated: "), "{reason}");
            let image = renderer.render_scene_to_image(&scene_of(broken), device_size(64, 64))?;
            assert_pixel(&image, 16, 32, RED);
        }

        // A step that no renderer accepts fails without a build.
        let mut without_area = generated_fill(&generated("color"), 0..1, SIZE);
        if let [EffectStep::Program { area, .. }] = without_area.steps.as_mut_slice() {
            *area = None;
        }
        let (state, build) = renderer.prepare_backdrop_effect(&without_area);
        assert!(matches!(state, EffectState::Failed(_)), "{state:?}");
        assert!(build.is_none());
        Ok(())
    }

    #[test]
    fn an_effect_is_ready_with_the_shaders_of_its_images() -> Result<()> {
        let mut renderer = headless_renderer()?;
        let everywhere = [0., 0., 64., 64.];
        let image = generated_image(&generated("color"), 0..2, EffectFormat::Rgba16Float);
        let effect = image_over(image, everywhere, SIZE);
        // The draw over the frame is there already, so that only the image lacks something.
        let drawn = image_over(green_image(), everywhere, SIZE);
        assert_eq!(built(&*renderer, &drawn), EffectState::Ready);
        let (state, build) = renderer.prepare_backdrop_effect(&effect);
        assert_eq!(state, EffectState::Building);
        build.context("nothing to build")?();
        assert_eq!(built(&*renderer, &effect), EffectState::Ready);
        let image = renderer.render_scene_to_image(&scene_of(effect), device_size(64, 64))?;
        assert_pixel(&image, 32, 32, GREEN);
        Ok(())
    }
}

fn device_size(width: i32, height: i32) -> Size<DevicePixels> {
    Size {
        width: DevicePixels(width),
        height: DevicePixels(height),
    }
}

fn solid_quad(x: f32, y: f32, width: f32, height: f32, color: Hsla) -> Quad {
    let bounds = Bounds {
        origin: Point {
            x: x.into(),
            y: y.into(),
        },
        size: Size {
            width: width.into(),
            height: height.into(),
        },
    };
    Quad {
        order: 0,
        border_style: BorderStyle::Solid,
        corner_curve: Default::default(),
        bounds,
        content_mask: ContentMask { bounds },
        background: color.into(),
        border_color: color,
        corner_radii: Corners::default(),
        border_widths: Edges::default(),
    }
}

/// An underline in a square `side` pixels wide whose top left corner is at (`x`, 0). Its stroke is
/// as thick as the square, which fits one period of a wave, so both kinds cover the center.
fn underline(x: f32, side: f32, wavy: bool, color: Hsla) -> Underline {
    let bounds = Bounds {
        origin: Point::new(ScaledPixels(x), ScaledPixels(0.)),
        size: Size::new(ScaledPixels(side), ScaledPixels(side)),
    };
    Underline {
        order: 0,
        wave_thickness: ScaledPixels(side),
        bounds,
        content_mask: ContentMask { bounds },
        color,
        thickness: ScaledPixels(side),
        wavy: wavy.into(),
    }
}

/// A scene drawing `tile` as a square `side` pixels wide at the origin.
fn sprite_scene(tile: AtlasTile, side: f32) -> Scene {
    let mut scene = Scene::default();
    scene.insert_primitive(square_sprite(tile, side));
    scene.finish();
    scene
}

fn square_sprite(tile: AtlasTile, side: f32) -> PolychromeSprite {
    let bounds = Bounds {
        origin: Point::default(),
        size: Size {
            width: ScaledPixels(side),
            height: ScaledPixels(side),
        },
    };
    PolychromeSprite {
        order: 0,
        corner_curve: Default::default(),
        pad: 0,
        tile,
        grayscale: false.into(),
        opacity: 1.0,
        bounds,
        content_mask: ContentMask { bounds },
        corner_radii: Corners::default(),
    }
}

/// The bytes the atlas takes for an RGBA pixel.
fn bgra([red, green, blue, alpha]: [u8; 4]) -> [u8; 4] {
    [blue, green, red, alpha]
}

fn image_key(id: usize) -> AtlasKey {
    AtlasKey::Image(RenderImageParams {
        image_id: ImageId(id),
        frame_index: 0,
    })
}

fn insert_image(
    atlas: &dyn PlatformAtlas,
    id: usize,
    size: Size<DevicePixels>,
    bytes: &[u8],
) -> Result<AtlasTile> {
    atlas
        .get_or_insert_with(image_key(id), &mut || {
            Ok(Some((size, Cow::Borrowed(bytes))))
        })?
        .context("the image wasn't added to the atlas")
}

/// Adds a monochrome tile of one coverage byte per pixel, as an SVG icon would be.
fn insert_svg(
    atlas: &dyn PlatformAtlas,
    path: &'static str,
    size: Size<DevicePixels>,
    coverage: &[u8],
) -> Result<AtlasTile> {
    let key = AtlasKey::Svg(RenderSvgParams {
        path: SharedString::from(path),
        size,
    });
    atlas
        .get_or_insert_with(key, &mut || Ok(Some((size, Cow::Borrowed(coverage)))))?
        .context("the SVG wasn't added to the atlas")
}

fn insert_blank_image(
    atlas: &dyn PlatformAtlas,
    id: usize,
    size: Size<DevicePixels>,
) -> Result<AtlasTile> {
    let bytes = vec![0; size.width.0 as usize * size.height.0 as usize * 4];
    insert_image(atlas, id, size, &bytes)
}

fn rgba_pixel(image: &gpui::BgraImage, x: usize, y: usize) -> [u8; 4] {
    let [blue, green, red, alpha] = image.pixels()[y * usize::from(image.size().width) + x];
    [red, green, blue, alpha]
}

#[track_caller]
fn assert_pixel(image: &gpui::BgraImage, x: usize, y: usize, expected: [u8; 4]) {
    let actual = rgba_pixel(image, x, y);
    assert!(
        colors_match(actual, expected),
        "pixel ({x}, {y}) was {actual:?}, expected {expected:?}"
    );
}

#[test]
fn renderers_draw_backdrop_effects() -> Result<()> {
    assert!(headless_renderer()?.supports_backdrop_effects());
    Ok(())
}

mod backdrop_effects {
    use super::*;
    use gpui::{BackdropEffect, PaintCustom, test_effects};
    use std::rc::Rc;

    const SIZE: [u32; 2] = [64, 64];
    const CYAN: [u8; 4] = [0, 255, 255, 255];

    fn whole_frame() -> ContentMask<ScaledPixels> {
        clip(0., 0., 64., 64.)
    }

    fn clip(x: f32, y: f32, width: f32, height: f32) -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: solid_quad(x, y, width, height, gpui::black()).bounds,
        }
    }

    fn paint(scene: &mut Scene, effect: BackdropEffect, clip: ContentMask<ScaledPixels>) {
        scene.insert_primitive(PaintCustom::backdrop_effect(Rc::new(effect), clip));
    }

    fn render(scene: &mut Scene) -> Result<BgraImage> {
        scene.finish();
        headless_renderer()?.render_scene_to_image(scene, device_size(64, 64))
    }

    /// Red below the effect, opaque green above it.
    fn order_scene(scene: &mut Scene) {
        scene.insert_primitive(solid_quad(0., 0., 64., 64., gpui::red()));
        paint(
            scene,
            test_effects::inversion([8., 8., 48., 48.], SIZE),
            whole_frame(),
        );
        scene.insert_primitive(solid_quad(24., 24., 16., 16., gpui::rgb(0x00ff00).into()));
    }

    #[test]
    fn an_effect_sees_what_was_painted_before_it_and_nothing_after() -> Result<()> {
        let mut scene = Scene::default();
        order_scene(&mut scene);
        let image = render(&mut scene)?;
        assert_pixel(&image, 2, 2, RED);
        assert_pixel(&image, 12, 12, CYAN);
        assert_pixel(&image, 32, 32, GREEN);
        Ok(())
    }

    #[test]
    fn an_effect_keeps_its_place_inside_a_layer() -> Result<()> {
        let mut scene = Scene::default();
        scene.push_layer();
        order_scene(&mut scene);
        scene.pop_layer();
        let image = render(&mut scene)?;
        assert_pixel(&image, 12, 12, CYAN);
        assert_pixel(&image, 32, 32, GREEN);
        Ok(())
    }

    #[test]
    fn overlapping_effects_see_each_other() -> Result<()> {
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., 64., 64., gpui::red()));
        for area in [[0., 0., 40., 40.], [20., 20., 40., 40.]] {
            paint(
                &mut scene,
                test_effects::inversion(area, SIZE),
                whole_frame(),
            );
        }
        let image = render(&mut scene)?;
        assert_pixel(&image, 10, 10, CYAN);
        assert_pixel(&image, 30, 30, RED);
        assert_pixel(&image, 50, 50, CYAN);
        Ok(())
    }

    #[test]
    fn a_kept_image_holds_the_frame_of_the_effect_that_wrote_it() -> Result<()> {
        let mut renderer = headless_renderer()?;
        let kept = test_effects::kept_image(SIZE);
        for (color, inverted) in [(gpui::red(), CYAN), (gpui::blue(), [255, 255, 0, 255])] {
            let mut scene = Scene::default();
            scene.insert_primitive(solid_quad(0., 0., 64., 64., color));
            paint(&mut scene, test_effects::keep(kept.clone()), whole_frame());
            scene.insert_primitive(solid_quad(0., 0., 64., 64., gpui::rgb(0x00ff00).into()));
            paint(
                &mut scene,
                test_effects::image_over(kept.clone(), [32., 0., 32., 64.], SIZE),
                whole_frame(),
            );
            scene.finish();
            let image = renderer.render_scene_to_image(&scene, device_size(64, 64))?;
            assert_pixel(&image, 16, 32, GREEN);
            assert_pixel(&image, 48, 32, inverted);
        }
        Ok(())
    }

    #[test]
    fn an_effect_draws_only_inside_its_clip() -> Result<()> {
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::inversion([8., 8., 48., 48.], SIZE),
            clip(0., 0., 32., 64.),
        );
        let image = render(&mut scene)?;
        assert_pixel(&image, 31, 32, CYAN);
        assert_pixel(&image, 32, 32, RED);
        assert_pixel(&image, 7, 32, RED);
        Ok(())
    }

    #[test]
    fn a_clipped_effect_step_leaves_no_strip_at_a_fractional_edge() -> Result<()> {
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., 64., 64., gpui::red()));
        let mut effect = test_effects::inversion([8., 8., 8., 48.], SIZE);
        effect.bounds = whole_frame().bounds;
        effect
            .steps
            .extend(test_effects::inversion([32.25, 8., 16., 48.], SIZE).steps);
        paint(&mut scene, effect, clip(0., 0., 16., 64.));

        let image = render(&mut scene)?;
        assert_pixel(&image, 12, 32, CYAN);
        assert_pixel(&image, 32, 32, RED);
        Ok(())
    }

    #[test]
    fn an_effect_runs_compute_steps_and_keeps_images() -> Result<()> {
        let mut scene = Scene::default();
        scene.insert_primitive(solid_quad(0., 0., 64., 64., gpui::red()));
        paint(
            &mut scene,
            test_effects::channel_rotation([0., 0., 32., 64.], SIZE),
            whole_frame(),
        );
        let image = test_effects::green_image();
        paint(
            &mut scene,
            test_effects::image_over(image, [32., 0., 32., 64.], SIZE),
            whole_frame(),
        );
        scene.finish();
        let mut renderer = headless_renderer()?;
        for _ in 0..2 {
            let rendered = renderer.render_scene_to_image(&scene, device_size(64, 64))?;
            assert_pixel(&rendered, 16, 32, BLUE);
            assert_pixel(&rendered, 48, 32, GREEN);
        }
        Ok(())
    }

    #[test]
    fn a_scene_without_effects_is_unchanged_by_earlier_effects() -> Result<()> {
        let mut plain = Scene::default();
        plain.insert_primitive(solid_quad(0., 0., 64., 64., gpui::red()));
        plain.insert_primitive(solid_quad(24., 24., 16., 16., gpui::rgb(0x00ff00).into()));
        plain.finish();
        let mut with_effect = Scene::default();
        order_scene(&mut with_effect);
        with_effect.finish();

        let mut renderer = headless_renderer()?;
        let before = renderer.render_scene_to_image(&plain, device_size(64, 64))?;
        renderer.render_scene_to_image(&with_effect, device_size(64, 64))?;
        let after = renderer.render_scene_to_image(&plain, device_size(64, 64))?;
        assert_eq!(before, after);
        assert_pixel(&after, 12, 12, RED);
        Ok(())
    }
}
