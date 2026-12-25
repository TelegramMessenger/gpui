use crate::{
    self as gpui, AnyElement, AppContext as _, Context, Div, InteractiveElement as _,
    InteractiveText, IntoElement, ListAlignment, ListState, Modifiers, MouseButton,
    ParentElement as _, Refineable as _, Render, StatefulInteractiveElement as _, StyleRefinement,
    Styled as _, StyledText, TestAppContext, Window, canvas, container_query, div, image_cache,
    list, point, px, retain_all, util::FluentBuilder as _,
};
use std::{cell::Cell, rc::Rc, time::Duration};

#[gpui::test]
fn invisible_elements_do_not_block_the_mouse(cx: &mut TestAppContext) {
    struct View {
        overlay: fn() -> Div,
        clicks: Rc<Cell<usize>>,
    }

    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let clicks = self.clicks.clone();
            div()
                .size_full()
                .child(
                    div()
                        .id("button")
                        .size(px(50.))
                        .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                )
                .child((self.overlay)().absolute().inset_0())
        }
    }

    let overlays: [(fn() -> Div, usize); 4] = [
        (|| div().occlude(), 0),
        (|| div().occlude().invisible(), 1),
        (|| div().invisible().child(div().size_full().occlude()), 1),
        // The pointer shows this one.
        (
            || div().occlude().invisible().hover(|style| style.visible()),
            0,
        ),
    ];
    for (overlay, expected) in overlays {
        let clicks = Rc::new(Cell::new(0));
        let (_, cx) = &mut cx.add_window_view(|_, _| View {
            overlay,
            clicks: clicks.clone(),
        });
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
        assert_eq!(clicks.get(), expected);
    }
}

#[gpui::test]
fn contents_of_invisible_containers_do_not_block_the_mouse(cx: &mut TestAppContext) {
    fn button() -> AnyElement {
        div().size(px(20.)).occlude().into_any_element()
    }

    struct View {
        container: fn(StyleRefinement) -> AnyElement,
        style: StyleRefinement,
        clicks: Rc<Cell<usize>>,
    }

    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let clicks = self.clicks.clone();
            div()
                .size_full()
                .on_mouse_down(MouseButton::Left, move |_, _, _| {
                    clicks.set(clicks.get() + 1)
                })
                .child((self.container)(self.style.clone()))
        }
    }

    fn styled<E: IntoElement + crate::Styled>(
        mut element: E,
        style: StyleRefinement,
    ) -> AnyElement {
        element.style().refine(&style);
        element.into_any_element()
    }

    let containers: [(&str, fn(StyleRefinement) -> AnyElement); 5] = [
        ("div", |style| styled(div().child(button()), style)),
        ("canvas", |style| {
            let canvas = canvas(
                |bounds, window, cx| {
                    let mut button = button();
                    button.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                    button
                },
                |_, mut button, window, cx| button.paint(window, cx),
            );
            styled(canvas, style)
        }),
        ("container_query", |style| {
            styled(container_query(|_, _, _| button()), style)
        }),
        ("image_cache", |style| {
            styled(image_cache(retain_all("cache")).child(button()), style)
        }),
        ("list", |style| {
            let rows = ListState::new(1, ListAlignment::Top, px(0.));
            styled(list(rows, |_, _, _| button()), style)
        }),
    ];
    for (name, container) in containers {
        for (visible, expected) in [(true, 0), (false, 1)] {
            let clicks = Rc::new(Cell::new(0));
            let style = StyleRefinement::default().size(px(20.));
            let (_, cx) = &mut cx.add_window_view(|_, _| View {
                container,
                style: if visible { style } else { style.invisible() },
                clicks: clicks.clone(),
            });
            cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
            assert_eq!(clicks.get(), expected, "{name}, visible: {visible}");
        }
    }
}

#[gpui::test]
async fn tooltip_goes_away_when_the_element_around_it_turns_invisible(cx: &mut TestAppContext) {
    struct Tooltip(&'static str);

    impl Render for Tooltip {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let selector = self.0;
            div().size(px(20.)).debug_selector(|| selector.into())
        }
    }

    struct View {
        invisible: bool,
    }

    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .when(self.invisible, |this| this.invisible())
                .child(
                    div()
                        .id("button")
                        .size(px(50.))
                        .tooltip(|_, cx| cx.new(|_| Tooltip("button-tooltip")).into()),
                )
                .child(
                    InteractiveText::new("text", StyledText::new("some text"))
                        .tooltip(|_, _, cx| Some(cx.new(|_| Tooltip("text-tooltip")).into())),
                )
        }
    }

    for (position, tooltip) in [
        (point(px(10.), px(10.)), "button-tooltip"),
        (point(px(2.), px(55.)), "text-tooltip"),
    ] {
        let (view, cx) = &mut cx.add_window_view(|_, _| View { invisible: false });
        let set_invisible = |invisible: bool, cx: &mut crate::VisualTestContext| {
            view.update(&mut **cx, |view, cx| {
                view.invisible = invisible;
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds(tooltip).is_some()
        };
        cx.simulate_mouse_move(position, None, Modifiers::none());
        let shown = cx.executor().timer(Duration::from_secs(2));
        shown.await;
        cx.run_until_parked();
        assert!(set_invisible(false, cx), "{tooltip}");
        assert!(!set_invisible(true, cx), "{tooltip}");

        // It doesn't come back once the pointer has left.
        cx.simulate_mouse_move(point(px(300.), px(300.)), None, Modifiers::none());
        assert!(!set_invisible(true, cx), "{tooltip}");
        assert!(!set_invisible(false, cx), "{tooltip}");
    }
}

#[gpui::test]
fn an_invisible_drop_target_blocks_the_mouse_only_during_its_drag(cx: &mut TestAppContext) {
    struct DraggedFile;
    struct DraggedRow;

    struct View {
        // Whether the overlay has the style of a group, which is itself.
        group_style: bool,
        clicks: Rc<Cell<usize>>,
        row_drops: Rc<Cell<usize>>,
        file_drops: Rc<Cell<usize>>,
        file_over_button: Rc<Cell<bool>>,
    }

    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (clicks, row_drops) = (self.clicks.clone(), self.row_drops.clone());
            let (file_drops, file_over_button) =
                (self.file_drops.clone(), self.file_over_button.clone());
            div()
                .size_full()
                .child(
                    div()
                        .id("button")
                        .size(px(50.))
                        .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                        .on_drop::<DraggedRow>(move |_, _, _| row_drops.set(row_drops.get() + 1))
                        .drag_over::<DraggedFile>(move |style, _, _, _| {
                            file_over_button.set(true);
                            style
                        }),
                )
                .child(
                    div()
                        .id("file")
                        .size(px(50.))
                        .on_drag(DraggedFile, |_, _, _, cx| cx.new(|_| gpui::Empty)),
                )
                .child(
                    div()
                        .id("row")
                        .size(px(50.))
                        .on_drag(DraggedRow, |_, _, _, cx| cx.new(|_| gpui::Empty)),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size(px(50.))
                        .invisible()
                        .occlude()
                        .map(|overlay| {
                            if self.group_style {
                                overlay
                                    .group("overlay")
                                    .group_drag_over::<DraggedFile>("overlay", |style| {
                                        style.visible()
                                    })
                            } else {
                                overlay.drag_over::<DraggedFile>(|style, _, _, _| style.visible())
                            }
                        })
                        .on_drop::<DraggedFile>(move |_, _, _| {
                            file_drops.set(file_drops.get() + 1)
                        }),
                )
        }
    }

    for group_style in [false, true] {
        let [clicks, row_drops, file_drops] = [(); 3].map(|_| Rc::new(Cell::new(0)));
        let file_over_button = Rc::new(Cell::new(false));
        let (_, cx) = &mut cx.add_window_view(|_, _| View {
            group_style,
            clicks: clicks.clone(),
            row_drops: row_drops.clone(),
            file_drops: file_drops.clone(),
            file_over_button: file_over_button.clone(),
        });
        let button = point(px(25.), px(25.));
        let none = Modifiers::none();
        let mut counts = [0; 3];
        for _ in 0..2 {
            for (action, start) in [button, point(px(25.), px(75.)), point(px(25.), px(125.))]
                .into_iter()
                .enumerate()
            {
                cx.simulate_mouse_down(start, MouseButton::Left, none);
                cx.simulate_mouse_move(start + point(px(0.), px(10.)), MouseButton::Left, none);
                cx.simulate_mouse_move(button, MouseButton::Left, none);
                cx.simulate_mouse_up(button, MouseButton::Left, none);
                counts[action] += 1;
                assert_eq!([clicks.get(), file_drops.get(), row_drops.get()], counts);
            }
        }
        assert!(!file_over_button.get());
    }
}
