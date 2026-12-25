//! Plays 720p and 1080p videos and updates small and transparent galleries through
//! `CpuHeadlessRenderer`. Every video frame releases its last picture and adds the next one.
//!
//! Run with `cargo bench -p gpui_renderer_cpu --bench video_pictures --features bench-support`.

use std::{borrow::Cow, time::Duration};

use anyhow::{Context as _, Result, ensure};
use criterion::Criterion;
use gpui::{
    AtlasKey, AtlasTile, Bounds, ContentMask, Corners, DevicePixels, ImageId, PaddedBool32,
    PlatformHeadlessRenderer as _, Point, PolychromeSprite, RenderImageParams, ScaledPixels, Scene,
    Size, point, size,
};
use gpui_renderer_cpu::CpuHeadlessRenderer;

const VIDEO_PICTURES: usize = 4;
const GALLERY_COLUMNS: usize = 10;
const GALLERY_ROWS: usize = 5;
const GALLERY_CELL_SIDE: i32 = 64;
const GALLERY_PAGES: usize = 2;

fn image_key(id: usize) -> AtlasKey {
    AtlasKey::Image(RenderImageParams {
        image_id: ImageId(id),
        frame_index: 0,
    })
}

fn image_sprite(tile: AtlasTile, bounds: Bounds<ScaledPixels>) -> PolychromeSprite {
    PolychromeSprite {
        order: 0,
        #[cfg(gpui_corner_curve)]
        corner_curve: Default::default(),
        pad: 0,
        tile,
        grayscale: PaddedBool32::from(false),
        opacity: 1.0,
        bounds,
        content_mask: ContentMask { bounds },
        corner_radii: Corners::default(),
    }
}

fn solid_pixels(size: Size<DevicePixels>, pixel: [u8; 4]) -> Vec<u8> {
    let count = size.width.0 as usize * size.height.0 as usize;
    pixel.repeat(count)
}

struct Video {
    renderer: CpuHeadlessRenderer,
    picture_size: Size<DevicePixels>,
    target_size: Size<DevicePixels>,
    bounds: Bounds<ScaledPixels>,
    pictures: Vec<Vec<u8>>,
    scene: Scene,
    shown: usize,
}

impl Video {
    fn new(source: (i32, i32), target: (i32, i32)) -> Self {
        let picture_size = size(DevicePixels(source.0), DevicePixels(source.1));
        let target_size = size(DevicePixels(target.0), DevicePixels(target.1));
        let bounds = Bounds::new(
            Point::default(),
            size(ScaledPixels(target.0 as f32), ScaledPixels(target.1 as f32)),
        );
        let pictures = (0..VIDEO_PICTURES)
            .map(|index| solid_pixels(picture_size, Self::pixel(index)))
            .collect();
        Self {
            renderer: CpuHeadlessRenderer::new(),
            picture_size,
            target_size,
            bounds,
            pictures,
            scene: Scene::default(),
            shown: 0,
        }
    }

    fn pixel(index: usize) -> [u8; 4] {
        let frame = index as u8;
        [
            frame.wrapping_mul(40).wrapping_add(20),
            frame.wrapping_mul(20).wrapping_add(10),
            frame.wrapping_mul(10).wrapping_add(5),
            0xff,
        ]
    }

    fn render(&mut self) -> Result<()> {
        // A window starts its frame with a trim. Painting a video inserts the new picture while
        // the old one is still in the atlas, and finishing the frame releases the old one.
        let atlas = self.renderer.sprite_atlas();
        atlas.trim_tile_index();
        let picture = self.shown % self.pictures.len();
        let key = image_key(self.shown);
        let bytes = &self.pictures[picture];
        let tile = atlas
            .get_or_insert_with(key, &mut || {
                Ok(Some((self.picture_size, Cow::Borrowed(bytes))))
            })?
            .context("the video picture has no tile")?;
        self.scene.clear();
        self.scene.insert_primitive(image_sprite(tile, self.bounds));
        self.scene.finish();
        let result = self.renderer.render_scene(&self.scene, self.target_size);
        if self.shown > 0 {
            atlas.remove(&image_key(self.shown - 1));
        }
        self.shown += 1;
        result
    }

    fn verify(&mut self) -> Result<()> {
        // Four pictures fill the pool, and the following frames take their storage over.
        for _ in 0..VIDEO_PICTURES * 2 + 1 {
            let expected = Self::pixel(self.shown % self.pictures.len());
            self.render()?;
            let output = self
                .renderer
                .render_scene_to_image(&self.scene, self.target_size)?;
            ensure!(
                output.size() == self.target_size,
                "video output has size {:?}, expected {:?}",
                output.size(),
                self.target_size
            );
            for (index, pixel) in output.pixels().iter().enumerate() {
                ensure!(
                    *pixel == expected,
                    "video pixel {index} is {pixel:?}, expected {expected:?}"
                );
            }
        }
        Ok(())
    }
}

struct Gallery {
    renderer: CpuHeadlessRenderer,
    transparent: bool,
    cell_size: Size<DevicePixels>,
    target_size: Size<DevicePixels>,
    pages: Vec<Vec<Vec<u8>>>,
    scene: Scene,
    shown: usize,
}

impl Gallery {
    fn new(transparent: bool) -> Self {
        let cell_size = size(
            DevicePixels(GALLERY_CELL_SIDE),
            DevicePixels(GALLERY_CELL_SIDE),
        );
        let target_size = size(
            DevicePixels(GALLERY_COLUMNS as i32 * GALLERY_CELL_SIDE),
            DevicePixels(360),
        );
        let cells = GALLERY_COLUMNS * GALLERY_ROWS;
        let pages = (0..GALLERY_PAGES)
            .map(|page| {
                (0..cells)
                    .map(|cell| {
                        let pixel = if transparent {
                            [255, 128, 64, 128]
                        } else {
                            Self::cell_pixel(page, cell)
                        };
                        solid_pixels(cell_size, pixel)
                    })
                    .collect()
            })
            .collect();
        Self {
            renderer: CpuHeadlessRenderer::new(),
            transparent,
            cell_size,
            target_size,
            pages,
            scene: Scene::default(),
            shown: 0,
        }
    }

    fn cell_pixel(page: usize, cell: usize) -> [u8; 4] {
        [
            (page * 80 + cell * 2) as u8,
            (page * 40 + cell) as u8,
            (page * 20 + 7) as u8,
            0xff,
        ]
    }

    fn expected_pixel(&self, page: usize, cell: usize) -> [u8; 4] {
        if self.transparent {
            // [255, 128, 64] with alpha 128 over the black background.
            [128, 64, 32, 0xff]
        } else {
            Self::cell_pixel(page, cell)
        }
    }

    fn render(&mut self) -> Result<()> {
        let atlas = self.renderer.sprite_atlas();
        atlas.trim_tile_index();
        let page = self.shown % self.pages.len();
        let cells = GALLERY_COLUMNS * GALLERY_ROWS;
        let cell_size = self.cell_size;
        let cell_bounds = size(
            ScaledPixels(GALLERY_CELL_SIDE as f32),
            ScaledPixels(GALLERY_CELL_SIDE as f32),
        );
        self.scene.clear();
        for row in 0..GALLERY_ROWS {
            for column in 0..GALLERY_COLUMNS {
                let cell = row * GALLERY_COLUMNS + column;
                let key = image_key(self.shown * cells + cell);
                let bytes = &self.pages[page][cell];
                let tile = atlas
                    .get_or_insert_with(key, &mut || Ok(Some((cell_size, Cow::Borrowed(bytes)))))?
                    .context("the gallery picture has no tile")?;
                let origin = point(
                    ScaledPixels((column as i32 * GALLERY_CELL_SIDE) as f32),
                    ScaledPixels((row as i32 * GALLERY_CELL_SIDE) as f32),
                );
                self.scene
                    .insert_primitive(image_sprite(tile, Bounds::new(origin, cell_bounds)));
            }
        }
        self.scene.finish();
        let result = self.renderer.render_scene(&self.scene, self.target_size);
        if self.shown > 0 {
            let previous = (self.shown - 1) * cells;
            for cell in 0..cells {
                atlas.remove(&image_key(previous + cell));
            }
        }
        self.shown += 1;
        result
    }

    fn verify(&mut self) -> Result<()> {
        for _ in 0..4 {
            let page = self.shown % self.pages.len();
            self.render()?;
            let output = self
                .renderer
                .render_scene_to_image(&self.scene, self.target_size)?;
            let width = self.target_size.width.0 as usize;
            let height = self.target_size.height.0 as usize;
            ensure!(
                output.size() == self.target_size,
                "gallery output has size {:?}, expected {:?}",
                output.size(),
                self.target_size
            );
            for y in 0..height {
                for x in 0..width {
                    let expected = if x < GALLERY_COLUMNS * GALLERY_CELL_SIDE as usize
                        && y < GALLERY_ROWS * GALLERY_CELL_SIDE as usize
                    {
                        let cell = (y / GALLERY_CELL_SIDE as usize) * GALLERY_COLUMNS
                            + x / GALLERY_CELL_SIDE as usize;
                        self.expected_pixel(page, cell)
                    } else {
                        [0, 0, 0, 0xff]
                    };
                    let actual = output.pixels()[y * width + x];
                    ensure!(
                        actual == expected,
                        "gallery pixel {x},{y} is {actual:?}, expected {expected:?}"
                    );
                }
            }
        }
        Ok(())
    }
}

fn video_pictures(criterion: &mut Criterion<gpui::BenchMeasurement>) {
    assert!(!cfg!(debug_assertions), "use cargo bench");
    let mut group = criterion.benchmark_group("video_pictures");
    group
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(1));

    for (name, source, target) in [
        ("720p_640x360", (1280, 720), (640, 360)),
        ("720p_native", (1280, 720), (1280, 720)),
        ("1080p_640x360", (1920, 1080), (640, 360)),
        ("1080p_native", (1920, 1080), (1920, 1080)),
    ] {
        let mut video = Video::new(source, target);
        video.verify().expect("verify video pixels");
        let report = gpui::MetricReport::new();
        group.bench_function(name, |bencher| {
            report.iter(bencher, || {
                video.render().expect("render video frame");
            });
        });
        eprintln!("video/{name}: secondary metrics per frame");
        report.print("  ");
    }

    for (name, transparent) in [("gallery_small", false), ("gallery_transparent", true)] {
        let mut gallery = Gallery::new(transparent);
        gallery.verify().expect("verify gallery pixels");
        let report = gpui::MetricReport::new();
        group.bench_function(name, |bencher| {
            report.iter(bencher, || {
                gallery.render().expect("render gallery frame");
            });
        });
        eprintln!("gallery/{name}: secondary metrics per frame");
        report.print("  ");
    }
    group.finish();
}

gpui::bench_group! {
    name = benches;
    config = Criterion::default().without_plots();
    targets = video_pictures
}
gpui::bench_main!(benches);
