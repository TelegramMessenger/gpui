use std::borrow::Cow;

use criterion::{Criterion, criterion_group, criterion_main};
use gpui::{PlatformTextSystem, RenderGlyphParams, font, px};
use gpui_renderer_wgpu::CosmicTextSystem;

/// Its bitmaps are 136 by 128 pixels, like those of Noto Color Emoji.
const FONT: &[u8] = include_bytes!("../../gpui/test_fonts/GpuiTestBitmap.ttf");

/// Draws color bitmaps in the sizes of text, of large emoji and larger than they are in the font.
fn bench_rasterize_emoji(c: &mut Criterion) {
    let system = CosmicTextSystem::new_without_system_fonts("GpuiTestBitmap");
    system.add_fonts(vec![Cow::Borrowed(FONT)]).unwrap();
    let font_id = system.font_id(&font("GpuiTestBitmap")).unwrap();

    let mut group = c.benchmark_group("rasterize_emoji");
    let filled = [15., 40., 160.].map(|size| ("", 'B', size));
    // Most emoji are like this one, with a palette and transparent corners.
    let round = [15., 40., 160.].map(|size| ("round, ", 'C', size));
    for (shape, character, font_size) in filled.into_iter().chain(round) {
        let params = RenderGlyphParams {
            font_id,
            glyph_id: system.glyph_for_char(font_id, character).unwrap(),
            font_size: px(font_size),
            subpixel_variant: Default::default(),
            scale_factor: 1.,
            is_emoji: true,
            subpixel_rendering: false,
            dilation: 0,
        };
        group.bench_function(format!("{shape}{font_size} px"), |b| {
            b.iter(|| {
                let bounds = system.glyph_raster_bounds(&params).unwrap();
                system.rasterize_glyph(&params, bounds).unwrap()
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_rasterize_emoji);
criterion_main!(benches);
