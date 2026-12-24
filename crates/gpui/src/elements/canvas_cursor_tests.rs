use crate::{
    self as gpui, Context, CursorStyle, IntoElement, Modifiers, Render, Styled as _,
    TestAppContext, Window, canvas, point, px,
};

#[gpui::test]
fn canvas_shows_its_cursor_style(cx: &mut TestAppContext) {
    struct Page;

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            canvas(|_, _, _| {}, |_, _, _, _| {})
                .size(px(50.))
                .cursor_crosshair()
        }
    }

    let (_, cx) = &mut cx.add_window_view(|_, _| Page);
    let mut cursor_at = |x: f32| {
        cx.simulate_mouse_move(point(px(x), px(10.)), None, Modifiers::default());
        cx.update(|window, _| window.rendered_frame.cursor_style(window))
    };
    assert_eq!(cursor_at(10.), Some(CursorStyle::Crosshair));
    assert_eq!(cursor_at(60.), None);
}
