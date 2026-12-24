use crate::{
    self as gpui, AnyElement, Context, CursorStyle, IntoElement, Modifiers, Render,
    RetainAllImageCache, Styled as _, TestAppContext, Window, canvas, container_query, div,
    image_cache, point, px,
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

#[gpui::test]
fn elements_with_contents_show_their_cursor_style(cx: &mut TestAppContext) {
    struct Page(Box<dyn Fn() -> AnyElement>);

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            (self.0)()
        }
    }

    let cache = cx.update(RetainAllImageCache::new);
    let elements: Vec<Box<dyn Fn() -> AnyElement>> = vec![
        Box::new(|| {
            container_query(|_, _, _| div())
                .size(px(50.))
                .cursor_crosshair()
                .into_any_element()
        }),
        Box::new(move || {
            image_cache(cache.clone())
                .size(px(50.))
                .cursor_crosshair()
                .into_any_element()
        }),
        #[cfg(target_os = "macos")]
        Box::new(|| {
            crate::surface(super::surface::tests::wide_buffer())
                .size(px(50.))
                .cursor_crosshair()
                .into_any_element()
        }),
    ];
    for (index, element) in elements.into_iter().enumerate() {
        let (_, cx) = &mut cx.add_window_view(|_, _| Page(element));
        let mut cursor_at = |x: f32| {
            cx.simulate_mouse_move(point(px(x), px(10.)), None, Modifiers::default());
            cx.update(|window, _| window.rendered_frame.cursor_style(window))
        };
        assert_eq!(cursor_at(10.), Some(CursorStyle::Crosshair), "{index}");
        assert_eq!(cursor_at(60.), None, "{index}");
    }
}
