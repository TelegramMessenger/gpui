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
