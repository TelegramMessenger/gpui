//! Remembers the lines of text that a cached view painted. When the view is painted again, the
//! glyphs of lines that look the same are copied from what it painted the last time.

use super::{
    ClipBounds, Window,
    frame_records::{FrameRecordId, FrameRecords},
};
use crate::{
    DecorationRun, Hsla, LineLayout, Pixels, PlacedLine, Point, Result, TextAlign, WrapBoundary,
};
use std::sync::{Arc, Weak};

/// How far from its expected place a line is looked for among the lines of the last time.
const MAX_LINE_DISTANCE: usize = 8;

/// What the glyphs of a line depend on besides its layout, line breaks and colors. Changes of
/// the scale factor and of the text rendering mode refresh the window, which copies nothing.
#[derive(Clone, Copy, PartialEq)]
struct LineInputs {
    origin: Point<Pixels>,
    line_height: Pixels,
    align: TextAlign,
    /// The width that centered and right-aligned lines are placed in.
    width: Pixels,
    clip: ClipBounds,
    opacity: f32,
    /// Differs for lines that were painted before the atlas lost its glyphs.
    glyph_cache_clears: u32,
}

struct PaintedLine {
    /// The weak reference keeps the address of the layout from being used for another one.
    layout: Weak<LineLayout>,
    inputs: LineInputs,
    /// Where the line starts in [`PaintedLines::colors`].
    first_color: u32,
    /// Where the line starts in [`PaintedLines::boundaries`].
    first_boundary: u32,
    /// The paint operation that starts the layer of the line.
    layer: u32,
}

/// The lines of text of a view that is painted again, in order.
pub(super) struct PaintedLines {
    /// What the view recorded the last time. It is there until the end of the frame.
    pub(super) last: FrameRecordId,
    lines: Vec<PaintedLine>,
    /// The length and color of each decoration run of the lines.
    colors: Vec<(u32, Hsla)>,
    boundaries: Vec<WrapBoundary>,
    /// Which line of the last time should come next.
    expected: usize,
}

impl PaintedLines {
    pub(super) fn new(last: FrameRecordId, last_lines: Option<&Self>) -> Self {
        let (lines, colors) =
            last_lines.map_or((0, 0), |last| (last.lines.len(), last.colors.len()));
        Self {
            last,
            lines: Vec::with_capacity(lines),
            colors: Vec::with_capacity(colors),
            boundaries: Vec::new(),
            expected: 0,
        }
    }

    fn push(
        &mut self,
        layout: &Arc<LineLayout>,
        boundaries: &[WrapBoundary],
        inputs: LineInputs,
        runs: &[DecorationRun],
        layer: usize,
    ) {
        self.lines.push(PaintedLine {
            layout: Arc::downgrade(layout),
            inputs,
            first_color: self.colors.len() as u32,
            first_boundary: self.boundaries.len() as u32,
            layer: layer as u32,
        });
        self.colors
            .extend(runs.iter().map(|run| (run.len, run.color)));
        self.boundaries.extend_from_slice(boundaries);
        self.expected += 1;
    }

    fn colors_and_boundaries(&self, ix: usize) -> (&[(u32, Hsla)], &[WrapBoundary]) {
        let line = &self.lines[ix];
        let (colors_end, boundaries_end) = match self.lines.get(ix + 1) {
            Some(next) => (next.first_color as usize, next.first_boundary as usize),
            None => (self.colors.len(), self.boundaries.len()),
        };
        (
            &self.colors[line.first_color as usize..colors_end],
            &self.boundaries[line.first_boundary as usize..boundaries_end],
        )
    }

    fn matches(
        &self,
        ix: usize,
        boundaries: &[WrapBoundary],
        inputs: &LineInputs,
        runs: &[DecorationRun],
    ) -> bool {
        let (last_colors, last_boundaries) = self.colors_and_boundaries(ix);
        self.lines[ix].inputs == *inputs
            && last_boundaries == boundaries
            && runs
                .iter()
                .map(|run| (run.len, run.color))
                .eq(last_colors.iter().copied())
    }

    /// Finds a line that looks the same, starting with the `expected` one.
    fn find(
        &self,
        expected: usize,
        layout: &Arc<LineLayout>,
        boundaries: &[WrapBoundary],
        inputs: &LineInputs,
        runs: &[DecorationRun],
    ) -> Option<usize> {
        let start = expected.saturating_sub(MAX_LINE_DISTANCE);
        let end = self.lines.len().min(expected + MAX_LINE_DISTANCE);
        let layout = Arc::as_ptr(layout);
        let find_in = |start: usize, end: usize| {
            let lines = self.lines.get(start..end).unwrap_or_default();
            lines.iter().zip(start..).find_map(|(line, ix)| {
                (line.layout.as_ptr() == layout && self.matches(ix, boundaries, inputs, runs))
                    .then_some(ix)
            })
        };
        find_in(expected, end).or_else(|| find_in(start, expected.min(end)))
    }
}

impl FrameRecords {
    /// Copies the glyphs of a line if the current view painted the same line the last time.
    fn repeat_line(
        &mut self,
        layout: &Arc<LineLayout>,
        boundaries: &[WrapBoundary],
        inputs: &LineInputs,
        runs: &[DecorationRun],
    ) -> Option<()> {
        let (last, record) = self.last_and_current()?;
        let last_lines = last.painted_lines.as_ref()?;
        let lines = record.painted_lines.as_mut()?;
        let ix = last_lines.find(lines.expected, layout, boundaries, inputs, runs)?;
        let layer = last_lines.lines[ix].layer as usize;
        record
            .paint_operations
            .repeat_glyph_layer(&last.paint_operations, layer)?;
        lines.expected = ix;
        self.nest_layer();
        Some(())
    }
}

impl Window {
    /// Paints a line of text with `paint`, or copies its glyphs if the current view painted the
    /// same line the last time. Lines with an underline, a strikethrough or emoji aren't copied.
    pub(crate) fn repeat_or_paint_line(
        &mut self,
        layout: &Arc<LineLayout>,
        line: PlacedLine<'_>,
        runs: &[DecorationRun],
        paint: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let is_decorated =
            |run: &DecorationRun| run.underline.is_some() || run.strikethrough.is_some();
        let record = self.rendered_frame.records.current();
        if record.painted_lines.is_none() || runs.iter().any(is_decorated) {
            return paint(self);
        }
        let layer = record.paint_operations.operations.len();
        let (align, width) = line.alignment();
        let inputs = LineInputs {
            origin: line.origin,
            line_height: line.line_height,
            align,
            width,
            clip: self.content_clip(),
            opacity: self.element_opacity,
            glyph_cache_clears: self.glyph_cache.clears,
        };
        let records = &mut self.rendered_frame.records;
        let repeated = records.repeat_line(layout, line.boundaries, &inputs, runs);
        if repeated.is_none() {
            paint(self)?;
        }
        let record = self.rendered_frame.records.current();
        if record.paint_operations.ends_with_glyph_layer(layer)
            && let Some(lines) = &mut record.painted_lines
        {
            lines.push(layout, line.boundaries, inputs, runs, layer);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        App, AppContext as _, AtlasKey, AtlasTile, Bounds, ContentMask, Context, Entity, Hsla,
        IntoElement, Pixels, Point, Render, StyleRefinement, Styled as _, TestAppContext,
        TextAlign, TextRun, TileId, UnderlineStyle, VisualTestContext, Window, black, blue, canvas,
        fill, font, point, px, red, size, text_system::font_resolution_tests::CountingTextSystem,
    };
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use std::sync::Arc;

    #[derive(Clone)]
    struct Line {
        text: &'static str,
        /// How many bytes have the first color.
        split: usize,
        colors: [Hsla; 2],
        underlined: bool,
        origin: Point<Pixels>,
        line_height: Pixels,
        align: TextAlign,
        width: Pixels,
        wraps: bool,
        clip: Bounds<Pixels>,
        opacity: f32,
        /// Something to paint after the line.
        quad: Option<Bounds<Pixels>>,
    }

    impl Default for Line {
        fn default() -> Self {
            Self {
                text: "more words than fit in one row",
                split: 4,
                colors: [black(), red()],
                underlined: false,
                origin: point(px(10.), px(10.)),
                line_height: px(20.),
                align: TextAlign::Left,
                width: px(150.),
                wraps: false,
                clip: Bounds::new(Point::default(), size(px(250.), px(200.))),
                opacity: 1.,
                quad: None,
            }
        }
    }

    impl Line {
        fn random(rng: &mut StdRng) -> Self {
            let texts = [
                "words",
                "more words than fit in one row",
                "",
                "smile \u{1f600}",
            ];
            let mut pixels = |max| px(rng.random_range(0..max * 4) as f32 / 4.);
            let quad = Bounds::new(point(pixels(100), pixels(100)), size(px(30.), px(10.)));
            Self {
                origin: point(pixels(50), pixels(100)),
                width: px(100.) + pixels(100),
                text: texts[rng.random_range(0..texts.len())],
                split: rng.random_range(0..12),
                underlined: rng.random_ratio(1, 8),
                align: [TextAlign::Left, TextAlign::Center, TextAlign::Right]
                    [rng.random_range(0..3)],
                wraps: rng.random(),
                quad: rng.random_ratio(1, 3).then_some(quad),
                ..Self::default()
            }
        }

        fn paint(&self, window: &mut Window, cx: &mut App) {
            let split = self.split.min(self.text.len());
            let runs = [
                (split, self.colors[0]),
                (self.text.len() - split, self.colors[1]),
            ]
            .map(|(len, color)| TextRun {
                len,
                font: font("Any"),
                color,
                background_color: None,
                underline: self.underlined.then(UnderlineStyle::default),
                strikethrough: None,
            });
            let system = window.text_system().clone();
            let (text, font_size) = (self.text.into(), px(16.));
            let (origin, height, align) = (self.origin, self.line_height, self.align);
            window
                .with_content_mask(Some(ContentMask { bounds: self.clip }), |window| {
                    window.with_element_opacity(Some(self.opacity), |window| {
                        if self.wraps {
                            let lines =
                                system.shape_text(text, font_size, &runs, Some(self.width), None);
                            let bounds = Bounds::new(origin, size(self.width, px(100.)));
                            lines.unwrap()[0].paint(origin, height, align, Some(bounds), window, cx)
                        } else {
                            let line = system.shape_line(text, font_size, &runs, None);
                            line.paint(origin, height, align, Some(self.width), window, cx)
                        }
                    })
                })
                .unwrap();
            if let Some(bounds) = self.quad {
                window.paint_quad(fill(bounds, blue()));
            }
        }
    }

    #[derive(Default)]
    struct Page {
        lines: Vec<Line>,
        in_one_layer: bool,
        repaints: u32,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (lines, in_one_layer) = (self.lines.clone(), self.in_one_layer);
            let paint = move |window: &mut Window, cx: &mut App| {
                lines.iter().for_each(|line| line.paint(window, cx));
            };
            canvas(
                |_, _, _| {},
                move |_, _, window, cx| match in_one_layer {
                    true => window.paint_layer(|window| paint(window, cx)),
                    false => paint(window, cx),
                },
            )
            .size_full()
        }
    }

    struct Root {
        page: Entity<Page>,
        /// Leaves out painting the page after its prepaint.
        is_page_hidden: bool,
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (page, is_hidden) = (self.page.clone(), self.is_page_hidden);
            canvas(
                move |bounds, window, cx| {
                    let page = page.cached(StyleRefinement::default().size_full());
                    let mut page = page.into_any_element();
                    page.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                    page
                },
                move |_, mut page, window, cx| {
                    if !is_hidden {
                        page.paint(window, cx);
                    }
                },
            )
            .size_full()
        }
    }

    fn open_page(cx: &TestAppContext) -> (VisualTestContext, Entity<Page>) {
        let mut cx = TestAppContext::build_with_text_system(
            cx.dispatcher.clone(),
            None,
            Arc::new(CountingTextSystem::new(1)),
        );
        let page = cx.new(|_| Page::default());
        let window = cx.add_window(|_, _| Root {
            page: page.clone(),
            is_page_hidden: false,
        });
        (VisualTestContext::from_window(window.into(), &cx), page)
    }

    /// Paints the page again and returns how many glyphs were copied, and how many there are.
    fn repaint(page: &Entity<Page>, cx: &mut VisualTestContext) -> (usize, usize) {
        cx.update(|window, cx| {
            // Glyphs that aren't copied get this tile from the cache.
            let new_tile = page.update(cx, |page, cx| {
                cx.notify();
                page.repaints += 1;
                TileId(u32::MAX - page.repaints)
            });
            for glyph in window.glyph_cache.entries.values_mut() {
                if let Some(tile) = &mut glyph.tile {
                    tile.tile_id = new_tile;
                }
            }
            window.glyph_cache.invalidate_hot_cache();
            window.draw(cx).clear(cx);
            let scene = &window.rendered_frame.scene;
            let mono = scene.monochrome_sprites.iter().map(|sprite| sprite.tile);
            let subpixel = scene.subpixel_sprites.iter().map(|sprite| sprite.tile);
            let tiles: Vec<_> = mono.chain(subpixel).collect();
            let copied = tiles.iter().filter(|tile| tile.tile_id != new_tile);
            (copied.count(), tiles.len())
        })
    }

    /// What the window shows, apart from the tiles that [`repaint`] changes.
    fn picture(cx: &mut VisualTestContext) -> impl PartialEq + use<> {
        cx.update(|window, _| {
            let scene = &window.rendered_frame.scene;
            let reset = |tile: &mut AtlasTile| tile.tile_id = TileId(0);
            let mut mono = scene.monochrome_sprites.clone();
            let mut subpixel = scene.subpixel_sprites.clone();
            let mut emoji = scene.polychrome_sprites.clone();
            mono.iter_mut().for_each(|sprite| reset(&mut sprite.tile));
            subpixel
                .iter_mut()
                .for_each(|sprite| reset(&mut sprite.tile));
            emoji.iter_mut().for_each(|sprite| reset(&mut sprite.tile));
            let (quads, underlines) = (scene.quads.clone(), scene.underlines.clone());
            (mono, subpixel, emoji, quads, underlines)
        })
    }

    fn refresh(cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    }

    #[gpui::test]
    fn lines_are_copied_unless_something_changed(cx: &mut TestAppContext) {
        let changes: &[(&str, fn(&mut Line))] = &[
            ("text", |line| line.text = "more words than fit in two row"),
            ("first color", |line| line.colors[0] = blue()),
            ("last color", |line| line.colors[1] = blue()),
            ("length of a color", |line| line.split = 5),
            ("underline", |line| line.underlined = true),
            ("x", |line| line.origin.x += px(1.)),
            ("y", |line| line.origin.y += px(1.)),
            ("line height", |line| line.line_height += px(2.)),
            ("alignment", |line| line.align = TextAlign::Right),
            ("width", |line| line.width -= px(50.)),
            ("opacity", |line| line.opacity = 0.5),
            ("clip on the left", |line| line.clip.origin.x += px(1.)),
            ("clip at the top", |line| line.clip.origin.y += px(1.)),
            ("clip on the right", |line| line.clip.size.width -= px(1.)),
            ("clip at the bottom", |line| line.clip.size.height -= px(1.)),
        ];
        let (mut cx, page) = open_page(cx);
        for (wraps, align) in [(false, TextAlign::Center), (true, TextAlign::Left)] {
            for (name, change) in changes {
                let line = Line {
                    wraps,
                    align,
                    ..Line::default()
                };
                page.update(&mut cx, |page, _| {
                    page.lines = vec![line];
                    page.in_one_layer = wraps;
                });
                refresh(&mut cx);
                assert_eq!(repaint(&page, &mut cx).0, 0);
                let (copied, count) = repaint(&page, &mut cx);
                assert!(copied == count && count > 10);
                page.update(&mut cx, |page, _| change(&mut page.lines[0]));
                assert_eq!(repaint(&page, &mut cx).0, 0, "{name}, wraps: {wraps}");
                refresh(&mut cx);
                assert_eq!(repaint(&page, &mut cx).0, 0);
            }
        }
        cx.quit();
    }

    #[gpui::test]
    fn lines_are_painted_anew_after_the_atlas_lost_glyphs(cx: &mut TestAppContext) {
        let (mut cx, page) = open_page(cx);
        page.update(&mut cx, |page, _| page.lines = vec![Line::default()]);
        repaint(&page, &mut cx);
        assert!(repaint(&page, &mut cx).0 > 0);
        cx.update(|window, cx| {
            window
                .sprite_atlas
                .remove_where(&mut |key| matches!(key, AtlasKey::Glyph(_)));
            page.update(cx, |_, cx| cx.notify());
            window.draw(cx).clear(cx);
            let sprites = window.rendered_frame.scene.monochrome_sprites.clone();
            window.refresh();
            window.draw(cx).clear(cx);
            assert_eq!(sprites, window.rendered_frame.scene.monochrome_sprites);
        });
        cx.quit();
    }

    #[gpui::test]
    fn lines_are_found_among_changed_ones(cx: &mut TestAppContext) {
        let (mut cx, page) = open_page(cx);
        let line = |ix: usize| Line {
            text: "words",
            origin: point(px(ix as f32), px(10.)),
            ..Line::default()
        };
        page.update(&mut cx, |page, _| page.lines = (0..60).map(line).collect());
        repaint(&page, &mut cx);
        repaint(&page, &mut cx);
        page.update(&mut cx, |page, _| {
            page.lines[..20].iter_mut().for_each(|line| line.split += 1);
            page.lines.drain(50..55);
            page.lines.splice(40..40, (100..105).map(line));
            page.lines.splice(30..30, (105..110).map(line));
        });
        assert_eq!(repaint(&page, &mut cx), (35 * 5, 65 * 5));
        cx.quit();
    }

    #[gpui::test]
    fn copied_lines_look_like_painted_ones(cx: &mut TestAppContext) {
        let mut rng = StdRng::seed_from_u64(0);
        let (mut cx, page) = open_page(cx);
        let mut copied = 0;
        for step in 0..400 {
            if step % 50 == 0 {
                cx.platform_window()
                    .simulate_subpixel_rendering_support(step % 100 == 0);
                refresh(&mut cx);
            }
            page.update(&mut cx, |page, _| {
                for _ in 0..rng.random_range(0..4) {
                    change(page, &mut rng);
                }
            });
            if rng.random_ratio(1, 10) {
                let root = cx.update(|window, _| window.root::<Root>().flatten().unwrap());
                root.update(&mut cx, |root, cx| {
                    root.is_page_hidden = !root.is_page_hidden;
                    cx.notify();
                });
            }
            copied += repaint(&page, &mut cx).0;
            let repeated = picture(&mut cx);
            // Lines from before the glyphs were lost aren't copied.
            cx.update(|window, _| window.glyph_cache.clears += 1);
            repaint(&page, &mut cx);
            assert!(repeated == picture(&mut cx), "step {step}");
        }
        assert!(copied > 10_000, "{copied}");
        cx.quit();
    }

    fn change(page: &mut Page, rng: &mut StdRng) {
        let lines = &mut page.lines;
        let ix = rng.random_range(0..lines.len().max(1));
        match rng.random_range(0..10) {
            0..=3 if lines.len() < 30 => lines.insert(ix, Line::random(rng)),
            _ if lines.is_empty() => {}
            0..=4 => drop(lines.remove(ix)),
            5 => lines[ix].colors[1] = blue(),
            6 => lines[ix].opacity = [0., 0.5, 1.][rng.random_range(0..3)],
            7 => lines[ix].clip.size.height = px(rng.random_range(0..120) as f32),
            8 => lines[ix].origin.y += px(rng.random_range(-20..20) as f32 / 4.),
            _ => page.in_one_layer = !page.in_one_layer,
        }
    }
}
