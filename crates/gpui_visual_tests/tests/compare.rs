//! Tests of `compare_render_sets` on small render sets written for each test.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use gpui_visual_tests::{
    ImageEntry, Manifest, Platform,
    compare::{Finding, Report, Shares, Thresholds, compare_render_sets},
};
use image::{Rgba, RgbaImage};

const SIDE: u32 = 100;
const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
const BLACK: Rgba<u8> = Rgba([0, 0, 0, 255]);

/// A white image with the first `black_pixels` pixels, in row order, black.
fn image(black_pixels: u32) -> RgbaImage {
    RgbaImage::from_fn(SIDE, SIDE, |x, y| {
        if y * SIDE + x < black_pixels {
            BLACK
        } else {
            WHITE
        }
    })
}

/// A fresh directory for one test.
fn directory(test: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("visual_compare")
        .join(test);
    fs::remove_dir_all(&directory).ok();
    fs::create_dir_all(&directory).unwrap();
    directory
}

/// Writes a render set from `os` holding `images` into `directory/os`.
fn write_set(directory: &Path, os: &str, images: &[(&str, RgbaImage)]) {
    let directory = directory.join(os);
    fs::create_dir_all(&directory).unwrap();
    for (file, image) in images {
        image.save(directory.join(file)).unwrap();
    }
    Manifest {
        platform: Platform {
            os: os.into(),
            arch: "x86_64".into(),
            renderer: "test".into(),
            text_system: "test".into(),
        },
        commit: None,
        runner: None,
        scenes: Vec::new(),
        images: images
            .iter()
            .map(|(file, image)| ImageEntry {
                file: file.to_string(),
                scene: "scene".into(),
                frame: "default".into(),
                scale: 1.,
                backdrop: "light".into(),
                width: image.width(),
                height: image.height(),
            })
            .collect(),
    }
    .write(&directory)
    .unwrap();
}

fn compare(directory: &Path) -> Result<Report> {
    compare_render_sets(
        &directory.join("baseline"),
        &directory.join("current"),
        &directory.join("out"),
        Thresholds::default(),
    )
}

#[test]
fn identical_render_sets_pass() -> Result<()> {
    let directory = directory("identical");
    for set in ["baseline", "current"] {
        write_set(&directory.join(set), "linux", &[("a.png", image(10))]);
        write_set(&directory.join(set), "windows", &[("a.png", image(30))]);
    }
    let report = compare(&directory)?;
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert!(!report.failed());
    Ok(())
}

#[test]
fn a_changed_image_fails_and_saves_its_images() -> Result<()> {
    let directory = directory("changed");
    write_set(
        &directory.join("baseline"),
        "linux",
        &[("a.png", image(10))],
    );
    write_set(&directory.join("current"), "linux", &[("a.png", image(12))]);
    let report = compare(&directory)?;
    assert!(report.failed());
    let [
        Finding::ImageChanged {
            differing_pixels,
            images,
            ..
        },
    ] = report.findings.as_slice()
    else {
        panic!("expected one changed image, got {:?}", report.findings);
    };
    assert_eq!(*differing_pixels, 2);
    for image in images {
        assert!(directory.join("out").join(image).is_file(), "{image:?}");
    }
    Ok(())
}

#[test]
fn a_missing_platform_fails() -> Result<()> {
    let directory = directory("missing_platform");
    write_set(&directory.join("baseline"), "linux", &[("a.png", image(0))]);
    write_set(&directory.join("baseline"), "macos", &[("a.png", image(0))]);
    write_set(&directory.join("current"), "linux", &[("a.png", image(0))]);
    let report = compare(&directory)?;
    assert!(report.failed());
    assert!(matches!(
        report.findings.as_slice(),
        [Finding::PlatformMissing { .. }]
    ));
    Ok(())
}

#[test]
fn added_and_removed_images_only_inform() -> Result<()> {
    let directory = directory("added_removed");
    write_set(
        &directory.join("baseline"),
        "linux",
        &[("old.png", image(0))],
    );
    write_set(
        &directory.join("current"),
        "linux",
        &[("new.png", image(0))],
    );
    let report = compare(&directory)?;
    assert!(!report.failed(), "{:?}", report.findings);
    assert_eq!(report.findings.len(), 2);
    let markdown = report.to_markdown("");
    assert!(!markdown.contains("Nothing differs"), "{markdown}");
    Ok(())
}

#[test]
fn without_a_baseline_every_platform_is_new() -> Result<()> {
    let directory = directory("no_baseline");
    write_set(&directory.join("current"), "linux", &[("a.png", image(0))]);
    write_set(&directory.join("current"), "macos", &[("a.png", image(5))]);
    let report = compare(&directory)?;
    assert!(!report.failed());
    assert!(
        report
            .findings
            .iter()
            .all(|finding| matches!(finding, Finding::PlatformAdded { .. }))
    );
    Ok(())
}

#[test]
fn platforms_that_grow_apart_fail_and_ones_that_grow_together_inform() -> Result<()> {
    // 10,000 pixels, so the default margin of 0.1% is 10 pixels.
    let directory = directory("cross_platform");
    write_set(
        &directory.join("baseline"),
        "linux",
        &[("apart.png", image(0)), ("together.png", image(0))],
    );
    write_set(
        &directory.join("baseline"),
        "macos",
        &[("apart.png", image(100)), ("together.png", image(100))],
    );
    write_set(
        &directory.join("current"),
        "linux",
        &[("apart.png", image(0)), ("together.png", image(0))],
    );
    write_set(
        &directory.join("current"),
        "macos",
        &[("apart.png", image(200)), ("together.png", image(50))],
    );
    let report = compare(&directory)?;

    let diverged: Vec<&str> = report
        .findings
        .iter()
        .filter_map(|finding| match finding {
            Finding::PlatformsDiverged { file, .. } => Some(file.as_str()),
            _ => None,
        })
        .collect();
    let converged: Vec<&str> = report
        .findings
        .iter()
        .filter_map(|finding| match finding {
            Finding::PlatformsConverged { file, .. } => Some(file.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(diverged, ["apart.png"]);
    assert_eq!(converged, ["together.png"]);
    Ok(())
}

#[test]
fn cross_platform_differences_within_the_margin_pass() -> Result<()> {
    let directory = directory("cross_platform_margin");
    write_set(&directory.join("baseline"), "linux", &[("a.png", image(0))]);
    write_set(&directory.join("current"), "linux", &[("a.png", image(0))]);
    for (baseline, current) in [(100, 105), (90, 100), (100, 90)] {
        write_set(
            &directory.join("baseline"),
            "macos",
            &[("a.png", image(baseline))],
        );
        write_set(
            &directory.join("current"),
            "macos",
            &[("a.png", image(current))],
        );
        let report = compare(&directory)?;
        assert!(
            !report.findings.iter().any(|finding| matches!(
                finding,
                Finding::PlatformsDiverged { .. } | Finding::PlatformsConverged { .. }
            )),
            "{:?}",
            report.findings
        );
    }
    Ok(())
}

#[test]
fn every_image_of_a_platform_pair_records_its_shares() -> Result<()> {
    let directory = directory("platform_pairs");
    write_set(&directory.join("baseline"), "linux", &[("a.png", image(0))]);
    write_set(
        &directory.join("baseline"),
        "macos",
        &[("a.png", image(100))],
    );
    write_set(&directory.join("current"), "linux", &[("a.png", image(0))]);
    write_set(
        &directory.join("current"),
        "macos",
        &[("a.png", image(105))],
    );
    let report = compare(&directory)?;

    let [pair] = report.platform_pairs.as_slice() else {
        panic!("expected one pair: {:?}", report.platform_pairs);
    };
    assert_eq!(
        (pair.platforms.0.to_string(), pair.platforms.1.to_string()),
        ("linux".to_string(), "macos".to_string())
    );
    assert_eq!(
        pair.images.get("a.png"),
        Some(&Shares {
            baseline: 0.01,
            current: 0.0105,
        })
    );
    Ok(())
}

#[test]
fn the_json_report_marks_which_findings_fail() -> Result<()> {
    let directory = directory("json_failures");
    write_set(&directory.join("baseline"), "linux", &[("a.png", image(0))]);
    write_set(
        &directory.join("current"),
        "linux",
        &[("a.png", image(1)), ("b.png", image(0))],
    );
    let report = serde_json::to_value(compare(&directory)?)?;

    let findings: Vec<(&str, bool)> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| {
            (
                finding["kind"].as_str().unwrap(),
                finding["failure"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(findings, [("image_added", false), ("image_changed", true)]);
    Ok(())
}

#[test]
fn tolerance_and_difference_pixels_ignore_trailing_bytes() {
    use gpui_visual_tests::compare::{ChannelTolerance, Comparison, compare_images};
    let expected =
        RgbaImage::from_raw(2, 1, vec![12, 24, 36, 255, 0, 0, 0, 255, 0, 0, 0, 0]).unwrap();
    let actual = RgbaImage::from_raw(
        2,
        1,
        vec![14, 22, 36, 255, 1, 2, 3, 251, 255, 255, 255, 255],
    )
    .unwrap();
    let Comparison::SameSize(diff) = compare_images(&expected, &actual, ChannelTolerance(2)) else {
        panic!()
    };
    assert_eq!(
        (
            diff.total_pixels,
            diff.differing_pixels,
            diff.max_channel_difference
        ),
        (2, 1, 4)
    );
    assert_eq!(diff.image.as_raw(), &[6, 6, 6, 255, 255, 0, 255, 255]);
    let Comparison::SameSize(diff) = compare_images(&expected, &actual, ChannelTolerance(4)) else {
        panic!()
    };
    assert_eq!((diff.differing_pixels, diff.max_channel_difference), (0, 0));
    assert_eq!(diff.image.as_raw(), &[6, 6, 6, 255, 0, 0, 0, 255]);
}

#[test]
fn mixed_sets_keep_platform_and_pair_order() -> Result<()> {
    let dir = directory("mixed");
    for os in ["linux", "macos", "windows"] {
        for set in ["baseline", "current"] {
            let current = set == "current";
            let mut files = vec![
                (
                    "apart.png",
                    image(if current && os == "macos" { 100 } else { 0 }),
                ),
                (
                    "together.png",
                    image(if !current && os == "macos" { 100 } else { 0 }),
                ),
                (
                    "size.png",
                    if current && os == "linux" {
                        RgbaImage::new(1, 1)
                    } else {
                        image(0)
                    },
                ),
            ];
            if os == "linux" {
                files.push((if current { "new.png" } else { "old.png" }, image(0)));
                if current {
                    files[0].1.put_pixel(0, 0, Rgba([253, 255, 255, 255]));
                }
            }
            write_set(&dir.join(set), os, &files);
        }
    }
    let report = compare(&dir)?;
    let pairs: Vec<_> = report
        .platform_pairs
        .iter()
        .map(|pair| format!("{}-{}", pair.platforms.0, pair.platforms.1))
        .collect();
    assert_eq!(pairs, ["linux-macos", "linux-windows", "macos-windows"]);
    let rows: Vec<_> = report
        .findings
        .iter()
        .map(|finding| match finding {
            Finding::ImageRemoved { platform, file } => format!("-{platform}/{file}"),
            Finding::ImageAdded { platform, file } => format!("+{platform}/{file}"),
            Finding::ImageResized { platform, file, .. } => format!("resize {platform}/{file}"),
            Finding::ImageChanged { platform, file, .. } => format!("change {platform}/{file}"),
            Finding::PlatformsDiverged {
                platforms: (a, b),
                file,
                ..
            } => format!("up {a}-{b}/{file}"),
            Finding::PlatformsConverged {
                platforms: (a, b),
                file,
                ..
            } => format!("down {a}-{b}/{file}"),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        rows,
        [
            "-linux/old.png",
            "+linux/new.png",
            "resize linux/size.png",
            "change macos/apart.png",
            "change macos/together.png",
            "up linux-macos/apart.png",
            "up linux-macos/size.png",
            "down linux-macos/together.png",
            "up linux-windows/size.png",
            "up macos-windows/apart.png",
            "down macos-windows/together.png"
        ]
    );
    for folder in ["macos", "linux-macos"] {
        let diff =
            image::open(dir.join("out").join(folder).join("apart.difference.png"))?.into_rgba8();
        assert_eq!(diff.get_pixel(0, 0).0, [255, 0, 255, 255]);
        assert_eq!(diff.get_pixel(0, 1).0, [63, 63, 63, 255]);
    }
    let baseline =
        image::open(dir.join("out/linux-macos/apart.baseline-difference.png"))?.into_rgba8();
    assert_eq!(baseline.get_pixel(0, 0).0, [63, 63, 63, 255]);
    Ok(())
}
