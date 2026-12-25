use crate::{
    self as gpui, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    ScrollAnchor, ScrollDelta, ScrollEvent, ScrollHandle, StatefulInteractiveElement as _,
    Styled as _, TestAppContext, UniformListScrollHandle, VisualTestContext, Window, div, img,
    point, px, svg, uniform_list,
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
        window.run_next_frame_callbacks(cx);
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

#[gpui::test]
fn items_that_end_at_the_edge_are_not_in_view(cx: &mut TestAppContext) {
    enum Container {
        Column(ScrollHandle),
        List(UniformListScrollHandle),
    }

    impl Render for Container {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            // At 1.5x, a row is 43 device pixels tall, and three of them fill the container.
            let row = || div().flex_none().h(px(28.67));
            let rows = match self {
                Self::Column(handle) => div()
                    .id("rows")
                    .flex()
                    .flex_col()
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(handle)
                    .children((0..20).map(|_| row()))
                    .into_any_element(),
                Self::List(handle) => {
                    uniform_list("rows", 20, move |rows, _, _| rows.map(|_| row()).collect())
                        .size_full()
                        .track_scroll(handle)
                        .into_any_element()
                }
            };
            div()
                .pt(px(33.))
                .child(div().w(px(100.)).h(px(86.)).child(rows))
        }
    }

    let (column, list) = (ScrollHandle::new(), UniformListScrollHandle::new());
    let list_handle = list.0.borrow().base_handle.clone();
    for (container, handle) in [
        (Container::Column(column.clone()), column),
        (Container::List(list), list_handle),
    ] {
        let (_, ref mut cx) = cx.add_window_view(|_, _| container);
        cx.simulate_scale_factor_change(1.5);
        let in_view = (0..=17).map(|item| {
            handle.scroll_to_top_of_item(item);
            draw_next_frame(cx);
            (handle.top_item(), handle.bottom_item())
        });
        let expected = (0..=17).map(|item| (item, item + 2));
        assert_eq!(in_view.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
    }
}

#[gpui::test]
fn a_plain_scroll_handle_keeps_the_place_in_a_uniform_list(cx: &mut TestAppContext) {
    struct List {
        handle: ScrollHandle,
        row_height: f32,
    }

    impl Render for List {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let height = px(self.row_height);
            uniform_list("rows", 100, move |rows, _, _| {
                rows.map(|_| div().h(height)).collect()
            })
            .size(px(60.))
            .id("rows")
            .track_scroll(&self.handle)
        }
    }

    let handle = ScrollHandle::new();
    let (view, ref mut cx) = cx.add_window_view(|_, _| List {
        handle: handle.clone(),
        row_height: 10.,
    });
    handle.set_offset(point(px(0.), px(-200.)));
    // The offset that the app set is for the new rows.
    for (row_height, offset) in [(20., -200.), (30., -300.)] {
        view.update(cx, |view, cx| {
            view.row_height = row_height;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!((handle.top_item(), handle.offset().y), (10, px(offset)));
    }
}
