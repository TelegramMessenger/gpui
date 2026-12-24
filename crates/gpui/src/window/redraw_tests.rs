//! How much of a window is drawn again after an event, and how much work a frame repeats.

use crate::*;
use futures::channel::oneshot;
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    hash::{Hash, Hasher},
    mem,
    // Not the attribute of this crate, which expands to this one.
    prelude::v1::test,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

/// A cached view that counts its renders.
struct Pane {
    renders: usize,
    content: Rc<dyn Fn(&mut Window, &mut Context<Pane>) -> AnyElement>,
}

impl Render for Pane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let content = self.content.clone();
        content(window, cx)
    }
}

/// Draws its panes below each other, 200px wide and 50px high.
struct Page(Vec<Entity<Pane>>);

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let style = || StyleRefinement::default().w(px(200.)).h(px(50.));
        div()
            .size_full()
            .children(self.0.iter().map(|pane| pane.clone().cached(style())))
    }
}

struct TestPage {
    panes: Vec<Entity<Pane>>,
    cx: VisualTestContext,
}

impl TestPage {
    fn open(cx: &mut TestAppContext) -> Self {
        let window = cx.add_window(|_, _| Page(Vec::new()));
        let cx = VisualTestContext::from_window(window.into(), cx);
        let panes = Vec::new();
        Self { panes, cx }
    }

    fn pane<E: IntoElement>(
        mut self,
        content: impl Fn(&mut Window, &mut Context<Pane>) -> E + 'static,
    ) -> Self {
        let pane = self.cx.new(|_| Pane {
            renders: 0,
            content: Rc::new(move |window, cx| content(window, cx).into_any_element()),
        });
        self.panes.push(pane);
        let panes = self.panes.clone();
        self.cx
            .update(|window, cx| window.replace_root(cx, |_, _| Page(panes)));
        self.settle();
        self
    }

    /// Runs what is ready and draws a frame. A frame reuses views that weren't invalidated.
    fn settle(&mut self) {
        self.cx.run_until_parked();
        self.cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn renders(&mut self) -> Vec<usize> {
        self.settle();
        let panes = self.panes.iter();
        self.cx
            .read(|cx| panes.map(|pane| pane.read(cx).renders).collect())
    }

    /// How often each pane was drawn because of `event`.
    fn renders_after(&mut self, event: impl FnOnce(&mut VisualTestContext)) -> Vec<usize> {
        let before = self.renders();
        event(&mut self.cx);
        let after = self.renders();
        std::iter::zip(before, after)
            .map(|(before, after)| after - before)
            .collect()
    }

    fn move_to(&mut self, x: f32, y: f32) -> Vec<usize> {
        self.renders_after(|cx| cx.simulate_mouse_move(at(x, y), None, Modifiers::none()))
    }
}

fn at(x: f32, y: f32) -> Point<Pixels> {
    point(px(x), px(y))
}

#[gpui::test]
fn setting_the_same_drag_cursor_keeps_cached_views(cx: &mut TestAppContext) {
    let mut page = TestPage::open(cx)
        .pane(|_, _| {
            let drag = div().id("drag").size_full();
            drag.on_drag((), |_, _, _, cx| cx.new(|_| Empty))
        })
        .pane(|_, _| div());
    page.move_to(10., 10.);
    page.renders_after(|cx| {
        cx.simulate_mouse_down(at(10., 10.), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(at(30., 10.), MouseButton::Left, Modifiers::none());
    });
    let mut set = |style| {
        page.renders_after(|cx| {
            cx.update(|window, cx| {
                assert!(cx.set_active_drag_cursor_style(style, window));
                assert_eq!(cx.active_drag_cursor_style(), Some(style));
            })
        })
    };
    assert_eq!(set(CursorStyle::DragCopy), [1, 1]);
    assert_eq!(set(CursorStyle::DragCopy), [0, 0]);
    assert_eq!(set(CursorStyle::DragLink), [1, 1]);
}

#[gpui::test]
fn interactive_text_without_a_hover_listener_redraws_only_at_link_edges(cx: &mut TestAppContext) {
    let text = StyledText::new("first and second");
    let layout = Rc::new(RefCell::new(text.layout().clone()));
    let mut page = TestPage::open(cx).pane({
        let layout = layout.clone();
        move |_, _| {
            let text = StyledText::new("first and second");
            *layout.borrow_mut() = text.layout().clone();
            InteractiveText::new("message", text).on_click(vec![10..16], |_, _, _| {})
        }
    });
    let positions: Vec<_> = (0..16)
        .map(|ix| layout.borrow().position_for_index(ix).unwrap() + at(1., 1.))
        .collect();
    let mut hover = |ix: usize| {
        let position: Point<Pixels> = positions[ix];
        let renders = page.move_to(position.x.into(), position.y.into());
        let cursor = page
            .cx
            .update(|window, _| window.rendered_frame.cursor_style(window));
        (renders[0], cursor)
    };

    hover(0);
    for ix in 1..10 {
        assert_eq!(hover(ix), (0, None), "before the link at {ix}");
    }
    assert_eq!(hover(10), (1, Some(CursorStyle::PointingHand)));
    for ix in 11..16 {
        let expected = (0, Some(CursorStyle::PointingHand));
        assert_eq!(hover(ix), expected, "on the link at {ix}");
    }
    assert_eq!(hover(9), (1, None), "after leaving the link");
}

#[gpui::test]
fn a_hover_listener_of_interactive_text_still_redraws_for_each_character(cx: &mut TestAppContext) {
    let mut page = TestPage::open(cx).pane(|_, _| {
        InteractiveText::new("message", StyledText::new("first")).on_hover(|_, _, _, _| {})
    });
    let y = 5.;
    page.move_to(1., y);
    assert_eq!(page.move_to(1., 200.), [1]);
    assert_eq!(page.move_to(1., y), [1]);
}

#[gpui::test]
async fn showing_a_tooltip_keeps_the_other_cached_views(cx: &mut TestAppContext) {
    struct Label;

    impl Render for Label {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size(px(10.)).debug_selector(|| "tooltip".into())
        }
    }

    let mut page = TestPage::open(cx)
        .pane(|_, _| {
            let button = div().id("button").size_full();
            button.tooltip(|_, cx| cx.new(|_| Label).into())
        })
        .pane(|_, _| div());
    page.move_to(10., 10.);
    let shown = page.renders_after(|cx| {
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    });
    assert!(page.cx.debug_bounds("tooltip").is_some());
    assert_eq!(shown, [1, 0]);

    let hidden = page.move_to(10., 200.);
    assert!(page.cx.debug_bounds("tooltip").is_none());
    assert_eq!(hidden[1], 0);
}

#[gpui::test]
fn a_key_press_or_mouse_move_redraws_only_the_views_that_show_hover(cx: &mut TestAppContext) {
    let focus = cx.update(|cx| cx.focus_handle());
    let last_input = Rc::new(Cell::new(false));
    // Wider while hovered. Only an element with an ID can change its layout.
    let row = |name: &'static str| {
        move |_: &mut Window, _: &mut Context<Pane>| {
            div()
                .id(name)
                .debug_selector(move || name.into())
                .size(px(40.))
                .hover(|style| style.w(px(80.)).bg(red()))
        }
    };
    let mut page = TestPage::open(cx)
        .pane(row("hovered"))
        .pane(row("other"))
        .pane(|_, _| div().size_full().hover(|style| style.bg(red())))
        .pane({
            let focus = focus.clone();
            move |_, _| {
                div()
                    .track_focus(&focus)
                    .debug_selector(|| "field".into())
                    .size(px(40.))
                    .focus_visible(|style| style.w(px(80.)))
            }
        })
        .pane({
            let last_input = last_input.clone();
            move |window, _| {
                last_input.set(window.last_input_was_keyboard());
                div()
            }
        });
    page.cx.update(|window, cx| {
        window.activate_window();
        focus.focus(window, cx);
    });
    page.move_to(10., 10.);
    page.move_to(11., 10.);
    page.settle();

    let check = |page: &mut TestPage, keyboard: bool, step: &str| {
        let width = |name, page: &mut TestPage| page.cx.debug_bounds(name).unwrap().size.width;
        assert_eq!(last_input.get(), keyboard, "{step}");
        let quads = page
            .cx
            .update(|window, _| window.rendered_frame.scene.quads.len());
        assert_eq!(quads, usize::from(!keyboard), "hover paint, {step}");
        assert_eq!(width("other", page), px(40.), "{step}");
        let field = if keyboard { px(80.) } else { px(40.) };
        assert_eq!(width("field", page), field, "{step}");
    };
    check(&mut page, false, "at the start");
    for round in 0..3 {
        let renders = page.renders_after(|cx| cx.simulate_keystrokes("a"));
        check(&mut page, true, "after a key");
        assert_eq!(renders[1..], [0, 0, 1, 1], "after a key, round {round}");
        assert!(renders[0] > 0);

        let renders = page.renders_after(|cx| cx.simulate_keystrokes("b"));
        assert_eq!(renders, [0; 5], "after another key, round {round}");

        let renders = page.move_to(12. + round as f32, 10.);
        check(&mut page, false, "after a move");
        assert_eq!(renders[1..], [0, 0, 1, 1], "after a move, round {round}");
        assert!(renders[0] > 0);
    }

    page.cx.simulate_modifiers_change(Modifiers::shift());
    let renders = page.renders_after(|cx| cx.simulate_modifiers_change(Modifiers::none()));
    check(&mut page, true, "after a modifier tap");
    assert_eq!(renders[1..], [0, 0, 1, 1], "after a modifier tap");

    // The move that shows hover again can also end on another row.
    page.move_to(10., 60.);
    let hovered_rows = page.cx.update(|window, _| {
        let quads = &window.rendered_frame.scene.quads;
        quads
            .iter()
            .map(|quad| quad.bounds.origin.y.0)
            .collect::<Vec<_>>()
    });
    assert!(
        matches!(hovered_rows[..], [y] if y > 0.),
        "{hovered_rows:?}"
    );
}

#[derive(Clone)]
struct Photo {
    id: usize,
    loaded: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

impl Photo {
    fn new(id: usize) -> (Self, oneshot::Sender<()>) {
        let (sender, receiver) = oneshot::channel();
        let loaded = Arc::new(Mutex::new(Some(receiver)));
        (Self { id, loaded }, sender)
    }
}

impl Hash for Photo {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

struct PhotoAsset;

impl Asset for PhotoAsset {
    type Source = Photo;
    type Output = usize;

    fn load(photo: Photo, _: &mut App) -> impl Future<Output = usize> + Send + 'static {
        let loaded = photo.loaded.lock().unwrap().take();
        async move {
            loaded.expect("loaded once").await.ok();
            photo.id
        }
    }
}

#[gpui::test]
fn a_late_asset_redraws_only_views_whose_frame_uses_it(cx: &mut TestAppContext) {
    for in_paint in [false, true] {
        let (scrolled_away, scrolled_away_loaded) = Photo::new(usize::from(in_paint) * 2);
        let (visible, visible_loaded) = Photo::new(usize::from(in_paint) * 2 + 1);
        let shown = Rc::new(Cell::new(true));
        let photo = |source: Photo, shown: Rc<Cell<bool>>| {
            move |_: &mut Window, _: &mut Context<Pane>| {
                let source = shown.get().then(|| source.clone());
                let load = move |in_this_phase: bool, window: &mut Window, cx: &mut App| {
                    if let Some(source) = source.as_ref().filter(|_| in_this_phase) {
                        window.use_asset::<PhotoAsset>(source, cx);
                    }
                };
                let paint = load.clone();
                canvas(
                    move |_, window, cx| load(!in_paint, window, cx),
                    move |_, _, window, cx| paint(in_paint, window, cx),
                )
            }
        };
        let mut page = TestPage::open(cx)
            .pane(photo(scrolled_away.clone(), shown.clone()))
            .pane(photo(visible, Rc::new(Cell::new(true))));

        shown.set(false);
        let panes = page.panes.clone();
        let renders = page.renders_after(|cx| panes[0].update(cx, |_, cx| cx.notify()));
        assert_eq!(renders, [1, 0]);
        let renders = page.renders_after(|_| scrolled_away_loaded.send(()).unwrap());
        assert_eq!(renders, [0, 0], "nothing draws this photo anymore");
        let photo = page
            .cx
            .update(|_, cx| cx.fetch_asset::<PhotoAsset>(&scrolled_away));
        assert_eq!(photo, Some(scrolled_away.id));

        let renders = page.renders_after(|_| visible_loaded.send(()).unwrap());
        assert_eq!(renders, [0, 1], "a reused view waits for its photo");
    }
}

#[gpui::test]
fn a_pending_asset_is_not_an_entity_leak(cx: &mut TestAppContext) {
    let (photo, _loaded) = Photo::new(0);
    cx.update(|cx| {
        let snapshot = cx.leak_detector_snapshot();
        assert_eq!(cx.fetch_asset::<PhotoAsset>(&photo), None);
        cx.assert_no_new_leaks(&snapshot);
    });
}

/// Lays text out like [`NoopTextSystem`] and counts the bytes.
#[derive(Default)]
struct CountingTextSystem(Mutex<usize>);

impl PlatformTextSystem for CountingTextSystem {
    fn add_fonts(&self, _: Vec<Cow<'static, [u8]>>) -> anyhow::Result<()> {
        Ok(())
    }

    fn all_font_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn font_id(&self, font: &Font) -> anyhow::Result<FontId> {
        NoopTextSystem.font_id(font)
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        NoopTextSystem.font_metrics(font_id)
    }

    fn typographic_bounds(&self, font_id: FontId, glyph: GlyphId) -> anyhow::Result<Bounds<f32>> {
        NoopTextSystem.typographic_bounds(font_id, glyph)
    }

    fn advance(&self, font_id: FontId, glyph: GlyphId) -> anyhow::Result<Size<f32>> {
        NoopTextSystem.advance(font_id, glyph)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        NoopTextSystem.glyph_for_char(font_id, ch)
    }

    fn glyph_raster_bounds(
        &self,
        glyph: &RenderGlyphParams,
    ) -> anyhow::Result<Bounds<DevicePixels>> {
        NoopTextSystem.glyph_raster_bounds(glyph)
    }

    fn rasterize_glyph(
        &self,
        glyph: &RenderGlyphParams,
        bounds: Bounds<DevicePixels>,
    ) -> anyhow::Result<(Size<DevicePixels>, Vec<u8>)> {
        NoopTextSystem.rasterize_glyph(glyph, bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        *self.0.lock().unwrap() += text.len();
        NoopTextSystem.layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, size: Pixels) -> TextRenderingMode {
        NoopTextSystem.recommended_rendering_mode(font_id, size)
    }
}

#[gpui::test]
fn truncating_a_long_line_shapes_only_its_start(cx: &mut TestAppContext) {
    let window = cx.add_window(|_, _| Empty);
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let text_system = Arc::new(CountingTextSystem::default());
    cx.update(|window, _| {
        let text_system = Arc::new(TextSystem::new(text_system.clone()));
        window.text_system = Rc::new(WindowTextSystem::new(text_system));
    });
    let mut shown_in = |width: f32, source: &str, overflow: &TextOverflow| {
        let text = StyledText::new(SharedString::new(source));
        let layout = text.layout().clone();
        cx.draw(at(0., 0.), size(px(width), px(100.)), |_, _| {
            let preview = div()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(20.))
                .text_overflow(overflow.clone());
            div().w_full().flex().child(preview.child(text))
        });
        (
            layout.text(),
            mem::take(&mut *text_system.0.lock().unwrap()),
        )
    };
    let end = TextOverflow::Truncate("…".into());
    let start = TextOverflow::TruncateStart("…".into());
    let middle = TextOverflow::TruncateMiddle("…".into());
    let first = |text: &str| text.chars().take(4).collect::<String>();
    let last = |text: &str| text.chars().rev().take(4).collect::<String>();

    for word in ["abc ", "abcdefghijkl", "привет мир ", "a  é日本 "] {
        let long = word.repeat(4000 / word.len());
        // Too short for its start to be shaped on its own.
        let short = word.repeat(300 / word.len());
        for overflow in [&end, &start, &middle] {
            let (text, shaped) = shown_in(200., &long, overflow);
            let (short_text, _) = shown_in(200., &short, overflow);
            assert_eq!(first(&text), first(&short_text), "{overflow:?}");
            assert_eq!(last(&text), last(&short_text), "{overflow:?}");
            assert!(shaped < 700, "{shaped} bytes of {word:?}, {overflow:?}");
        }
        // Text that fits, and text of several lines, is shaped as a whole.
        assert_eq!(shown_in(200., word, &end).0, word);
        assert_eq!(shown_in(100_000., &long, &end).0, long);
        let lines = format!("{long}\n{long}");
        assert!(shown_in(100_000., &lines, &end).0.starts_with(&long));
    }

    let long = "abc ".repeat(1000);
    shown_in(200., &long, &end);
    for width in 201..210 {
        let (_, shaped) = shown_in(width as f32, &long, &end);
        assert!(shaped < 50, "{shaped} bytes at {width}px");
    }
}

/// Counts how often it was drawn in its state, and collects its IDs.
struct Stateful(Rc<RefCell<Vec<GlobalElementId>>>);

impl Element for Stateful {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some("stateful".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let id = id.unwrap();
        window.with_element_state(id, |draws: Option<usize>, _| {
            let draws = draws.unwrap_or_default();
            assert_eq!(draws, self.0.borrow().len());
            ((), draws + 1)
        });
        self.0.borrow_mut().push(id.clone());
        (window.request_layout(Style::default(), None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }
}

#[gpui::test]
fn an_element_with_state_shares_its_id_path_between_frames(cx: &mut TestAppContext) {
    let window = cx.add_window(|_, _| Empty);
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let drawn = Rc::new(RefCell::new(Vec::new()));
    for _ in 0..3 {
        cx.draw(at(0., 0.), size(px(10.), px(10.)), |_, _| {
            div().id("parent").child(Stateful(drawn.clone()))
        });
    }
    let drawn = drawn.borrow();
    assert_eq!(*drawn[0], ["parent".into(), "stateful".into()]);
    assert!(std::ptr::eq(&*drawn[0], &*drawn[1]));
    assert!(std::ptr::eq(&*drawn[0], &*drawn[2]));
}

#[test]
fn an_id_is_found_by_its_path_even_when_hashes_collide() {
    use crate::element::{ElementPath, PathHash};

    struct Path<'a>(&'a [ElementId], PathHash);

    impl ElementPath for Path<'_> {
        fn ids_and_hash(&self) -> (&[ElementId], PathHash) {
            (self.0, self.1)
        }
    }

    let id = GlobalElementId::new(&["list".into(), 1.into()]);
    let (ids, hash) = id.ids_and_hash();
    let known = std::collections::HashSet::from([id.clone()]);
    let find = |path: &dyn ElementPath| known.get(path).cloned();
    assert!(std::ptr::eq(ids, &*find(&Path(ids, hash)).unwrap()));
    assert!(find(&Path(&["list".into(), 2.into()], hash)).is_none());
}
