//! Properties of the scene catalog's rendering that hold on every platform without a reference
//! image: rendering is repeatable, translating a scene translates its pixels, cached views paint
//! like uncached ones, and filling the sprite atlas doesn't change what is drawn after it.
//!
//! On a mismatch, the two images and a difference image are written to the test's temporary
//! directory, which the failure message names.

use std::{borrow::Cow, path::PathBuf};

use anyhow::Result;
use gpui::{
    AppContext as _, Context, Font, FontFallbacks, IntoElement, Render, StrikethroughStyle,
    Styled as _, TestAppContext, TextAlign, TextRun, UnderlineStyle, Window, black, canvas, font,
    point, px, size,
};
use gpui_visual_tests::{
    Backdrop, RenderOptions, ScaleFactor, SceneRenderer, SceneSpec, Variant, ViewCaching,
    atlas_filler, catalog,
    compare::{ChannelTolerance, Comparison, PixelDifference, compare_images},
};
use image::RgbaImage;

/// How much a channel may differ between a scene and the same scene translated. Gradient
/// dithering depends on a pixel's position in the window, and path rasterization on the
/// precision of the path's coordinates, so both change slightly when a scene moves.
const TRANSLATION_TOLERANCE: u8 = 2;

const VARIANT: Variant = Variant {
    scale: ScaleFactor(1.5),
    backdrop: Backdrop::Light,
};

#[test]
fn rendering_a_scene_twice_gives_identical_images() -> Result<()> {
    let mut renderer = SceneRenderer::new()?;
    let mut mismatches = Vec::new();
    for scene in catalog() {
        let first = renderer.render(&scene, VARIANT)?;
        let second = renderer.render(&scene, VARIANT)?;
        for (first, second) in first.iter().zip(&second) {
            mismatches.extend(compare(
                &first.file_stem,
                "again",
                &first.image,
                &second.image,
                0,
            ));
        }
    }
    report(mismatches)
}

#[test]
fn translating_a_scene_translates_its_pixels() -> Result<()> {
    let mut renderer = SceneRenderer::new()?;
    let mut mismatches = Vec::new();
    // Four logical pixels are a whole number of device pixels at every scale factor, so the
    // translation doesn't change how anything is snapped to the pixel grid.
    let offset = point(px(4.), px(4.));
    for scale in [
        ScaleFactor(1.),
        ScaleFactor(1.25),
        ScaleFactor(1.5),
        ScaleFactor(2.),
    ] {
        let variant = Variant {
            scale,
            backdrop: Backdrop::Light,
        };
        let device_offset = (4. * scale.0) as u32;
        for scene in catalog() {
            let placed = renderer.render(&scene, variant)?;
            let translated = renderer.render_with(
                &scene,
                variant,
                RenderOptions {
                    offset,
                    caching: ViewCaching::Uncached,
                },
            )?;
            for (placed, translated) in placed.iter().zip(&translated) {
                let (width, height) = placed.image.dimensions();
                let translated = image::imageops::crop_imm(
                    &translated.image,
                    device_offset,
                    device_offset,
                    width,
                    height,
                )
                .to_image();
                mismatches.extend(compare(
                    &placed.file_stem,
                    "translated",
                    &placed.image,
                    &translated,
                    TRANSLATION_TOLERANCE,
                ));
            }
        }
    }
    report(mismatches)
}

#[test]
fn cached_views_paint_like_uncached_views() -> Result<()> {
    let mut renderer = SceneRenderer::new()?;
    let mut mismatches = Vec::new();
    for scene in catalog() {
        let uncached = renderer.render(&scene, VARIANT)?;
        let cached = renderer.render_with(
            &scene,
            VARIANT,
            RenderOptions {
                offset: point(px(0.), px(0.)),
                caching: ViewCaching::Cached,
            },
        )?;
        for (uncached, cached) in uncached.iter().zip(&cached) {
            mismatches.extend(compare(
                &uncached.file_stem,
                "cached",
                &uncached.image,
                &cached.image,
                0,
            ));
        }
    }
    report(mismatches)
}

#[test]
fn filling_the_atlas_does_not_change_later_frames() -> Result<()> {
    let mut renderer = SceneRenderer::new()?;
    let mut mismatches = Vec::new();
    let scenes = catalog();
    let fillers = [atlas_filler(0), atlas_filler(1), atlas_filler(2)];
    for name in ["sprites", "text_shaping", "kitchen_sink"] {
        let scene = find(&scenes, name);
        let sequence = [scene, &fillers[0], &fillers[1], &fillers[2], scene];
        let images = renderer.render_in_sequence(&sequence, VARIANT)?;
        let (Some(before), Some(after)) = (images.first(), images.last()) else {
            anyhow::bail!("render_in_sequence returned no images for {name}");
        };
        mismatches.extend(compare(name, "after_filling_atlas", before, after, 0));
    }
    report(mismatches)
}

struct DecoratedText {
    runs: Vec<TextRun>,
    wrapped: bool,
}

impl Render for DecoratedText {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let runs = self.runs.clone();
        let wrapped = self.wrapped;
        canvas(
            |_, _, _| {},
            move |_, _, window, cx| {
                let origin = point(px(6.4), px(5.));
                let line_height = px(32.);
                if wrapped {
                    let lines = window
                        .text_system()
                        .shape_text("AאבB".into(), px(24.), &runs, Some(px(90.)), None)
                        .unwrap();
                    assert_eq!(lines.len(), 1);
                    lines[0]
                        .paint(origin, line_height, TextAlign::Left, None, window, cx)
                        .unwrap();
                } else {
                    let line = window
                        .text_system()
                        .shape_line("AאבB".into(), px(24.), &runs, None);
                    line.paint(origin, line_height, TextAlign::Left, None, window, cx)
                        .unwrap();
                }
            },
        )
        .size_full()
    }
}

#[test]
fn mixed_script_decorations_match_across_background_run_boundaries() -> Result<()> {
    let mut cx = TestAppContext::builder()
        .with_text_system(gpui_platform::current_text_system())
        .with_renderer_factory(gpui_platform::current_headless_renderer)
        .build();
    cx.text_system().add_fonts(vec![
        Cow::Borrowed(include_bytes!(
            "../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"
        )),
        Cow::Borrowed(include_bytes!("../fonts/noto/NotoSansHebrew-Regular.ttf")),
    ])?;
    let style = TextRun {
        len: "AאבB".len(),
        font: Font {
            fallbacks: Some(FontFallbacks::from_fonts(vec!["Noto Sans Hebrew".into()])),
            ..font("IBM Plex Sans")
        },
        color: black(),
        underline: Some(UnderlineStyle {
            thickness: px(1.3),
            wavy: true,
            color: Some(gpui::rgb(0x0055ff).into()),
        }),
        strikethrough: Some(StrikethroughStyle {
            thickness: px(1.3),
            color: Some(gpui::red()),
        }),
        background_color: None,
    };
    let window = cx.open_headless_window(size(px(100.), px(42.)), |_, cx| {
        cx.new(|_| DecoratedText {
            runs: vec![style.clone()],
            wrapped: false,
        })
    })?;
    let split = [
        TextRun {
            len: "A".len(),
            background_color: Some(gpui::red()),
            ..style.clone()
        },
        TextRun {
            len: "א".len(),
            background_color: Some(gpui::rgb(0x0055ff).into()),
            ..style.clone()
        },
        TextRun {
            len: "בB".len(),
            ..style.clone()
        },
    ];

    for scale in [1., 1.25, 1.5, 2.] {
        cx.platform()
            .window(window.into())
            .unwrap()
            .simulate_scale_factor_change(scale);
        let mut render = |runs: Vec<TextRun>, wrapped| {
            window.update(&mut cx, |view, _, cx| {
                view.runs = runs;
                view.wrapped = wrapped;
                cx.notify();
            })?;
            cx.update_window(window.into(), |_, window, cx| {
                assert_eq!(window.scale_factor(), scale);
                window.draw(cx).clear(cx);
                window
                    .painted_underlines()
                    .into_iter()
                    .map(|stroke| {
                        (
                            stroke.order,
                            stroke.wave_thickness,
                            stroke.bounds,
                            stroke.content_mask,
                            stroke.color,
                            stroke.thickness,
                            stroke.wavy,
                        )
                    })
                    .collect::<Vec<_>>()
            })
        };
        for wrapped in [false, true] {
            let whole_strokes = render(vec![style.clone()], wrapped)?;
            let split_strokes = render(split.to_vec(), wrapped)?;
            assert_eq!(
                whole_strokes.len(),
                2,
                "reference at {scale}x, wrapped={wrapped}"
            );
            assert_eq!(
                split_strokes, whole_strokes,
                "primitives at {scale}x, wrapped={wrapped}"
            );
        }
    }
    Ok(())
}

fn find<'a>(scenes: &'a [SceneSpec], name: &str) -> &'a SceneSpec {
    scenes
        .iter()
        .find(|scene| scene.name.as_ref() == name)
        .unwrap_or_else(|| panic!("the catalog has no scene named {name}"))
}

/// How two images that should be identical differ.
struct Mismatch {
    name: String,
    differing_pixels: u64,
    max_channel_difference: u8,
    saved_to: PathBuf,
}

/// Compares `expected` with `actual`, allowing each channel to differ by `tolerance`, and on a
/// larger difference saves both and a difference image.
fn compare(
    name: &str,
    actual_label: &str,
    expected: &RgbaImage,
    actual: &RgbaImage,
    tolerance: u8,
) -> Option<Mismatch> {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("visual_invariants");
    let saved_to = directory.join(format!("{name}.{actual_label}"));
    if expected.dimensions() != actual.dimensions() {
        save(&saved_to, expected, actual, None);
        return Some(Mismatch {
            name: format!(
                "{name} ({actual_label}): size {:?} instead of {:?}",
                actual.dimensions(),
                expected.dimensions()
            ),
            differing_pixels: u64::MAX,
            max_channel_difference: u8::MAX,
            saved_to,
        });
    }
    if expected
        .as_raw()
        .iter()
        .zip(actual.as_raw())
        .all(|(&a, &b)| a.abs_diff(b) <= tolerance)
    {
        return None;
    }
    let difference = match compare_images(expected, actual, ChannelTolerance(tolerance)) {
        Comparison::DifferentSizes { .. } => unreachable!("the sizes were compared above"),
        Comparison::SameSize(difference) => difference,
    };
    let PixelDifference {
        differing_pixels,
        total_pixels: _,
        max_channel_difference,
        image: difference,
    } = difference;
    debug_assert_ne!(differing_pixels, 0);
    save(&saved_to, expected, actual, Some(&difference));
    Some(Mismatch {
        name: format!("{name} ({actual_label})"),
        differing_pixels,
        max_channel_difference,
        saved_to,
    })
}

fn save(
    stem: &std::path::Path,
    expected: &RgbaImage,
    actual: &RgbaImage,
    difference: Option<&RgbaImage>,
) {
    if let Some(directory) = stem.parent() {
        std::fs::create_dir_all(directory).ok();
    }
    let path = |suffix: &str| {
        let mut path = stem.as_os_str().to_owned();
        path.push(suffix);
        PathBuf::from(path)
    };
    expected.save(path(".expected.png")).ok();
    actual.save(path(".actual.png")).ok();
    if let Some(difference) = difference {
        difference.save(path(".difference.png")).ok();
    }
}

fn report(mismatches: Vec<Mismatch>) -> Result<()> {
    if mismatches.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = mismatches
        .iter()
        .map(
            |Mismatch {
                 name,
                 differing_pixels,
                 max_channel_difference,
                 saved_to,
             }| {
                format!(
                    "{name}: {differing_pixels} pixels differ, by up to {max_channel_difference}; \
                     see {}.*.png",
                    saved_to.display()
                )
            },
        )
        .collect();
    anyhow::bail!("{} images differ:\n{}", mismatches.len(), lines.join("\n"))
}
