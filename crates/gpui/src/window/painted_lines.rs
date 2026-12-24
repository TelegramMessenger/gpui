//! Remembers the lines of text that a cached view painted. When the view is painted again, the
//! glyphs of lines that look the same are copied from what it painted the last time, also if they
//! moved up or down.

use super::{
    ClipBounds, Window,
    frame_records::{FrameRecordId, FrameRecords},
};
use crate::{
    Bounds, ContentMask, DecorationRun, Hsla, LineLayout, Pixels, PlacedLine, Point, Result,
    ScaledPixels, TextAlign, WrapBoundary, util::round_to_device_pixel,
};
use std::sync::{Arc, Weak};

/// How far from its expected place a line is looked for among the lines of the last time.
const MAX_LINE_DISTANCE: usize = 8;

/// What the glyphs of a line depend on besides its layout, line breaks and colors.
#[derive(Clone, Copy)]
struct LineInputs {
    origin: Point<Pixels>,
    line_height: Pixels,
    align: TextAlign,
    /// The width that centered and right-aligned lines are placed in.
    width: Pixels,
    clip: ClipBounds,
    opacity: f32,
    /// Differs for lines from before the atlas lost glyphs or [`Window::refresh_glyphs`] ran.
    glyph_generation: u32,
}

impl LineInputs {
    /// Whether a line looks the same with both as long as nothing is cut off above or below. It can
    /// be at another height.
    fn look_alike(&self, other: &Self) -> bool {
        self.origin.x == other.origin.x
            && self.line_height == other.line_height
            && self.align == other.align
            && self.width == other.width
            && self.clip.has_same_sides(&other.clip)
            && self.opacity == other.opacity
            && self.glyph_generation == other.glyph_generation
    }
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
    /// Whether glyphs can be missing in the layer, because they were above or below the clip.
    hides_glyphs: bool,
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
        hides_glyphs: bool,
    ) {
        self.lines.push(PaintedLine {
            layout: Arc::downgrade(layout),
            inputs,
            first_color: self.colors.len() as u32,
            first_boundary: self.boundaries.len() as u32,
            layer: layer as u32,
            hides_glyphs,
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
        self.lines[ix].inputs.look_alike(inputs)
            && last_boundaries == boundaries
            && runs
                .iter()
                .map(|run| (run.len, run.color))
                .eq(last_colors.iter().copied())
    }

    /// Finds a line that looks the same, maybe at another height, starting with the `expected` one.
    /// Returns `false` with a line that is the same but is clipped at another place on its sides.
    fn find(
        &self,
        expected: usize,
        layout: &Arc<LineLayout>,
        boundaries: &[WrapBoundary],
        inputs: &LineInputs,
        runs: &[DecorationRun],
    ) -> Option<(usize, bool)> {
        let start = expected.saturating_sub(MAX_LINE_DISTANCE);
        let end = self.lines.len().min(expected + MAX_LINE_DISTANCE);
        let layout = Arc::as_ptr(layout);
        let find_in = |start: usize, end: usize| {
            let lines = self.lines.get(start..end).unwrap_or_default();
            lines.iter().zip(start..).find_map(|(line, ix)| {
                if line.layout.as_ptr() != layout {
                    return None;
                }
                let is_same = self.matches(ix, boundaries, inputs, runs);
                // Then the view was probably resized, and no other line is the same.
                let is_resized = !line.inputs.clip.has_same_sides(&inputs.clip);
                (is_same || is_resized).then_some((ix, is_same))
            })
        };
        find_in(expected, end).or_else(|| find_in(start, expected.min(end)))
    }
}

impl PaintedLine {
    /// How much lower the glyphs are with other `inputs`, and their new content mask. `None` if
    /// they don't all move by the same number of device pixels, or if some are cut off above or
    /// below, before or after.
    fn moved_to(
        &self,
        inputs: &LineInputs,
        layout: &LineLayout,
        rows: usize,
        last_bounds: Bounds<ScaledPixels>,
        scale_factor: f32,
    ) -> Option<(ScaledPixels, ContentMask<ScaledPixels>)> {
        // Painting rounds the baseline of every row by itself.
        let baseline_offset = layout.baseline_offset(inputs.line_height);
        let distance = |row: usize| {
            let [last, now] = [self.inputs.origin.y, inputs.origin.y].map(|y| {
                let baseline = y + inputs.line_height * row + baseline_offset;
                round_to_device_pixel(baseline.0, scale_factor)
            });
            ScaledPixels(now - last)
        };
        let down = distance(0);
        let mut glyphs = layout.runs.iter().flat_map(|run| &run.glyphs);
        let moves_as_one = (1..rows).all(|row| distance(row) == down)
            && glyphs.all(|glyph| glyph.position.y == Pixels::ZERO);

        let last_clip = Window::cover_clip(self.inputs.clip, scale_factor);
        let clip = Window::cover_clip(inputs.clip, scale_factor);
        let (top, bottom) = (last_bounds.top(), last_bounds.bottom());
        let is_whole = !self.hides_glyphs
            && last_clip.top() < top
            && bottom < last_clip.bottom()
            && clip.top() <= top + down
            && bottom + down <= clip.bottom();
        (moves_as_one && is_whole).then_some((down, ContentMask { bounds: clip }))
    }
}

impl FrameRecords {
    /// Copies the glyphs of a line if the current view painted the same line the last time, maybe
    /// at another height. Returns whether glyphs are hidden above or below the clip.
    fn repeat_line(
        &mut self,
        layout: &Arc<LineLayout>,
        boundaries: &[WrapBoundary],
        inputs: &LineInputs,
        runs: &[DecorationRun],
        scale_factor: f32,
    ) -> Option<bool> {
        let (last, record) = self.last_and_current()?;
        let last_lines = last.painted_lines.as_ref()?;
        let lines = record.painted_lines.as_mut()?;
        let (ix, is_same) = last_lines.find(lines.expected, layout, boundaries, inputs, runs)?;
        lines.expected = ix;
        if !is_same {
            return None;
        }
        let line = &last_lines.lines[ix];
        let (operations, layer) = (&last.paint_operations, line.layer as usize);
        let moved = if line.inputs.origin.y == inputs.origin.y && line.inputs.clip == inputs.clip {
            None
        } else {
            let bounds = operations.layer_bounds(layer)?;
            Some(line.moved_to(inputs, layout, boundaries.len() + 1, bounds, scale_factor)?)
        };
        record
            .paint_operations
            .repeat_glyph_layer(operations, layer, moved)?;
        let hides_glyphs = line.hides_glyphs;
        self.nest_layer();
        Some(hides_glyphs)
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
            glyph_generation: self.glyph_cache.generation,
        };
        let records = &mut self.rendered_frame.records;
        let repeated =
            records.repeat_line(layout, line.boundaries, &inputs, runs, self.scale_factor);
        let hides_glyphs = match repeated {
            Some(hides_glyphs) => hides_glyphs,
            None => {
                self.glyph_cache.hides_glyphs = false;
                paint(self)?;
                self.glyph_cache.hides_glyphs
            }
        };
        let record = self.rendered_frame.records.current();
        if record.paint_operations.ends_with_glyph_layer(layer)
            && let Some(lines) = &mut record.painted_lines
        {
            lines.push(layout, line.boundaries, inputs, runs, layer, hides_glyphs);
        }
        Ok(())
    }

    /// Notes that the line that is being painted can have glyphs above or below the clip.
    pub(crate) fn note_hidden_glyphs(&mut self) {
        self.glyph_cache.hides_glyphs = true;
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AnyView, App, AppContext as _, AtlasKey, AtlasTile, Bounds, ContentMask, Context, Entity,
        Global, Hsla, IntoElement, ParentElement as _, Pixels, Point, Render, StyleRefinement,
        Styled as _, TestAppContext, TextAlign, TextRenderingMode, TextRun, TileId, UnderlineStyle,
        VisualTestContext, Window, WindowBackgroundAppearance, black, blue, canvas, div, fill,
        font, point, px, red, size, text_system::font_resolution_tests::CountingTextSystem,
    };
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use std::{
        collections::HashSet,
        sync::{Arc, atomic::Ordering::SeqCst},
    };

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
                "^word^",
                "~word~",
                "words in a row \u{1f600}",
            ];
            let mut pixels = |max| px(rng.random_range(0..max * 4) as f32 / 4.);
            let quad = Bounds::new(point(pixels(100), pixels(100)), size(px(30.), px(10.)));
            Self {
                origin: point(pixels(50), pixels(100)),
                line_height: px(20.) + pixels(2),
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
        page: AnyView,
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
        open(Page::default(), Arc::new(CountingTextSystem::new(1)), cx)
    }

    /// Opens a window with `page` as a cached view.
    fn open<V: Render>(
        page: V,
        text_system: Arc<CountingTextSystem>,
        cx: &TestAppContext,
    ) -> (VisualTestContext, Entity<V>) {
        let mut cx = cx.new_app_builder().with_text_system(text_system).build();
        let page = cx.new(|_| page);
        let window = cx.add_window(|_, _| Root {
            page: page.clone().into(),
            is_page_hidden: false,
        });
        (VisualTestContext::from_window(window.into(), &cx), page)
    }

    /// Lets the next frame paint the page again, alone or with the whole window.
    fn invalidate(page: &Entity<Page>, refreshes: bool, window: &mut Window, cx: &mut App) {
        match refreshes {
            true => window.refresh(),
            false => page.update(cx, |_, cx| cx.notify()),
        }
    }

    /// Paints the page again and returns how many glyphs were copied, and how many there are.
    fn repaint(page: &Entity<Page>, cx: &mut VisualTestContext) -> (usize, usize) {
        repaint_or_refresh(page, false, cx)
    }

    /// Like [`repaint`], but can also refresh the window.
    fn repaint_or_refresh(
        page: &Entity<Page>,
        refreshes: bool,
        cx: &mut VisualTestContext,
    ) -> (usize, usize) {
        cx.update(|window, cx| {
            invalidate(page, refreshes, window, cx);
            // Glyphs that aren't copied get this tile from the cache.
            let new_tile = page.update(cx, |page, _| {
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

    /// Keeps the lines painted until now from being copied.
    fn forget_lines(cx: &mut VisualTestContext) {
        cx.update(|window, _| window.glyph_cache.generation += 1);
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
            ("line height", |line| line.line_height += px(2.)),
            ("alignment", |line| line.align = TextAlign::Right),
            ("width", |line| line.width -= px(50.)),
            ("opacity", |line| line.opacity = 0.5),
            ("clip on the left", |line| line.clip.origin.x += px(1.)),
            ("clip on the right", |line| line.clip.size.width -= px(1.)),
            ("clip through it", |line| line.clip.size.height = px(30.)),
        ];
        let (mut cx, page) = open_page(cx);
        for (wraps, align) in [(false, TextAlign::Center), (true, TextAlign::Left)] {
            for (name, change) in changes {
                for refreshes in [false, true] {
                    let line = Line {
                        wraps,
                        align,
                        ..Line::default()
                    };
                    page.update(&mut cx, |page, _| {
                        page.lines = vec![line];
                        page.in_one_layer = wraps;
                    });
                    forget_lines(&mut cx);
                    repaint_or_refresh(&page, !refreshes, &mut cx);
                    let (copied, count) = repaint_or_refresh(&page, refreshes, &mut cx);
                    assert!(copied == count && count > 10);
                    page.update(&mut cx, |page, _| change(&mut page.lines[0]));
                    let (copied, _) = repaint_or_refresh(&page, refreshes, &mut cx);
                    assert_eq!(copied, 0, "{name}, wraps: {wraps}, refreshes: {refreshes}");
                }
            }
        }
        cx.quit();
    }

    #[gpui::test]
    fn scrolled_lines_are_copied_if_they_are_whole(cx: &mut TestAppContext) {
        let (mut cx, page) = open_page(cx);
        // The letters of a row are 17 to 22 px below its top, so the clip cuts the first line and
        // the sixth one, and hides the last one.
        let line = |ix: usize| Line {
            text: "words",
            origin: point(px(ix as f32), px(ix as f32 * 20.)),
            clip: Bounds::new(point(px(0.), px(20.)), size(px(250.), px(100.))),
            ..Line::default()
        };
        page.update(&mut cx, |page, _| page.lines = (0..7).map(line).collect());
        repaint(&page, &mut cx);
        let mut scroll = |distance: f32, clip: f32| {
            page.update(&mut cx, |page, _| {
                for line in &mut page.lines {
                    line.origin.y += px(distance);
                    line.clip.size.height += px(clip);
                }
            });
            let (copied, count) = repaint(&page, &mut cx);
            (copied / 5, count / 5)
        };
        assert_eq!(scroll(0., 0.), (6, 6));
        assert_eq!(scroll(1., 0.), (4, 6));
        // The first line is above the clip now. The sixth one is whole, but it was cut before.
        assert_eq!(scroll(-10., 0.), (4, 5));
        // Half a device pixel is rounded away.
        assert_eq!(scroll(0.25, 0.), (5, 5));
        assert_eq!(scroll(0.25, 30.), (5, 6));
        assert_eq!(scroll(0., -40.), (4, 5));
        cx.quit();
    }

    #[gpui::test]
    fn copied_lines_at_half_a_device_pixel_are_where_they_would_be_painted(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, page) = open_page(cx);
        cx.simulate_scale_factor_change(1.5);
        for step in 0..20 {
            let top = px(20. + step as f32 * 0.5);
            let scroll = |scrolled: i32, cx: &mut VisualTestContext| {
                let line = Line {
                    origin: point(px(10.), top - px(scrolled as f32 / 1.5)),
                    ..Line::default()
                };
                page.update(cx, |page, _| page.lines = vec![line]);
                let (copied, count) = repaint(&page, cx);
                (copied == count, picture(cx))
            };
            for scrolled in 1..=20 {
                scroll(0, &mut cx);
                let (is_copied, copied) = scroll(scrolled, &mut cx);
                assert!(is_copied, "top={top:?}, scrolled={scrolled}");
                forget_lines(&mut cx);
                assert!(
                    copied == scroll(scrolled, &mut cx).1,
                    "top={top:?}, scrolled={scrolled}"
                );
            }
        }
        cx.quit();
    }

    #[gpui::test]
    fn lines_that_hid_glyphs_are_painted_anew(cx: &mut TestAppContext) {
        let (mut cx, page) = open_page(cx);
        let line = |text, y: f32, color| Line {
            text,
            colors: [color; 2],
            origin: point(px(10.), px(y)),
            line_height: px(80.),
            width: px(60.),
            wraps: true,
            clip: Bounds::new(point(px(0.), px(20.)), size(px(250.), px(180.))),
            ..Line::default()
        };
        // The letters are 47 to 52 px below the top of a row, and the `^` is 31 to 36 px below it.
        let lines = [
            // The `^` is above the clip. In the second one, the line before shows it.
            ("^word", -20., None),
            ("^word", -20., Some(line("^word", 60., blue()))),
            // The first row is above the clip.
            ("word word", -90., None),
            // The emoji in the second row is below the clip.
            ("word \u{1f600}", 100., None),
        ];
        // At first, the hidden glyphs have no tiles.
        for (text, y, line_before) in lines.iter().chain(&lines) {
            // The second time, the line is copied without them.
            for y in [*y, *y, 30.] {
                page.update(&mut cx, |page, _| {
                    page.lines = line_before.iter().cloned().collect();
                    page.lines.push(line(text, y, black()));
                });
                repaint(&page, &mut cx);
            }
            let scrolled = picture(&mut cx);
            forget_lines(&mut cx);
            repaint(&page, &mut cx);
            assert!(scrolled == picture(&mut cx), "{text}");
        }
        cx.quit();
    }

    #[gpui::test]
    fn lines_are_painted_anew_after_the_atlas_lost_glyphs(cx: &mut TestAppContext) {
        let (mut cx, page) = open_page(cx);
        page.update(&mut cx, |page, _| page.lines = vec![Line::default()]);
        for refreshes in [false, true] {
            repaint(&page, &mut cx);
            assert!(repaint(&page, &mut cx).0 > 0);
            cx.update(|window, cx| {
                window
                    .sprite_atlas
                    .remove_where(&mut |key| matches!(key, AtlasKey::Glyph(_)));
                invalidate(&page, refreshes, window, cx);
                window.draw(cx).clear(cx);
                let sprites = window.rendered_frame.scene.monochrome_sprites.clone();
                window.refresh_glyphs();
                window.draw(cx).clear(cx);
                assert_eq!(sprites, window.rendered_frame.scene.monochrome_sprites);
            });
        }
        cx.quit();
    }

    #[gpui::test]
    fn copied_glyphs_are_still_in_the_atlas(cx: &mut TestAppContext) {
        let mut rng = StdRng::seed_from_u64(0);
        let (mut cx, page) = open_page(cx);
        for step in 0..400 {
            page.update(&mut cx, |page, _| change(page, &mut rng));
            if rng.random_ratio(1, 10) {
                toggle_page(&mut cx);
            }
            cx.update(|window, cx| {
                match rng.random_range(0..6) {
                    0 => window.sprite_atlas.remove_where(&mut |key| {
                        matches!(key, AtlasKey::Glyph(_)) && rng.random_ratio(1, 20)
                    }),
                    // At its end, the frame evicts glyphs that it doesn't show.
                    1 => {
                        let cache = &mut window.glyph_cache;
                        cache.added_tile_bytes = cache.max_added_tile_bytes + 1;
                    }
                    _ => {}
                }
                invalidate(&page, rng.random(), window, cx);
                window.draw(cx).clear(cx);

                let atlas = &window.sprite_atlas;
                let mut keys = Vec::new();
                atlas.remove_where(&mut |key| {
                    keys.push(key.clone());
                    false
                });
                let tiles: HashSet<_> = keys
                    .into_iter()
                    .filter_map(|key| atlas.get_or_insert_with(key, &mut || Ok(None)).unwrap())
                    .map(|tile| tile.tile_id)
                    .collect();
                for sprite in &window.rendered_frame.scene.monochrome_sprites {
                    assert!(tiles.contains(&sprite.tile.tile_id), "step {step}");
                }
            });
        }
        cx.quit();
    }

    #[gpui::test]
    fn refreshed_text_has_the_color_of_a_new_theme(cx: &mut TestAppContext) {
        struct Theme(Hsla);
        impl Global for Theme {}

        struct Message;
        impl Render for Message {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let text_color = cx.try_global::<Theme>().map_or(black(), |theme| theme.0);
                div()
                    .child(div().text_color(red()).child("name"))
                    .child(div().text_color(text_color).child("words"))
            }
        }

        let (mut cx, _) = open(Message, Arc::new(CountingTextSystem::new(1)), cx);
        for color in [black(), blue(), black()] {
            cx.update(|_, cx| {
                cx.set_global(Theme(color));
                cx.refresh_windows();
            });
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let sprites = &window.rendered_frame.scene.monochrome_sprites;
                let colors = sprites.iter().map(|sprite| sprite.color);
                let reds = colors.clone().filter(|shown| *shown == red()).count();
                let themed = colors.filter(|shown| *shown == color).count();
                assert_eq!([reds, themed, sprites.len()], [4, 5, 9]);
            });
        }
        cx.quit();
    }

    #[gpui::test]
    fn lines_are_painted_anew_when_glyphs_look_different(cx: &mut TestAppContext) {
        let text_system = Arc::new(CountingTextSystem::new(1));
        let (mut cx, page) = open(Page::default(), text_system.clone(), cx);
        page.update(&mut cx, |page, _| page.lines = vec![Line::default()]);
        let are_lines_copied = |cx: &mut VisualTestContext| {
            let (copied, count) = repaint_or_refresh(&page, true, cx);
            copied == count && count > 10
        };
        let draw = |window: &mut Window, cx: &mut App| {
            window.draw(cx).clear(cx);
            let scene = &window.rendered_frame.scene;
            (
                scene.monochrome_sprites.clone(),
                scene.subpixel_sprites.clone(),
            )
        };
        repaint(&page, &mut cx);
        assert!(are_lines_copied(&mut cx));
        let mut last = cx.update(|window, cx| {
            window.refresh_glyphs();
            draw(window, cx)
        });
        let mut check = |change: &str, cx: &mut VisualTestContext| {
            let [shown, painted] = cx.update(|window, cx| {
                window.refresh();
                let shown = draw(window, cx);
                window.refresh_glyphs();
                [shown, draw(window, cx)]
            });
            assert!(shown == painted, "{change}");
            assert!(shown != last, "{change}");
            last = shown;
        };

        cx.update(|_, cx| cx.set_font_smoothing(false));
        check("font smoothing", &mut cx);
        cx.platform_window()
            .simulate_subpixel_rendering_support(true);
        cx.update(|window, cx| draw(window, cx));
        cx.update(|_, cx| cx.set_text_rendering_mode(TextRenderingMode::Subpixel));
        check("rendering mode", &mut cx);
        cx.platform_window()
            .simulate_subpixel_rendering_support(false);
        check("support for subpixel rendering", &mut cx);
        cx.platform_window()
            .simulate_subpixel_rendering_support(true);
        cx.update(|_, cx| cx.set_text_rendering_mode(TextRenderingMode::PlatformDefault));
        cx.update(|window, cx| draw(window, cx));
        text_system.recommends_subpixel.store(true, SeqCst);
        cx.platform_window().force_frame();
        check("the system's rendering mode", &mut cx);
        cx.update(|window, _| {
            window.set_background_appearance(WindowBackgroundAppearance::Transparent);
        });
        check("a transparent background", &mut cx);
        cx.simulate_scale_factor_change(1.);
        check("the scale factor of another display", &mut cx);
        assert!(are_lines_copied(&mut cx));
        cx.text_system().add_fonts(Vec::new()).unwrap();
        // The text keeps its font, but its letters could come from the new one now.
        text_system.returned_font_id.store(1, SeqCst);
        let (copied, _) = repaint_or_refresh(&page, true, &mut cx);
        assert_eq!(copied, 0, "an added font");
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
        let text_system = CountingTextSystem::new(1);
        text_system.recommends_subpixel.store(true, SeqCst);
        let (mut cx, page) = open(Page::default(), Arc::new(text_system), cx);
        let mut copied = 0;
        for step in 0..400 {
            if step % 50 == 0 {
                cx.platform_window()
                    .simulate_subpixel_rendering_support(step % 100 == 0);
                cx.simulate_scale_factor_change([1., 2., 1.25, 1.5][step / 50 % 4]);
            }
            page.update(&mut cx, |page, _| {
                for _ in 0..rng.random_range(0..4) {
                    change(page, &mut rng);
                }
            });
            if rng.random_ratio(1, 10) {
                toggle_page(&mut cx);
            }
            copied += repaint_or_refresh(&page, rng.random(), &mut cx).0;
            let repeated = picture(&mut cx);
            forget_lines(&mut cx);
            repaint(&page, &mut cx);
            assert!(repeated == picture(&mut cx), "step {step}");
        }
        assert!(copied > 10_000, "{copied}");
        cx.quit();
    }

    /// Hides the page, or shows it again.
    fn toggle_page(cx: &mut VisualTestContext) {
        let root = cx.update(|window, _| window.root::<Root>().flatten().unwrap());
        root.update(cx, |root, cx| {
            root.is_page_hidden = !root.is_page_hidden;
            cx.notify();
        });
    }

    fn change(page: &mut Page, rng: &mut StdRng) {
        let lines = &mut page.lines;
        let ix = rng.random_range(0..lines.len().max(1));
        let mut pixels = |min, max| px(rng.random_range(min..max) as f32 / 4.);
        let (step, top, height) = (pixels(-20, 20), pixels(0, 160), pixels(0, 480));
        match rng.random_range(0..12) {
            0..=3 if lines.len() < 30 => lines.insert(ix, Line::random(rng)),
            _ if lines.is_empty() => {}
            0..=4 => drop(lines.remove(ix)),
            5 => lines[ix].colors[1] = blue(),
            6 => lines[ix].opacity = [0., 0.5, 1.][rng.random_range(0..3)],
            7 => lines[ix].clip.size.height = height,
            8 => lines[ix].clip.origin.y = top,
            9 | 10 => lines.iter_mut().for_each(|line| line.origin.y += step),
            _ => page.in_one_layer = !page.in_one_layer,
        }
    }
}
