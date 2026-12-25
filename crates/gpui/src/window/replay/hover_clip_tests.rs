use crate::{
    AppContext as _, Bounds, Context, Entity, InteractiveElement as _, IntoElement, Modifiers,
    ParentElement as _, Render, ScaledPixels, StyleRefinement, Styled as _, TestAppContext, Window,
    div, point, px,
};

struct Child {
    renders: usize,
}

impl Render for Child {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        div().size_full().bg(crate::blue())
    }
}

struct Card {
    child: Entity<Child>,
}

impl Render for Card {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size(px(100.))
            .overflow_hidden()
            .hover(|style| style.border_2().border_color(crate::red()))
            .child(
                self.child
                    .clone()
                    .cached(StyleRefinement::default().size(px(100.))),
            )
    }
}

#[gpui::test]
fn cached_view_follows_the_clip_of_a_hovered_parent(cx: &mut TestAppContext) {
    let child = cx.new(|_| Child { renders: 0 });
    let (card, mut cx) = cx.add_window_view(|_, _| Card {
        child: child.clone(),
    });
    let cx = &mut cx;
    let mut move_to = |x: f32| {
        cx.simulate_mouse_move(point(px(x), px(50.)), None, Modifiers::none());
        for _ in 0..3 {
            cx.run_until_parked_with_frame();
        }
        let clip = |cx: &mut crate::VisualTestContext| -> Bounds<ScaledPixels> {
            cx.update(|window, _| {
                let quads = &window.rendered_frame.scene.quads;
                let quad = quads
                    .iter()
                    .find(|quad| quad.background.solid == crate::blue());
                quad.expect("the child is painted").content_mask.bounds
            })
        };
        let painted = clip(cx);
        let renders = child.read_with(cx, |child, _| child.renders);

        // The same frame must not draw the child again.
        card.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        assert_eq!(child.read_with(cx, |child, _| child.renders), renders);
        assert_eq!(clip(cx), painted);

        cx.update(|window, _| window.refresh());
        cx.run_until_parked_with_frame();
        assert_eq!(painted, clip(cx), "pointer at {x}");
        painted.size.width
    };

    let whole = move_to(500.);
    let inside_border = move_to(50.);
    assert!(inside_border < whole);
    assert_eq!(move_to(500.), whole);
    assert_eq!(move_to(50.), inside_border);
}
