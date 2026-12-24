use crate::{
    self as gpui, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    ScrollAnchor, ScrollDelta, ScrollEvent, ScrollHandle, StatefulInteractiveElement as _,
    Styled as _, TestAppContext, VisualTestContext, Window, div, img, point, px, svg, uniform_list,
};

/// Rows of 50 pixels in a viewport of 100 pixels.
struct Rows {
    count: usize,
    handle: ScrollHandle,
    anchor: ScrollAnchor,
}

impl Render for Rows {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("rows")
            .size(px(100.))
            .overflow_y_scroll()
            .track_scroll(&self.handle)
            .children((0..self.count).map(|ix| {
                div()
                    .id(ix)
                    .h(px(50.))
                    .flex_none()
                    .anchor_scroll((ix == 1).then(|| self.anchor.clone()))
            }))
    }
}

impl Rows {
    fn new(count: usize) -> Self {
        let handle = ScrollHandle::new();
        Self {
            count,
            anchor: ScrollAnchor::for_handle(handle.clone()),
            handle,
        }
    }
}

/// Runs the callbacks for the next frame and draws it.
fn draw_next_frame(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        #[allow(deprecated)]
        window.simulate_next_frame(cx);
        window.refresh();
        window.draw(cx).clear(cx);
    });
}

#[gpui::test]
fn scroll_anchor_replaces_a_pending_scroll(cx: &mut TestAppContext) {
    let requests: [fn(&ScrollHandle); 3] = [
        |handle| handle.scroll_to_bottom(),
        |handle| handle.scroll_to_item(7),
        // The requested row does not exist yet.
        |handle| handle.scroll_to_item(11),
    ];
    for request in requests {
        let (view, cx) = &mut cx.add_window_view(|_, _| Rows::new(10));
        let (handle, anchor) = view.update(&mut **cx, |view, _| {
            (view.handle.clone(), view.anchor.clone())
        });

        request(&handle);
        cx.update(|window, cx| anchor.scroll_to(window, cx));
        draw_next_frame(cx);
        assert_eq!(handle.offset().y, px(-50.));
        view.update(&mut **cx, |view, cx| {
            view.count = 12;
            cx.notify();
        });
        draw_next_frame(cx);
        draw_next_frame(cx);
        assert_eq!(handle.offset().y, px(-50.));

        // A later request wins.
        cx.update(|window, cx| anchor.scroll_to(window, cx));
        request(&handle);
        draw_next_frame(cx);
        assert_ne!(handle.offset().y, px(-50.));
    }
}

#[gpui::test]
fn scrolling_away_drops_a_request_for_a_missing_item(cx: &mut TestAppContext) {
    let (view, cx) = &mut cx.add_window_view(|_, _| Rows::new(10));
    let handle = view.update(&mut **cx, |view, _| view.handle.clone());
    let draw_rows = |count: usize, cx: &mut VisualTestContext| {
        view.update(&mut **cx, |view, cx| {
            view.count = count;
            cx.notify();
        });
        // A scroll request uses the row bounds of the last frame.
        draw_next_frame(cx);
        draw_next_frame(cx);
        handle.offset().y
    };

    handle.scroll_to_item(10);
    assert_eq!(draw_rows(10, cx), px(0.));
    assert_eq!(draw_rows(11, cx), px(-450.));

    // Fewer rows move the offset without dropping the request.
    handle.scroll_to_item(11);
    assert_eq!(draw_rows(4, cx), px(-100.));
    assert_eq!(draw_rows(12, cx), px(-500.));

    handle.scroll_to_item(12);
    assert_eq!(draw_rows(12, cx), px(-500.));
    cx.simulate_event(ScrollEvent {
        position: point(px(50.), px(50.)),
        delta: ScrollDelta::Pixels(point(px(0.), px(200.))),
        ..Default::default()
    });
    assert_eq!(draw_rows(12, cx), px(-300.));
    assert_eq!(draw_rows(13, cx), px(-300.));
}

#[gpui::test]
fn scroll_anchor_reaches_images_svgs_and_uniform_lists(cx: &mut TestAppContext) {
    struct Targets {
        handle: ScrollHandle,
        anchors: [ScrollAnchor; 3],
    }

    impl Render for Targets {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let [image, icon, rows] = self.anchors.clone();
            div()
                .id("container")
                .size(px(100.))
                .overflow_y_scroll()
                .track_scroll(&self.handle)
                .child(div().h(px(200.)))
                .child(
                    img("missing.png")
                        .id("image")
                        .block()
                        .size(px(50.))
                        .anchor_scroll(Some(image)),
                )
                .child(
                    svg()
                        .id("icon")
                        .block()
                        .size(px(50.))
                        .anchor_scroll(Some(icon)),
                )
                .child(
                    uniform_list("rows", 2, |range, _, _| {
                        range.map(|_| div().h(px(25.))).collect::<Vec<_>>()
                    })
                    .h(px(50.))
                    .id("rows")
                    .anchor_scroll(Some(rows)),
                )
                .child(div().h(px(200.)))
        }
    }

    let handle = ScrollHandle::new();
    let anchors = [(); 3].map(|_| ScrollAnchor::for_handle(handle.clone()));
    let (_, cx) = &mut cx.add_window_view(|_, _| Targets {
        handle: handle.clone(),
        anchors: anchors.clone(),
    });

    let offsets = anchors.map(|anchor| {
        cx.update(|window, cx| anchor.scroll_to(window, cx));
        draw_next_frame(cx);
        handle.offset().y
    });
    assert_eq!(offsets, [px(-200.), px(-250.), px(-300.)]);
}
