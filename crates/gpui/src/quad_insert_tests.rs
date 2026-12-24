use crate::{
    AppContext, Context, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div,
    hsla, px,
};

struct QuadSplittingFixture;

impl Render for QuadSplittingFixture {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .w(px(32.0))
                    .h(px(32.0))
                    .rounded(px(8.0))
                    .bg(hsla(0.5, 0.7, 0.5, 1.0)),
            )
            .child(
                div()
                    .w(px(120.0))
                    .h(px(120.0))
                    .rounded(px(12.0))
                    .bg(hsla(0.3, 0.7, 0.5, 0.5)),
            )
            .child(
                div()
                    .w(px(120.0))
                    .h(px(120.0))
                    .rounded(px(12.0))
                    .bg(hsla(0.1, 0.7, 0.5, 1.0)),
            )
            .child(
                div()
                    .w(px(40.0))
                    .h(px(40.0))
                    .border_1()
                    .border_color(hsla(0.0, 0.8, 0.5, 1.0)),
            )
    }
}

#[crate::test]
fn insert_quad_avoids_splitting_small_and_translucent_borderless_rounded_quads(
    cx: &mut TestAppContext,
) {
    let window = cx.add_window(|_, _| QuadSplittingFixture);
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        assert_eq!(window.rendered_frame.scene.quads.len(), 11);
    })
    .unwrap();
}

#[crate::test]
fn unstyled_wrapper_div_paints_children_identically(cx: &mut TestAppContext) {
    struct WrapperView;

    impl Render for WrapperView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().flex().p_2().child(
                div()
                    .flex()
                    .gap_1()
                    .child(div().w(px(20.0)).h(px(20.0)).bg(hsla(0.2, 0.6, 0.5, 1.0))),
            )
        }
    }

    let window = cx.add_window(|_, _| WrapperView);
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        assert_eq!(window.rendered_frame.scene.quads.len(), 1);
    })
    .unwrap();
}
