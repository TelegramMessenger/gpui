use crate::{
    AppContext as _, Context, InteractiveElement as _, IntoElement, Overflow, ParentElement as _,
    Point, Render, ScrollAnchor, ScrollHandle, StatefulInteractiveElement as _, Styled as _,
    TestAppContext, Window, div, px, size,
};

struct Column {
    handle: ScrollHandle,
    overflow: Overflow,
}

impl Render for Column {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let mut column = div()
            .id("column")
            .size_full()
            .flex()
            .flex_col()
            .track_scroll(&self.handle)
            .children((0..3).map(|_| div().flex_none().h(px(40.))));
        column.style().overflow.y = Some(self.overflow);
        column
    }
}

#[gpui::test]
fn scroll_to_top_of_item_leaves_clipped_content_in_place(cx: &mut TestAppContext) {
    let cx = &mut cx.add_empty_window();
    for (overflow, expected) in [
        (Overflow::Clip, px(0.)),
        (Overflow::Hidden, px(-40.)),
        (Overflow::Scroll, px(-40.)),
    ] {
        let handle = ScrollHandle::new();
        handle.scroll_to_top_of_item(1);
        cx.draw(Point::default(), size(px(100.), px(40.)), |_, cx| {
            let handle = handle.clone();
            cx.new(|_| Column { handle, overflow }).into_any_element()
        });
        assert_eq!(handle.offset().y, expected, "{overflow:?}");
    }
}

struct AnchoredColumn {
    handle: ScrollHandle,
    anchor: ScrollAnchor,
    overflow: Overflow,
}

impl Render for AnchoredColumn {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let anchor = self.anchor.clone();
        let mut column = div()
            .id("column")
            .size_full()
            .flex()
            .flex_col()
            .track_scroll(&self.handle)
            .children((0..3usize).map(move |ix| {
                let row = div().id(ix).flex_none().h(px(40.));
                if ix == 1 {
                    row.anchor_scroll(Some(anchor.clone()))
                } else {
                    row
                }
            }));
        column.style().overflow.y = Some(self.overflow);
        column
    }
}

#[gpui::test]
fn scroll_anchor_leaves_clipped_content_in_place(cx: &mut TestAppContext) {
    let cx = &mut cx.add_empty_window();
    for (overflow, expected) in [
        (Overflow::Clip, px(0.)),
        (Overflow::Hidden, px(-40.)),
        (Overflow::Scroll, px(-40.)),
    ] {
        let handle = ScrollHandle::new();
        let anchor = ScrollAnchor::for_handle(handle.clone());
        cx.draw(Point::default(), size(px(100.), px(40.)), |_, cx| {
            let handle = handle.clone();
            let anchor = anchor.clone();
            cx.new(|_| AnchoredColumn {
                handle,
                anchor,
                overflow,
            })
            .into_any_element()
        });
        cx.update(|window, cx| anchor.scroll_to(window, cx));
        cx.update(|window, cx| window.run_next_frame_callbacks(cx));
        assert_eq!(handle.offset().y, expected, "{overflow:?}");
    }
}
