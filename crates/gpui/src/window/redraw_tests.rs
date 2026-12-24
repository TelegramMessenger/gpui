//! How much of a window is drawn again after an event, and how much work a frame repeats.

use crate::{prelude::FluentBuilder as _, *};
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
        cx.advance_clock(Duration::from_secs(1));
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

/// A root view that reacts to input like an application that draws its own hover, and counts its
/// renders, which is one for each frame.
struct Root {
    renders: Rc<Cell<usize>>,
    keys: Rc<Cell<usize>>,
    focus: FocusHandle,
    hover_style: bool,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders.set(self.renders.get() + 1);
        let keys = self.keys.clone();
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(move |_, _, _| keys.set(keys.get() + 1))
            .on_mouse_move(|_, _, _| {})
            .on_mouse_down(MouseButton::Left, |_, _, _| {})
            .on_drop(|_: &ExternalPaths, _, _| {})
            .child(canvas(|_, _, _| {}, |_, _, _, _| {}).size_full())
            .when(self.hover_style, |root| {
                root.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size(px(50.))
                        .hover(|style| style.bg(red())),
                )
            })
    }
}

struct TestRoot {
    view: Entity<Root>,
    renders: Rc<Cell<usize>>,
    keys: Rc<Cell<usize>>,
    cx: VisualTestContext,
}

impl TestRoot {
    fn open(cx: &mut TestAppContext, hover_style: bool) -> Self {
        let (renders, keys) = <(Rc<Cell<usize>>, Rc<Cell<usize>>)>::default();
        let (view, mut cx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            Root {
                renders: renders.clone(),
                keys: keys.clone(),
                focus,
                hover_style,
            }
        });
        cx.simulate_mouse_move(at(10., 10.), None, Modifiers::none());
        cx.simulate_mouse_move(at(11., 10.), None, Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        Self {
            view,
            renders,
            keys,
            cx,
        }
    }

    /// How many frames were drawn because of `event`.
    fn frames_after(&mut self, event: impl FnOnce(&mut VisualTestContext)) -> usize {
        let before = self.renders.get();
        event(&mut self.cx);
        self.cx.run_until_parked();
        self.cx.update(|window, cx| window.draw_if_dirty(cx));
        self.renders.get() - before
    }
}

#[gpui::test]
fn switching_between_mouse_and_keyboard_draws_no_frame_without_hover_styles(
    cx: &mut TestAppContext,
) {
    let mut root = TestRoot::open(cx, false);
    for round in 1..4 {
        let frames = root.frames_after(|cx| cx.simulate_keystrokes("a"));
        assert_eq!(frames, 0, "after a key, round {round}");
        assert_eq!(root.keys.get(), round);
        assert!(root.cx.update(|window, _| window.last_input_was_keyboard()));

        let position = at(11. + round as f32, 10.);
        let frames =
            root.frames_after(|cx| cx.simulate_mouse_move(position, None, Modifiers::none()));
        assert_eq!(frames, 0, "after a move, round {round}");
    }

    // A style that depends on the last input still gets its frame, also when it appears later.
    root.frames_after(|cx| cx.simulate_keystrokes("a"));
    let view = root.view.clone();
    root.frames_after(|cx| {
        view.update(cx, |root, cx| {
            root.hover_style = true;
            cx.notify();
        });
    });
    let quads = |root: &mut TestRoot| {
        let scene = |window: &mut Window, _: &mut App| window.rendered_frame.scene.quads.len();
        root.cx.update(scene)
    };
    assert_eq!(quads(&mut root), 0);
    let moved = |cx: &mut VisualTestContext| {
        cx.simulate_mouse_move(at(12., 10.), None, Modifiers::none());
    };
    assert!(root.frames_after(moved) > 0);
    assert_eq!(quads(&mut root), 1);
    assert!(root.frames_after(|cx| cx.simulate_keystrokes("a")) > 0);
    assert_eq!(quads(&mut root), 0);
}

#[gpui::test]
fn a_key_press_ends_hover_listeners_and_tooltips_without_hover_styles(cx: &mut TestAppContext) {
    let hovered = Rc::new(Cell::new(false));
    let mut page = TestPage::open(cx)
        .pane({
            let hovered = hovered.clone();
            move |_, _| {
                let hovered = hovered.clone();
                let button = div().id("button").size_full();
                button.on_hover(move |is_hovered, _, _| hovered.set(*is_hovered))
            }
        })
        .pane(|_, _| {
            let button = div().id("help").size_full();
            button.tooltip(|_, cx| {
                cx.new(|_| Pane {
                    renders: 0,
                    content: Rc::new(|_, _| {
                        let tooltip = div().size(px(10.));
                        tooltip
                            .debug_selector(|| "tooltip".into())
                            .into_any_element()
                    }),
                })
                .into()
            })
        });
    page.cx.update(|window, _| window.activate_window());
    page.cx
        .simulate_mouse_move(at(10., 10.), None, Modifiers::none());
    assert!(hovered.get());
    page.cx.simulate_keystrokes("a");
    assert!(!hovered.get());

    page.move_to(10., 60.);
    page.cx.advance_clock(Duration::from_secs(1));
    page.settle();
    assert!(page.cx.debug_bounds("tooltip").is_some());
    page.cx.simulate_keystrokes("a");
    page.cx.run_until_parked();
    page.cx.update(|window, cx| window.draw_if_dirty(cx));
    assert!(page.cx.debug_bounds("tooltip").is_none());
}

#[gpui::test]
fn leaving_and_entering_the_window_draws_no_frame_without_hover_styles(cx: &mut TestAppContext) {
    let mut root = TestRoot::open(cx, false);
    let leave = |cx: &mut VisualTestContext| {
        cx.simulate_event(MouseExitEvent {
            position: at(-1., 10.),
            pressed_button: None,
            modifiers: Modifiers::none(),
        });
    };
    let enter = |cx: &mut VisualTestContext| {
        cx.simulate_mouse_move(at(12., 10.), None, Modifiers::none());
    };
    for round in 1..4 {
        assert_eq!(root.frames_after(leave), 0, "left, round {round}");
        assert!(!root.cx.update(|window, _| window.is_window_hovered()));
        assert_eq!(root.frames_after(enter), 0, "entered, round {round}");
    }

    // A hover style still gets its frames.
    let view = root.view.clone();
    root.frames_after(|cx| {
        view.update(cx, |root, cx| {
            root.hover_style = true;
            cx.notify();
        });
    });
    let quads = |root: &mut TestRoot| {
        let scene = |window: &mut Window, _: &mut App| window.rendered_frame.scene.quads.len();
        root.cx.update(scene)
    };
    assert_eq!(quads(&mut root), 1);
    assert_eq!(root.frames_after(leave), 1);
    assert_eq!(quads(&mut root), 0);
    assert_eq!(root.frames_after(enter), 1);
    assert_eq!(quads(&mut root), 1);

    // So does a view that draws differently while the pointer is over the window.
    let shown = Rc::new(Cell::new(false));
    let mut page = TestPage::open(cx).pane({
        let shown = shown.clone();
        move |window, _| {
            shown.set(window.is_window_hovered());
            div()
        }
    });
    page.cx
        .simulate_mouse_move(at(10., 10.), None, Modifiers::none());
    page.settle();
    assert!(shown.get());
    page.renders_after(leave);
    assert!(!shown.get());
    page.renders_after(enter);
    assert!(shown.get());
}

#[gpui::test]
fn moving_the_window_on_the_screen_draws_no_frame(cx: &mut TestAppContext) {
    let mut root = TestRoot::open(cx, true);
    let origins = Rc::new(RefCell::new(Vec::new()));
    let view = root.view.clone();
    let _observer = root.cx.update(|window, cx| {
        let origins = origins.clone();
        view.update(cx, |_, cx| {
            cx.observe_window_bounds(window, move |_, window, _| {
                origins.borrow_mut().push(window.bounds().origin);
            })
        })
    });
    let bounds = root.cx.update(|window, _| window.bounds());
    let move_by = |x: f32, root: &mut TestRoot| {
        let to = Bounds::new(bounds.origin + at(x, 0.), bounds.size);
        let frames = root.frames_after(|cx| cx.update(|window, _| window.set_bounds(to, None)));
        assert_eq!(origins.take(), [to.origin]);
        frames
    };
    for step in 1..4 {
        assert_eq!(move_by(step as f32, &mut root), 0, "step {step}");
    }

    // The window moved away from under the pointer, which leaves the hovered element.
    let platform_window = root.cx.platform_window();
    platform_window.place_pointer(at(100., 10.));
    assert_eq!(move_by(10., &mut root), 1);
    assert_eq!(move_by(11., &mut root), 0);

    // Platforms report a window that was maximized without a new size as moved.
    for frames in [1, 0] {
        let maximized = root.frames_after(|_| platform_window.maximize_in_place());
        assert_eq!(maximized, frames);
    }

    let shown = Rc::new(Cell::new(Point::default()));
    let mut page = TestPage::open(cx).pane({
        let shown = shown.clone();
        move |window, _| {
            shown.set(window.bounds().origin);
            div()
        }
    });
    for x in [20., 30.] {
        let to = Bounds::new(at(x, 0.), bounds.size);
        page.renders_after(|cx| cx.update(|window, _| window.set_bounds(to, None)));
        assert_eq!(shown.get(), to.origin);
    }
}

#[gpui::test]
fn moving_files_from_another_application_draws_only_drag_over_styles(cx: &mut TestAppContext) {
    let pointer = Rc::new(Cell::new(Point::default()));
    let mut root = TestRoot::open(cx, false);
    let mut page = TestPage::open(cx)
        .pane({
            let pointer = pointer.clone();
            move |_, _| {
                let pointer = pointer.clone();
                div()
                    .size_full()
                    .drag_over::<ExternalPaths>(move |style, _, window, _| {
                        pointer.set(window.mouse_position());
                        style.bg(red())
                    })
            }
        })
        .pane(|_, _| div());
    let file_drop = |cx: &mut VisualTestContext, event| {
        cx.update(|window, cx| {
            window.dispatch_event(PlatformInput::FileDrop(event), cx);
        });
    };
    let enter = |cx: &mut VisualTestContext, position| {
        let paths = ExternalPaths(vec!["/tmp/a.png".into()].into());
        file_drop(cx, FileDropEvent::Entered { position, paths });
    };
    let drag_to = |cx: &mut VisualTestContext, position| {
        file_drop(cx, FileDropEvent::Pending { position });
    };

    assert!(root.frames_after(|cx| enter(cx, at(10., 10.))) > 0);
    for x in 12..15 {
        let position = at(x as f32, 10.);
        assert_eq!(root.frames_after(|cx| drag_to(cx, position)), 0);
    }
    let exited = root.frames_after(|cx| file_drop(cx, FileDropEvent::Exited));
    assert_eq!(exited, 1);

    enter(&mut page.cx, at(10., 60.));
    page.settle();
    let mut quads_at = |y: f32| {
        drag_to(&mut page.cx, at(10., y));
        page.cx.run_until_parked();
        page.cx.update(|window, cx| {
            window.draw_if_dirty(cx);
            window.rendered_frame.scene.quads.len()
        })
    };
    assert_eq!(quads_at(70.), 0);
    for y in [10., 20.] {
        assert_eq!(quads_at(y), 1);
        assert_eq!(pointer.get(), at(10., y));
    }
    assert_eq!(quads_at(70.), 0);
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
