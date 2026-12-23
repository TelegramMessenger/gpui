use std::{borrow::Cow, cell::RefCell, hint::black_box, rc::Rc, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use bench_metrics::MetricReport;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use gpui::{
    AtlasKey, AtlasTextureKind, AtlasTile, BenchAppContext, BenchMeasurement, Bounds, ContentMask,
    Context, Corners, DevicePixels, Hsla, ImageFrame, ImageId, IntoElement, MonochromeSprite,
    PaddedBool32, PlatformAtlas, PlatformHeadlessRenderer, Point, PolychromeSprite, Render,
    RenderImage, RenderImageParams, RenderSvgParams, ScaledPixels, Scene, SharedString, Size,
    Styled, TransformationMatrix, Window, canvas, px, size,
};

const BATCHES_PER_READBACK: u64 = 32;

struct Entry {
    key: AtlasKey,
    bytes: Vec<u8>,
}

struct Fixture {
    renderer: RefCell<Box<dyn PlatformHeadlessRenderer>>,
    atlas: Rc<dyn PlatformAtlas>,
    dimensions: Size<DevicePixels>,
    seed: Entry,
    entries: Vec<Entry>,
}

struct Batch<'a> {
    fixture: &'a Fixture,
    misses: bool,
    builder_calls: usize,
    tiles: Vec<AtlasTile>,
}

fn atlas_upload(criterion: &mut Criterion<BenchMeasurement>) {
    assert!(!cfg!(debug_assertions), "use cargo bench");
    let mut group = criterion.benchmark_group("atlas_upload");
    for (kind, format) in [
        (AtlasTextureKind::Monochrome, "a8"),
        (AtlasTextureKind::Polychrome, "bgra8"),
    ] {
        for (width, height, count) in [
            (1, 1, 128),
            (3, 2, 128),
            (16, 16, 128),
            (48, 48, 128),
            (64, 64, 100),
            (256, 256, 8),
        ] {
            let dimensions = size(DevicePixels(width), DevicePixels(height));
            let mut fixture = Fixture::new(kind, dimensions, count).expect("create atlas fixture");
            fixture
                .validate_pixels(kind)
                .expect("validate atlas pixels");
            group.throughput(Throughput::Elements(count as u64));
            for (misses, mode) in [(true, "miss"), (false, "hit")] {
                let report = MetricReport::new();
                let id = BenchmarkId::new(
                    format!("{mode}_{format}"),
                    format!("{width}x{height}_{count}"),
                );
                group.bench_function(id, |bencher| {
                    let mut iterations = 0u64;
                    report.discard_pending();
                    bencher.iter_batched_ref(
                        || {
                            if iterations > 0 && iterations.is_multiple_of(BATCHES_PER_READBACK) {
                                fixture.drain_uploads();
                            }
                            iterations += 1;
                            fixture.prepare(misses).expect("prepare atlas batch")
                        },
                        |batch| batch.run().expect("insert atlas batch"),
                        BatchSize::PerIteration,
                    );
                    report.record_sample(iterations * count as u64);
                    fixture.drain_uploads();
                });
                eprintln!("{mode}_{format}/{width}x{height}: secondary metrics per atlas lookup");
                report.print("  ");
            }
        }
    }
    group.finish();
}

fn atlas_image_frame(criterion: &mut Criterion<BenchMeasurement>) {
    const SIDE: usize = 64;
    const COLUMNS: usize = 10;
    const TILES: usize = COLUMNS * COLUMNS;
    const EDGE: usize = COLUMNS * SIDE;

    let mut group = criterion.benchmark_group("atlas_image_frame");
    let tile_side = DevicePixels(SIDE as i32);
    let frame_side = DevicePixels(EDGE as i32);
    let frame = size(frame_side, frame_side);
    for misses in [1, COLUMNS, TILES] {
        let fixture = Fixture::new(
            AtlasTextureKind::Polychrome,
            size(tile_side, tile_side),
            TILES * 2,
        )
        .expect("create grid fixture");
        let mut seeds = 0;
        fixture
            .insert(&fixture.seed, &mut seeds)
            .expect("keep the page alive");
        assert_eq!(seeds, 1);
        let mut current = 0;
        let mut scene = Scene::default();
        let mut present = |verify: bool| -> Result<usize> {
            for entry in &fixture.entries[current..current + misses] {
                fixture.atlas.remove(&entry.key);
            }
            current = TILES - current;
            let entry = |i: usize| &fixture.entries[if i < misses { current + i } else { i }];
            scene.clear();
            let mut builds = 0;
            for i in 0..TILES {
                let tile = fixture.insert(entry(i), &mut builds)?;
                let bounds = Bounds {
                    origin: Point {
                        x: ScaledPixels((i % COLUMNS * SIDE) as f32),
                        y: ScaledPixels((i / COLUMNS * SIDE) as f32),
                    },
                    size: size(ScaledPixels(SIDE as f32), ScaledPixels(SIDE as f32)),
                };
                scene.insert_primitive(image_sprite(tile, bounds));
            }
            scene.finish();
            let mut renderer = fixture.renderer.borrow_mut();
            if verify {
                let output = renderer.render_scene_to_image(&scene, frame)?;
                for i in 0..TILES {
                    let rows = entry(i).bytes.chunks_exact(SIDE * 4);
                    for (row, pixels) in rows.enumerate() {
                        let start = ((i / COLUMNS * SIDE + row) * EDGE + i % COLUMNS * SIDE) * 4;
                        assert_eq!(&output.as_bytes()[start..start + pixels.len()], pixels);
                    }
                }
            } else {
                renderer.render_scene(&scene, frame)?;
            }
            Ok(builds)
        };
        assert_eq!(present(true).expect("populate grid"), TILES);
        assert_eq!(present(true).expect("replace images"), misses);
        let report = MetricReport::new();
        group.bench_function(BenchmarkId::from_parameter(misses), |bencher| {
            let mut frames = 0;
            report.discard_pending();
            bencher.iter(|| {
                assert_eq!(present(false).expect("submit grid"), misses);
                frames += 1;
            });
            report.record_sample(frames);
            let stats = fixture.renderer.borrow_mut().take_gpu_stats();
            match stats {
                Ok(_) => {}
                Err(error) if error.is::<gpui::GpuStatsUnsupported>() => fixture.drain_uploads(),
                Err(error) => panic!("waiting for the grid to finish: {error:#}"),
            }
        });
        eprintln!("atlas_image_frame/{misses}: secondary metrics per submitted frame");
        report.print("  ");
        assert_eq!(present(true).expect("check grid after reuse"), misses);
    }
    group.finish();
}

struct Picture(Arc<RenderImage>);

impl Render for Picture {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let image = self.0.clone();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                let size = image.size(0).map(|side| px(side.0 as f32));
                let bounds = Bounds::new(Point::default(), size);
                window
                    .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                    .unwrap();
            },
        )
        .size_full()
    }
}

#[gpui::bench(inputs = ["opaque", "disc", "translucent"], input_name = "pixels", group = "atlas_new_image")]
fn paint_new_image(pixels: &&str, cx: &mut BenchAppContext) {
    const SIDE: i32 = 512;
    let alpha: fn(i32, i32) -> i32 = match *pixels {
        "opaque" => |_, _| 255,
        "disc" => |x, y| {
            let (x, y) = (x - SIDE / 2, y - SIDE / 2);
            (SIDE * SIDE / 4 - x * x - y * y).clamp(0, 255)
        },
        _ => |x, y| (x ^ y) & 255,
    };
    let images = [90, 180].map(|shade| {
        let pixels = (0..SIDE * SIDE)
            .flat_map(|index| match alpha(index % SIDE, index / SIDE) {
                0 => [0; 4],
                alpha => [shade, 200, index as u8, alpha as u8],
            })
            .collect();
        let frame = ImageFrame::from_bgra(SIDE as u32, SIDE as u32, pixels, Duration::ZERO);
        Arc::new(RenderImage::from_frames([frame.unwrap()]))
    });
    let mut window = cx.add_empty_window();
    let mut index = 0;
    cx.bench_iter(|cx| {
        window.update(|window, cx| {
            let previous = images[index].clone();
            index = 1 - index;
            let image = images[index].clone();
            window.replace_root(cx, |_, _| Picture(image));
            cx.drop_image(previous, Some(window));
        });
        cx.run_until_idle();
    });
    window.update(|window, _| {
        let counts = window.rendered_scene().primitive_counts();
        assert_eq!(counts.polychrome_sprites, 1);
    });
}

impl Fixture {
    fn new(kind: AtlasTextureKind, dimensions: Size<DevicePixels>, count: usize) -> Result<Self> {
        let renderer = gpui_platform::current_headless_renderer()?
            .context("this platform has no headless renderer")?;
        let atlas = renderer.sprite_atlas();
        Ok(Self {
            renderer: RefCell::new(renderer),
            atlas,
            dimensions,
            seed: make_entry(kind, dimensions, count),
            entries: (0..count)
                .map(|index| make_entry(kind, dimensions, index))
                .collect(),
        })
    }

    fn drain_uploads(&self) {
        if !cfg!(target_os = "macos") {
            self.renderer
                .borrow_mut()
                .render_scene_to_image(&Scene::default(), size(DevicePixels(1), DevicePixels(1)))
                .expect("drain queued atlas uploads");
        }
    }

    fn insert(&self, entry: &Entry, builder_calls: &mut usize) -> Result<AtlasTile> {
        self.atlas
            .get_or_insert_with(black_box(entry.key.clone()), &mut || {
                *builder_calls += 1;
                Ok(Some((
                    black_box(self.dimensions),
                    Cow::Borrowed(black_box(&entry.bytes)),
                )))
            })?
            .context("missing atlas tile")
    }

    fn prepare(&self, misses: bool) -> Result<Batch<'_>> {
        for entry in &self.entries {
            self.atlas.remove(&entry.key);
        }
        self.atlas.remove(&self.seed.key);
        let mut builder_calls = 0;
        self.insert(&self.seed, &mut builder_calls)?;
        assert_eq!(builder_calls, 1);
        if !misses {
            for entry in &self.entries {
                self.insert(entry, &mut builder_calls)?;
            }
            assert_eq!(builder_calls, self.entries.len() + 1);
        }
        Ok(Batch {
            fixture: self,
            misses,
            builder_calls: 0,
            tiles: Vec::with_capacity(self.entries.len()),
        })
    }

    fn white_mask_levels(&mut self, kind: AtlasTextureKind) -> Result<[u8; 256]> {
        let mut levels = std::array::from_fn(|value| value as u8);
        if kind != AtlasTextureKind::Monochrome || cfg!(target_os = "macos") {
            return Ok(levels);
        }
        let dimensions = size(DevicePixels(256), DevicePixels(1));
        let key = AtlasKey::Svg(RenderSvgParams {
            path: "atlas-upload-alpha-ramp".into(),
            size: dimensions,
        });
        let tile = self
            .atlas
            .get_or_insert_with(key.clone(), &mut || {
                Ok(Some((dimensions, Cow::Borrowed(&levels))))
            })?
            .context("missing alpha ramp")?;
        let image = self
            .renderer
            .get_mut()
            .render_scene_to_image(&tile_scene(tile), dimensions)?;
        self.atlas.remove(&key);
        assert_eq!(image.pixels().len(), levels.len());
        for (level, &[blue, green, red, alpha]) in levels.iter_mut().zip(image.pixels()) {
            assert_eq!([blue, green, alpha], [red, red, 255]);
            *level = red;
        }
        assert_eq!((levels[0], levels[255]), (0, 255));
        assert!(levels.is_sorted());
        assert!(levels.windows(2).all(|pair| pair[1] - pair[0] <= 3));
        Ok(levels)
    }

    fn validate_pixels(&mut self, kind: AtlasTextureKind) -> Result<()> {
        let levels = self.white_mask_levels(kind)?;
        let tiles = {
            let mut batch = self.prepare(true)?;
            batch.run()?;
            batch.tiles.clone()
        };
        for (entry, tile) in self.entries.iter().zip(tiles) {
            let scene = tile_scene(tile);
            let image = self
                .renderer
                .get_mut()
                .render_scene_to_image(&scene, self.dimensions)?;
            match tile.texture_id.kind {
                AtlasTextureKind::Monochrome => assert!(image.pixels().iter().copied().eq(
                    entry.bytes.iter().map(|&alpha| {
                        let value = levels[usize::from(alpha)];
                        [value, value, value, 255]
                    })
                )),
                AtlasTextureKind::Polychrome => assert_eq!(image.as_bytes(), entry.bytes),
                AtlasTextureKind::Subpixel => unreachable!(),
            }
        }
        let mut batch = self.prepare(false)?;
        batch.run()?;
        Ok(())
    }
}

impl Batch<'_> {
    fn run(&mut self) -> Result<()> {
        for entry in &self.fixture.entries {
            self.tiles
                .push(self.fixture.insert(entry, &mut self.builder_calls)?);
        }
        black_box(&self.tiles);
        Ok(())
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let count = self.fixture.entries.len();
        assert_eq!(self.tiles.len(), count);
        assert_eq!(self.builder_calls, if self.misses { count } else { 0 });
        for (entry, tile) in self.fixture.entries.iter().zip(&self.tiles) {
            assert_eq!(tile.texture_id.kind, entry.key.texture_kind());
            assert_eq!(tile.bounds.size, self.fixture.dimensions);
            let cached = self
                .fixture
                .atlas
                .get_or_insert_with(entry.key.clone(), &mut || Ok(None))
                .expect("look up uploaded tile");
            assert_eq!(cached, Some(*tile));
        }
    }
}

fn make_entry(kind: AtlasTextureKind, dimensions: Size<DevicePixels>, index: usize) -> Entry {
    let key = match kind {
        AtlasTextureKind::Monochrome => AtlasKey::Svg(RenderSvgParams {
            path: SharedString::from(format!("atlas-upload-{index}")),
            size: dimensions,
        }),
        AtlasTextureKind::Polychrome => AtlasKey::Image(RenderImageParams {
            image_id: ImageId(index),
            frame_index: 0,
        }),
        AtlasTextureKind::Subpixel => unreachable!(),
    };
    let mut bytes = Vec::new();
    for row in 0..dimensions.height.0 {
        for column in 0..dimensions.width.0 {
            let value = (index as u8)
                .wrapping_mul(73)
                .wrapping_add((row as u8).wrapping_mul(31))
                .wrapping_add((column as u8).wrapping_mul(17));
            match kind {
                AtlasTextureKind::Monochrome => bytes.push(value),
                AtlasTextureKind::Polychrome => {
                    bytes.extend([value, value.wrapping_add(53), value.wrapping_add(107), 255])
                }
                AtlasTextureKind::Subpixel => unreachable!(),
            }
        }
    }
    Entry { key, bytes }
}

fn image_sprite(tile: AtlasTile, bounds: Bounds<ScaledPixels>) -> PolychromeSprite {
    PolychromeSprite {
        order: 0,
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

fn tile_scene(tile: AtlasTile) -> Scene {
    let bounds = Bounds {
        origin: Point::default(),
        size: size(
            ScaledPixels(tile.bounds.size.width.0 as f32),
            ScaledPixels(tile.bounds.size.height.0 as f32),
        ),
    };
    let content_mask = ContentMask { bounds };
    let mut scene = Scene::default();
    match tile.texture_id.kind {
        AtlasTextureKind::Monochrome => scene.insert_primitive(MonochromeSprite {
            order: 0,
            animation: gpui::SpriteAnimationId::NONE,
            tile,
            bounds,
            content_mask,
            color: Hsla {
                h: 0.0,
                s: 0.0,
                l: 1.0,
                a: 1.0,
            },
            transformation: TransformationMatrix::default(),
        }),
        AtlasTextureKind::Polychrome => scene.insert_primitive(image_sprite(tile, bounds)),
        AtlasTextureKind::Subpixel => unreachable!(),
    }
    scene.finish();
    scene
}

gpui::bench_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(30)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .without_plots();
    targets = atlas_upload, atlas_image_frame, paint_new_image
}
gpui::bench_main!(benches);
