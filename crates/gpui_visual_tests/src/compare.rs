//! Comparing rendered images: one image with another, and sets of images from several platforms
//! with a baseline.
//!
//! A *render set* is a directory of images and the [`Manifest`] `render_scenes` wrote for them.
//! [`compare_render_sets`] compares the render sets of several platforms with the baseline sets
//! of the same platforms in two ways:
//!
//! - Each platform's images with the same platform's baseline images. Rendering is
//!   deterministic, so any pixel that changed by more than [`Thresholds::same_platform`] fails.
//! - Each pair of platforms with each other. Platforms antialias text differently, so their
//!   images never match. Instead, the share of pixels that differ between the two platforms is
//!   compared with the same share in the baseline, and fails when it grew by more than
//!   [`Thresholds::cross_platform_margin`]: a change that made the platforms less alike.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Write as _},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use image::{ImageFormat, RgbaImage};
use serde::{Serialize, Serializer};

use crate::{Manifest, Platform, Runner};

/// How far apart two values of a color channel may be and still count as equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ChannelTolerance(pub u8);

/// How two images of the same size differ.
pub struct PixelDifference {
    /// Pixels in which some channel differs by more than the tolerance.
    pub differing_pixels: u64,
    pub total_pixels: u64,
    /// The largest difference of any channel among the differing pixels.
    pub max_channel_difference: u8,
    /// The differing pixels in magenta over a dimmed copy of the expected image.
    pub image: RgbaImage,
}

impl PixelDifference {
    /// The share of pixels that differ, from 0 to 1.
    pub fn share(&self) -> f64 {
        pixel_share(self.differing_pixels, self.total_pixels)
    }
}

fn pixel_share(differing_pixels: u64, total_pixels: u64) -> f64 {
    if total_pixels == 0 {
        return 0.;
    }
    differing_pixels as f64 / total_pixels as f64
}

/// The result of comparing two images.
pub enum Comparison {
    DifferentSizes {
        expected: (u32, u32),
        actual: (u32, u32),
    },
    SameSize(PixelDifference),
}

/// Compares `actual` with `expected` pixel by pixel.
pub fn compare_images(
    expected: &RgbaImage,
    actual: &RgbaImage,
    tolerance: ChannelTolerance,
) -> Comparison {
    if expected.dimensions() != actual.dimensions() {
        return Comparison::DifferentSizes {
            expected: expected.dimensions(),
            actual: actual.dimensions(),
        };
    }
    let mut image = RgbaImage::new(expected.width(), expected.height());
    let (differing_pixels, max_channel_difference) = compare_pixels(
        expected,
        actual,
        tolerance,
        Some(image.as_chunks_mut::<4>().0),
    );
    Comparison::SameSize(PixelDifference {
        differing_pixels,
        total_pixels: u64::from(expected.width()) * u64::from(expected.height()),
        max_channel_difference,
        image,
    })
}

fn dim([red, green, blue, _]: [u8; 4]) -> [u8; 4] {
    let gray = ((u16::from(red) + u16::from(green) + u16::from(blue)) / 12) as u8;
    [gray, gray, gray, 255]
}

#[inline]
fn compare_pixels(
    expected: &RgbaImage,
    actual: &RgbaImage,
    tolerance: ChannelTolerance,
    mut output: Option<&mut [[u8; 4]]>,
) -> (u64, u8) {
    let len = expected.width() as usize * expected.height() as usize * 4;
    let expected = expected.as_raw()[..len].as_chunks::<4>().0;
    let actual = actual.as_raw()[..len].as_chunks::<4>().0;
    if expected == actual {
        if let Some(output) = output {
            for (pixel, difference) in expected.iter().zip(output) {
                *difference = dim(*pixel);
            }
        }
        return (0, 0);
    }

    let mut count = 0;
    let mut max = 0;
    for (index, (a, b)) in expected.iter().zip(actual).enumerate() {
        let delta = a[0]
            .abs_diff(b[0])
            .max(a[1].abs_diff(b[1]))
            .max(a[2].abs_diff(b[2]))
            .max(a[3].abs_diff(b[3]));
        let changed = delta > tolerance.0;
        if changed {
            count += 1;
            max = max.max(delta);
        }
        if let Some(output) = &mut output {
            output[index] = if changed { [255, 0, 255, 255] } else { dim(*a) };
        }
    }
    (count, max)
}

/// The limits [`compare_render_sets`] applies.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Thresholds {
    /// How much a channel may change from the same platform's baseline.
    pub same_platform: ChannelTolerance,
    /// How much a channel may differ between two platforms before the pixel counts as different.
    pub cross_platform: ChannelTolerance,
    /// How much the share of pixels that differ between two platforms may grow from the
    /// baseline's share, as a fraction of the image.
    pub cross_platform_margin: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            same_platform: ChannelTolerance(2),
            cross_platform: ChannelTolerance(32),
            cross_platform_margin: 0.001,
        }
    }
}

/// The operating system a render set comes from, as its manifest names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct PlatformName(String);

impl fmt::Display for PlatformName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A directory of images rendered on one platform, with their manifest.
struct RenderSet {
    directory: PathBuf,
    manifest: Manifest,
}

impl RenderSet {
    fn files(&self) -> BTreeSet<&str> {
        self.manifest
            .images
            .iter()
            .map(|image| image.file.as_str())
            .collect()
    }

    fn summary(&self) -> SetSummary {
        let Manifest {
            platform,
            commit,
            runner,
            scenes: _,
            images: _,
        } = &self.manifest;
        SetSummary {
            platform: platform.clone(),
            commit: commit.clone(),
            runner: runner.clone(),
        }
    }
}

/// One file on one platform. Identical files share the decoded baseline.
struct Images {
    baseline: RgbaImage,
    current: Option<RgbaImage>,
}

impl Images {
    fn read(baseline: &RenderSet, current: &RenderSet, file: &str) -> Result<Self> {
        let baseline = baseline.directory.join(file);
        let current = current.directory.join(file);
        if ImageFormat::from_path(&baseline).ok() != Some(ImageFormat::Png) {
            let open = |path: &Path| {
                image::open(path)
                    .map(|image| image.into_rgba8())
                    .with_context(|| format!("reading {}", path.display()))
            };
            return Ok(Self {
                baseline: open(&baseline)?,
                current: Some(open(&current)?),
            });
        }
        let read =
            |path: &Path| fs::read(path).with_context(|| format!("reading {}", path.display()));
        let decode = |path: &Path, bytes: &[u8]| {
            image::load_from_memory_with_format(bytes, ImageFormat::Png)
                .map(|image| image.into_rgba8())
                .with_context(|| format!("reading {}", path.display()))
        };
        let bytes = read(&baseline)?;
        let baseline = decode(&baseline, &bytes)?;
        let next = read(&current)?;
        let current = (next != bytes)
            .then(|| decode(&current, &next))
            .transpose()?;
        Ok(Self { baseline, current })
    }

    fn current(&self) -> &RgbaImage {
        self.current.as_ref().unwrap_or(&self.baseline)
    }
}

/// Reads the render sets in the directories directly below `directory`, by platform. A missing
/// `directory` has none.
fn read_render_sets(directory: &Path) -> Result<BTreeMap<PlatformName, RenderSet>> {
    let mut sets = BTreeMap::new();
    if !directory.exists() {
        return Ok(sets);
    }
    let entries =
        fs::read_dir(directory).with_context(|| format!("listing {}", directory.display()))?;
    for entry in entries {
        let path = entry?.path();
        if !path.join(crate::MANIFEST_FILE).is_file() {
            continue;
        }
        let manifest = Manifest::read(&path)?;
        let name = PlatformName(manifest.platform.os.clone());
        let set = RenderSet {
            directory: path,
            manifest,
        };
        if let Some(other) = sets.insert(name.clone(), set) {
            bail!(
                "{} holds two render sets from {name}, one in {}",
                directory.display(),
                other.directory.display()
            );
        }
    }
    Ok(sets)
}

/// Where a render set came from.
#[derive(Debug, Clone, Serialize)]
pub struct SetSummary {
    pub platform: Platform,
    pub commit: Option<String>,
    pub runner: Option<Runner>,
}

/// One result of [`compare_render_sets`]. Image paths are relative to the output directory.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    /// The baseline has images from a platform that has none now.
    PlatformMissing { platform: PlatformName },
    /// A platform has images now that the baseline has none from.
    PlatformAdded { platform: PlatformName },
    /// An image changed on one platform.
    ImageChanged {
        platform: PlatformName,
        file: String,
        differing_pixels: u64,
        max_channel_difference: u8,
        images: Vec<PathBuf>,
    },
    /// An image has a different size on one platform than in the baseline.
    ImageResized {
        platform: PlatformName,
        file: String,
        baseline: (u32, u32),
        current: (u32, u32),
        images: Vec<PathBuf>,
    },
    /// A platform has an image the baseline doesn't, such as from a new scene.
    ImageAdded {
        platform: PlatformName,
        file: String,
    },
    /// The baseline has an image that a platform no longer renders.
    ImageRemoved {
        platform: PlatformName,
        file: String,
    },
    /// Two platforms' images differ in more pixels than in the baseline.
    PlatformsDiverged {
        platforms: (PlatformName, PlatformName),
        file: String,
        baseline_share: f64,
        current_share: f64,
        images: Vec<PathBuf>,
    },
    /// Two platforms' images differ in fewer pixels than in the baseline.
    PlatformsConverged {
        platforms: (PlatformName, PlatformName),
        file: String,
        baseline_share: f64,
        current_share: f64,
    },
}

impl Finding {
    /// Whether the finding fails the comparison, rather than only being reported.
    pub fn is_failure(&self) -> bool {
        match self {
            Finding::PlatformMissing { .. }
            | Finding::ImageChanged { .. }
            | Finding::ImageResized { .. }
            | Finding::PlatformsDiverged { .. } => true,
            Finding::PlatformAdded { .. }
            | Finding::ImageAdded { .. }
            | Finding::ImageRemoved { .. }
            | Finding::PlatformsConverged { .. } => false,
        }
    }

    /// The platforms, the image and what happened to it, for a table row.
    fn columns(&self) -> (String, String, String) {
        let percent = |share: f64| format!("{:.2}%", share * 100.);
        match self {
            Finding::PlatformMissing { platform } => {
                (platform.to_string(), String::new(), "no images".into())
            }
            Finding::PlatformAdded { platform } => (
                platform.to_string(),
                String::new(),
                "not in the baseline".into(),
            ),
            Finding::ImageChanged {
                platform,
                file,
                differing_pixels,
                max_channel_difference,
                images: _,
            } => (
                platform.to_string(),
                file.clone(),
                format!(
                    "{} changed, by up to {max_channel_difference}",
                    counted(*differing_pixels, "pixel")
                ),
            ),
            Finding::ImageResized {
                platform,
                file,
                baseline,
                current,
                images: _,
            } => (
                platform.to_string(),
                file.clone(),
                format!(
                    "{}×{} instead of {}×{}",
                    current.0, current.1, baseline.0, baseline.1
                ),
            ),
            Finding::ImageAdded { platform, file } => {
                (platform.to_string(), file.clone(), "new".into())
            }
            Finding::ImageRemoved { platform, file } => (
                platform.to_string(),
                file.clone(),
                "no longer rendered".into(),
            ),
            Finding::PlatformsDiverged {
                platforms: (first, second),
                file,
                baseline_share,
                current_share,
                images: _,
            } => (
                format!("{first}, {second}"),
                file.clone(),
                format!(
                    "differ in {} of pixels, up from {}",
                    percent(*current_share),
                    percent(*baseline_share)
                ),
            ),
            Finding::PlatformsConverged {
                platforms: (first, second),
                file,
                baseline_share,
                current_share,
            } => (
                format!("{first}, {second}"),
                file.clone(),
                format!(
                    "differ in {} of pixels, down from {}",
                    percent(*current_share),
                    percent(*baseline_share)
                ),
            ),
        }
    }
}

/// How much two platforms' images differ, by image file.
#[derive(Debug, Clone, Serialize)]
pub struct PlatformPair {
    pub platforms: (PlatformName, PlatformName),
    pub images: BTreeMap<String, Shares>,
}

/// The share of pixels that differ between two platforms' images, from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Shares {
    pub baseline: f64,
    pub current: f64,
}

/// The result of [`compare_render_sets`].
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub thresholds: Thresholds,
    pub baseline: BTreeMap<PlatformName, SetSummary>,
    pub current: BTreeMap<PlatformName, SetSummary>,
    /// Serialized with a `failure` field that says whether each fails the comparison.
    #[serde(serialize_with = "serialize_findings")]
    pub findings: Vec<Finding>,
    /// Every pair of platforms that both the baseline and today's images have, including the
    /// images whose share didn't change enough to be a finding.
    pub platform_pairs: Vec<PlatformPair>,
}

/// A [`Finding`] as `report.json` has it, with whether it fails the comparison.
#[derive(Serialize)]
struct SerializedFinding<'a> {
    failure: bool,
    #[serde(flatten)]
    finding: &'a Finding,
}

fn serialize_findings<S: Serializer>(
    findings: &[Finding],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(findings.iter().map(|finding| SerializedFinding {
        failure: finding.is_failure(),
        finding,
    }))
}

/// How many rows each table in [`Report::to_markdown`] shows.
const MARKDOWN_ROWS: usize = 100;

impl Report {
    pub fn failed(&self) -> bool {
        self.findings.iter().any(Finding::is_failure)
    }

    /// A summary for people, such as for a GitHub job summary. `footer` is appended as is.
    pub fn to_markdown(&self, footer: &str) -> String {
        let mut markdown = String::from("## Visual comparison\n\n");
        let failures: Vec<&Finding> = self
            .findings
            .iter()
            .filter(|finding| finding.is_failure())
            .collect();
        let notices: Vec<&Finding> = self
            .findings
            .iter()
            .filter(|finding| !finding.is_failure())
            .collect();
        if self.baseline.is_empty() {
            markdown.push_str("No baseline was available for comparison.\n\n");
        } else if self.findings.is_empty() {
            markdown.push_str("Nothing differs from the baseline.\n\n");
        } else if failures.is_empty() {
            markdown.push_str("No difference from the baseline fails the comparison.\n\n");
        } else {
            writeln!(
                markdown,
                "**{} from the baseline.**\n",
                counted(failures.len() as u64, "difference")
            )
            .ok();
        }

        markdown.push_str("| Platform | Baseline | Today |\n|---|---|---|\n");
        let platforms: BTreeSet<&PlatformName> =
            self.baseline.keys().chain(self.current.keys()).collect();
        for platform in platforms {
            let baseline = self.baseline.get(platform);
            let current = self.current.get(platform);
            let runner_changed = baseline.and_then(|set| set.runner.as_ref())
                != current.and_then(|set| set.runner.as_ref());
            let describe = |set: Option<&SetSummary>| {
                let Some(set) = set else {
                    return "none".to_string();
                };
                let commit = set
                    .commit
                    .as_deref()
                    .map(|commit| format!("`{}`", &commit[..commit.len().min(10)]))
                    .unwrap_or_else(|| "unknown commit".into());
                let runner = set
                    .runner
                    .as_ref()
                    .map(|runner| format!(", {} {}", runner.image_os, runner.image_version))
                    .unwrap_or_default();
                format!("{commit}{runner}")
            };
            let note = if runner_changed && baseline.is_some() && current.is_some() {
                " (runner image changed)"
            } else {
                ""
            };
            writeln!(
                markdown,
                "| {platform} | {} | {}{note} |",
                describe(baseline),
                describe(current)
            )
            .ok();
        }

        for (title, findings) in [("Failures", failures), ("Notices", notices)] {
            if findings.is_empty() {
                continue;
            }
            writeln!(
                markdown,
                "\n### {title}\n\n| Platforms | Image | |\n|---|---|---|"
            )
            .ok();
            for finding in findings.iter().take(MARKDOWN_ROWS) {
                let (platforms, file, description) = finding.columns();
                writeln!(markdown, "| {platforms} | {file} | {description} |").ok();
            }
            if findings.len() > MARKDOWN_ROWS {
                writeln!(
                    markdown,
                    "\n{} more in `report.json`.",
                    findings.len() - MARKDOWN_ROWS
                )
                .ok();
            }
        }
        if !footer.is_empty() {
            writeln!(markdown, "\n{footer}").ok();
        }
        markdown
    }
}

/// Compares the render sets in the directories below `current` with those below `baseline`,
/// and saves the images behind every failure into `out`.
pub fn compare_render_sets(
    baseline: &Path,
    current: &Path,
    out: &Path,
    thresholds: Thresholds,
) -> Result<Report> {
    let baseline_sets = read_render_sets(baseline)?;
    let current_sets = read_render_sets(current)?;
    let mut findings = Vec::new();

    for platform in baseline_sets.keys() {
        if !current_sets.contains_key(platform) {
            findings.push(Finding::PlatformMissing {
                platform: platform.clone(),
            });
        }
    }
    // Visit one file at a time, collecting results in platform and pair order for the report.
    let mut files: BTreeMap<&str, Vec<&PlatformName>> = BTreeMap::new();
    let mut by_platform = BTreeMap::new();
    let mut pairs = Vec::new();
    let mut active = Vec::new();
    for (platform, current_set) in &current_sets {
        let results = by_platform.entry(platform).or_insert_with(Vec::new);
        let Some(baseline_set) = baseline_sets.get(platform) else {
            results.push(Finding::PlatformAdded {
                platform: platform.clone(),
            });
            continue;
        };
        let baseline = baseline_set.files();
        let current = current_set.files();
        for file in baseline.difference(&current) {
            results.push(Finding::ImageRemoved {
                platform: platform.clone(),
                file: file.to_string(),
            });
        }
        for file in current.difference(&baseline) {
            results.push(Finding::ImageAdded {
                platform: platform.clone(),
                file: file.to_string(),
            });
        }
        for file in baseline.intersection(&current) {
            files.entry(file).or_default().push(platform);
        }
        active.push(platform);
    }
    for (index, &first) in active.iter().enumerate() {
        for &second in &active[index + 1..] {
            pairs.push((
                PlatformPair {
                    platforms: (first.clone(), second.clone()),
                    images: BTreeMap::new(),
                },
                Vec::new(),
            ));
        }
    }
    for (file, platforms) in files {
        let mut images = BTreeMap::new();
        for platform in platforms {
            let pair = Images::read(&baseline_sets[platform], &current_sets[platform], file)?;
            if let Some(finding) =
                compare_platform(platform, file, &pair, out, thresholds.same_platform)?
            {
                by_platform.entry(platform).or_default().push(finding);
            }
            images.insert(platform, pair);
        }
        for (pair, results) in &mut pairs {
            let (first, second) = &pair.platforms;
            if let (Some(a), Some(b)) = (images.get(first), images.get(second)) {
                compare_platforms(pair, file, a, b, out, thresholds, results)?;
            }
        }
    }
    findings.extend(by_platform.into_values().flatten());
    let mut platform_pairs = Vec::new();
    for (pair, results) in pairs {
        findings.extend(results);
        platform_pairs.push(pair);
    }

    Ok(Report {
        thresholds,
        baseline: summarize(&baseline_sets),
        current: summarize(&current_sets),
        findings,
        platform_pairs,
    })
}

fn summarize(sets: &BTreeMap<PlatformName, RenderSet>) -> BTreeMap<PlatformName, SetSummary> {
    sets.iter()
        .map(|(platform, set)| (platform.clone(), set.summary()))
        .collect()
}

fn compare_platform(
    platform: &PlatformName,
    file: &str,
    pair: &Images,
    out: &Path,
    tolerance: ChannelTolerance,
) -> Result<Option<Finding>> {
    let Some(current) = &pair.current else {
        return Ok(None);
    };
    let baseline = &pair.baseline;
    let directory = Path::new(&platform.0);
    if baseline.dimensions() != current.dimensions() {
        let images = save_images(
            out,
            directory,
            file,
            &[("baseline", baseline), ("current", current)],
        )?;
        return Ok(Some(Finding::ImageResized {
            platform: platform.clone(),
            file: file.to_string(),
            baseline: baseline.dimensions(),
            current: current.dimensions(),
            images,
        }));
    }
    if compare_pixels(baseline, current, tolerance, None).0 == 0 {
        return Ok(None);
    }
    let Comparison::SameSize(difference) = compare_images(baseline, current, tolerance) else {
        unreachable!()
    };
    let images = save_images(
        out,
        directory,
        file,
        &[
            ("baseline", baseline),
            ("current", current),
            ("difference", &difference.image),
        ],
    )?;
    Ok(Some(Finding::ImageChanged {
        platform: platform.clone(),
        file: file.to_string(),
        differing_pixels: difference.differing_pixels,
        max_channel_difference: difference.max_channel_difference,
        images,
    }))
}

fn compare_platforms(
    pair: &mut PlatformPair,
    file: &str,
    a: &Images,
    b: &Images,
    out: &Path,
    thresholds: Thresholds,
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let tolerance = thresholds.cross_platform;
    let counts = |left: &RgbaImage, right: &RgbaImage| {
        if left.dimensions() != right.dimensions() {
            return (1, 1);
        }
        let total = u64::from(left.width()) * u64::from(left.height());
        (compare_pixels(left, right, tolerance, None).0, total)
    };
    let (baseline_pixels, baseline_total) = counts(&a.baseline, &b.baseline);
    let first_image = a.current();
    let second_image = b.current();
    let (current_pixels, current_total) = if a.current.is_none() && b.current.is_none() {
        (baseline_pixels, baseline_total)
    } else {
        counts(first_image, second_image)
    };
    let baseline_share = pixel_share(baseline_pixels, baseline_total);
    let current_share = pixel_share(current_pixels, current_total);
    pair.images.insert(
        file.to_string(),
        Shares {
            baseline: baseline_share,
            current: current_share,
        },
    );
    let change = (i128::from(current_pixels) * i128::from(baseline_total)
        - i128::from(baseline_pixels) * i128::from(current_total)) as f64
        / (i128::from(baseline_total) * i128::from(current_total)) as f64;
    if change > thresholds.cross_platform_margin {
        let (first, second) = &pair.platforms;
        let directory = PathBuf::from(format!("{first}-{second}"));
        let current = compare_images(first_image, second_image, tolerance);
        let baseline = compare_images(&a.baseline, &b.baseline, tolerance);
        let mut images = vec![
            (first.0.as_str(), first_image),
            (second.0.as_str(), second_image),
        ];
        if let Comparison::SameSize(difference) = &current {
            images.push(("difference", &difference.image));
        }
        if let Comparison::SameSize(difference) = &baseline {
            images.push(("baseline-difference", &difference.image));
        }
        let images = save_images(out, &directory, file, &images)?;
        findings.push(Finding::PlatformsDiverged {
            platforms: pair.platforms.clone(),
            file: file.to_string(),
            baseline_share,
            current_share,
            images,
        });
    } else if change < -thresholds.cross_platform_margin {
        findings.push(Finding::PlatformsConverged {
            platforms: pair.platforms.clone(),
            file: file.to_string(),
            baseline_share,
            current_share,
        });
    }
    Ok(())
}

/// `count` and `noun`, with `noun` in the plural unless `count` is 1.
fn counted(count: u64, noun: &str) -> String {
    match count {
        1 => format!("1 {noun}"),
        _ => format!("{count} {noun}s"),
    }
}

/// Saves `images` as `<directory>/<file stem>.<label>.png` below `out`, and returns their paths
/// relative to `out`.
fn save_images(
    out: &Path,
    directory: &Path,
    file: &str,
    images: &[(&str, &RgbaImage)],
) -> Result<Vec<PathBuf>> {
    let stem = file.strip_suffix(".png").unwrap_or(file);
    fs::create_dir_all(out.join(directory))
        .with_context(|| format!("creating {}", out.join(directory).display()))?;
    images
        .iter()
        .map(|(label, image)| {
            let path = directory.join(format!("{stem}.{label}.png"));
            image
                .save_with_format(out.join(&path), image::ImageFormat::Png)
                .with_context(|| format!("writing {}", out.join(&path).display()))?;
            Ok(path)
        })
        .collect()
}
