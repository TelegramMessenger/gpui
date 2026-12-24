use crate::{
    AnyElement, ScrollDelta, ScrollEvent, ScrollHandle, TestAppContext, TouchPhase,
    VisualTestContext, Window, div, point, prelude::*, px,
};
use std::time::Duration;

#[gpui::test]
fn a_trackpad_gesture_scrolls_the_pane_where_it_started(cx: &mut TestAppContext) {
    use TouchPhase::{Cancelled, Ended, Moved, Started};

    struct Panes([ScrollHandle; 2]);

    impl Render for Panes {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .line_height(px(10.))
                .children(self.0.iter().enumerate().map(|(index, handle)| {
                    div()
                        .id(index)
                        .size(px(100.))
                        .overflow_y_scroll()
                        .track_scroll(handle)
                        .child(div().h(px(1000.)))
                }))
        }
    }

    let trackpad = ScrollDelta::Pixels(point(px(0.), px(-10.)));
    let wheel = ScrollDelta::Lines(point(0., -1.));
    for end in [Ended, Cancelled] {
        let handles = [ScrollHandle::new(), ScrollHandle::new()];
        let panes = Panes(handles.clone());
        let window = cx.add_window(|_, _| panes);
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        for (pause, touch_phase, x, delta, expected) in [
            // The pointer goes to the other pane and then past both.
            (0, Started, 50., trackpad, [-10., 0.]),
            (0, Moved, 150., trackpad, [-20., 0.]),
            (0, end, 150., trackpad, [-30., 0.]),
            (16, Moved, 150., trackpad, [-40., 0.]),
            (240, Moved, 500., trackpad, [-50., 0.]),
            // The next gesture starts in the other pane.
            (0, Started, 150., trackpad, [-50., -10.]),
            (0, end, 50., trackpad, [-50., -20.]),
            (0, Moved, 50., trackpad, [-50., -30.]),
            // A device that doesn't report a start scrolls what is under the pointer.
            (250, Moved, 50., trackpad, [-60., -30.]),
            (0, Moved, 150., trackpad, [-60., -40.]),
            // So does a wheel, also right after a gesture.
            (0, Started, 50., trackpad, [-70., -40.]),
            (0, Moved, 150., wheel, [-70., -50.]),
            (0, Moved, 150., trackpad, [-70., -60.]),
            // Fingers that rested start over where the pointer is.
            (0, Started, 50., trackpad, [-80., -60.]),
            (250, Moved, 150., trackpad, [-80., -70.]),
            (0, Moved, 50., trackpad, [-80., -80.]),
        ] {
            cx.advance_clock(Duration::from_millis(pause));
            cx.simulate_event(ScrollEvent {
                position: point(px(x), px(50.)),
                delta,
                touch_phase,
                ..Default::default()
            });
            let offsets = handles.each_ref().map(|handle| handle.offset().y);
            assert_eq!(offsets, expected.map(px), "{touch_phase:?} at {x}");
            // Hover styles follow the pointer.
            cx.update(|window, _| {
                let under_pointer = window.rendered_frame.hit_test(window.mouse_position());
                assert_eq!(window.mouse_hit_test.ids, under_pointer.ids);
            });
        }
    }
}

#[gpui::test]
fn hover_styles_follow_the_pointer_during_a_trackpad_gesture(cx: &mut TestAppContext) {
    use TouchPhase::{Moved, Started};

    struct Panes(ScrollHandle);

    impl Render for Panes {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let button = |name: &'static str| {
                div()
                    .id(name)
                    .debug_selector(move || name.into())
                    .size(px(20.))
                    .hover(|style| style.h(px(30.)))
            };
            let pane = div()
                .id("pane")
                .size(px(100.))
                .overflow_y_scroll()
                .track_scroll(&self.0)
                .child(div().h(px(1000.)));
            div()
                .flex()
                .line_height(px(10.))
                .child(pane.child(div().absolute().top_0().child(button("inside"))))
                .child(button("outside"))
        }
    }

    let handle = ScrollHandle::new();
    let panes = Panes(handle.clone());
    let window = cx.add_window(|_, _| panes);
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    let start = point(px(10.), px(10.));
    let pointer = point(px(110.), px(10.));
    let mut scroll = |position, touch_phase| {
        cx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.), px(-1.))),
            touch_phase,
            ..Default::default()
        });
        cx.run_until_parked_with_frame();
        ["inside", "outside"].map(|name| cx.debug_bounds(name).unwrap().size.height)
    };
    assert_eq!(scroll(start, Started), [px(30.), px(20.)]);
    // The gesture goes on in the pane while the pointer rests on the other button.
    for _ in 0..4 {
        assert_eq!(scroll(pointer, Moved), [px(20.), px(30.)]);
    }
    assert_eq!(handle.offset().y, px(-5.));
}

#[gpui::test]
fn scrolling_an_axis_locked_element_keeps_the_containers_around_it_on_the_axis(
    cx: &mut TestAppContext,
) {
    use TouchPhase::{Moved, Started};

    struct Viewport(Box<dyn Fn() -> AnyElement>);

    impl Render for Viewport {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let viewport = div().size(px(100.)).line_height(px(20.));
            viewport.child((self.0)())
        }
    }

    type Event = (TouchPhase, [f32; 2], ScrollDelta, [f32; 2]);
    let mut check = |name, build: Box<dyn Fn() -> AnyElement>, events: &[Event]| {
        let window = cx.add_window(|_, _| Viewport(build));
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        for &(touch_phase, [x, y], delta, [content_x, content_y]) in events {
            cx.simulate_event(ScrollEvent {
                position: point(px(x), px(y)),
                delta,
                touch_phase,
                ..Default::default()
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let content = cx.debug_bounds("content").unwrap();
            let expected = point(px(content_x), px(content_y));
            assert_eq!(content.origin, expected, "{name}, {delta:?}");
        }
    };
    let pixels = |x, y| ScrollDelta::Pixels(point(px(x), px(y)));
    let lines = |x, y| ScrollDelta::Lines(point(x, y));

    // Only the first row has more content than fits.
    let row = |ix: usize| {
        let content = div().h_full().when_else(
            ix == 0,
            |content| content.w(px(400.)).debug_selector(|| "content".into()),
            |content| content.w(px(50.)),
        );
        let row = div().id(ix).h(px(60.)).overflow_x_scroll();
        row.child(content)
    };
    let locked_row = move |ix| row(ix).restrict_scroll_to_axis().into_any_element();
    let events = [
        (Started, [25., 25.], pixels(-40., -3.), [-40., 0.]),
        (Moved, [25., 25.], pixels(-2., -4.), [-42., 0.]),
        (Started, [25., 25.], lines(-1., 0.), [-62., 0.]),
        (Started, [25., 25.], pixels(-400., -3.), [-300., 0.]),
        (Started, [25., 25.], pixels(-40., -3.), [-300., 0.]),
        (Started, [25., 25.], pixels(-2., -10.), [-300., -10.]),
        (Started, [25., 25.], lines(1., -1.), [-280., -30.]),
        (Started, [25., 75.], pixels(-5., -3.), [-280., -33.]),
    ];
    let rows_in_div = move || {
        let rows = div().id("rows").size_full().overflow_y_scroll();
        rows.children((0..9).map(locked_row)).into_any_element()
    };
    check("div", Box::new(rows_in_div), &events);
    let state = crate::ListState::new(9, crate::ListAlignment::Top, px(540.));
    let rows_in_list = move || {
        let rows = crate::list(state.clone(), move |ix, _, _| locked_row(ix));
        rows.size_full().into_any_element()
    };
    check("list", Box::new(rows_in_list), &events);
    let rows_in_uniform_list = move || {
        let rows = crate::uniform_list("rows", 9, move |range, _, _| {
            range.map(locked_row).collect()
        });
        rows.size_full().into_any_element()
    };
    check("uniform_list", Box::new(rows_in_uniform_list), &events);

    let free_rows = move || {
        let rows = div().id("rows").size_full().overflow_y_scroll();
        rows.children((0..9).map(row)).into_any_element()
    };
    let events = [
        (Started, [25., 25.], pixels(-40., -3.), [-40., -3.]),
        (Started, [25., 25.], lines(-1., 0.), [-60., -23.]),
    ];
    check("free rows", Box::new(free_rows), &events);

    // Only the first column has more content than fits.
    let columns_in_board = || {
        let column = |id, content| {
            let column = div().id(id).flex_none().w(px(60.)).h_full();
            let column = column.overflow_y_scroll().restrict_scroll_to_axis();
            column.child(content)
        };
        let content = div().h(px(400.)).debug_selector(|| "content".into());
        let board = div().id("board").flex().size_full().overflow_x_scroll();
        board
            .child(column("long", content))
            .child(column("short", div().h(px(50.))))
            .child(div().flex_none().w(px(200.)))
            .into_any_element()
    };
    let events = [
        (Started, [25., 25.], pixels(-3., -40.), [0., -40.]),
        (Started, [25., 25.], lines(0., -1.), [0., -60.]),
        (Started, [25., 25.], lines(-1., -1.), [-20., -80.]),
        (Started, [75., 25.], lines(0., -1.), [-40., -80.]),
    ];
    check("board", Box::new(columns_in_board), &events);
}
