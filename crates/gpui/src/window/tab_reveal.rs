//! Scrolls to the tab stop that [`Window::focus_next`] or [`Window::focus_prev`] moves to.

use crate::{
    App, Bounds, Edges, FocusHandle, Interactivity, Overflow, Pixels, Point, Window,
    geometry::PrecisePixels, point,
};
use std::ops::Range;

/// The tab stop that was just focused, on its way into view.
#[derive(Clone, Copy)]
pub(crate) enum TabStopReveal {
    Idle,
    /// The next frame looks for the tab stop.
    Requested,
    /// This frame looks for it, and has drawn it at these bounds.
    Drawing(Option<Bounds<Pixels>>),
}

impl TabStopReveal {
    pub(super) fn begin_frame(&mut self) {
        *self = match self {
            Self::Requested => Self::Drawing(None),
            Self::Idle | Self::Drawing(_) => Self::Idle,
        };
    }

    pub(crate) fn is_looking(self) -> bool {
        matches!(self, Self::Drawing(None))
    }
}

impl Window {
    pub(super) fn focus_tab_stop(&mut self, handle: &FocusHandle, cx: &mut App) {
        if self.focus != Some(handle.id) {
            self.focus(handle, cx);
            self.tab_stop_reveal = TabStopReveal::Requested;
        }
    }

    /// Notes where the focused element is drawn if it's the tab stop to look for.
    pub(super) fn found_focused_element(&mut self) {
        if matches!(self.tab_stop_reveal, TabStopReveal::Drawing(_))
            && let Some(layout_id) = self.prepaint_layout_id
        {
            self.tab_stop_reveal = TabStopReveal::Drawing(Some(self.layout_bounds(layout_id)));
        }
    }
}

/// How far `target` has to move to be inside `viewport`. Its start counts if it's larger.
fn distance(target: Range<Pixels>, viewport: Range<Pixels>) -> PrecisePixels {
    let start = PrecisePixels::from(viewport.start) - PrecisePixels::from(target.start);
    let end = PrecisePixels::from(viewport.end) - PrecisePixels::from(target.end);
    if start > PrecisePixels::ZERO && end > PrecisePixels::ZERO {
        start
    } else if start < PrecisePixels::ZERO && end < PrecisePixels::ZERO {
        start.max(end)
    } else {
        PrecisePixels::ZERO
    }
}

impl Interactivity {
    /// Scrolls to the tab stop that this frame looked for if the element's children contain it.
    pub(crate) fn scroll_to_tab_stop(
        &self,
        bounds: Bounds<Pixels>,
        border: Edges<Pixels>,
        overflow: Point<Overflow>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let TabStopReveal::Drawing(Some(target)) = window.tab_stop_reveal else {
            return;
        };
        let Some(scroll_offset) = self.scroll_offset.as_ref() else {
            return;
        };
        let gutter = window.element_scrollbar_gutter();
        let viewport = Bounds::from_corners(
            bounds.origin + point(border.left, border.top),
            bounds.bottom_right()
                - point(border.right + gutter.width, border.bottom + gutter.height),
        );
        let mut scroll_offset = scroll_offset.borrow_mut();
        let previous = *scroll_offset;
        if overflow.x == Overflow::Scroll {
            let distance = distance(
                target.left()..target.right(),
                viewport.left()..viewport.right(),
            );
            scroll_offset.x =
                (previous.x + distance).clamp(-self.scroll_max.x, PrecisePixels::ZERO);
        }
        if overflow.y == Overflow::Scroll {
            let distance = distance(
                target.top()..target.bottom(),
                viewport.top()..viewport.bottom(),
            );
            scroll_offset.y =
                (previous.y + distance).clamp(-self.scroll_max.y, PrecisePixels::ZERO);
        }
        if *scroll_offset == previous {
            return;
        }

        let moved = (*scroll_offset - previous).map(Pixels::from);
        window.tab_stop_reveal = TabStopReveal::Drawing(Some(target + moved));
        // What is inside already has its place in this frame.
        let current_view = window.current_view();
        window.defer(cx, move |_, cx| cx.notify(current_view));
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AnyElement, Context, Div, FocusHandle, IntoElement, Render, ScrollHandle, TestAppContext,
        VisualTestContext, Window, div, point, prelude::*, px,
    };

    struct TabStops {
        stops: Vec<FocusHandle>,
        outer: ScrollHandle,
        inner: ScrollHandle,
        content: fn(&Self) -> AnyElement,
    }

    impl TabStops {
        fn column(&self, heights: impl IntoIterator<Item = f32>) -> Div {
            let rows = self.stops.iter().zip(heights);
            div().flex().flex_col().children(
                rows.map(|(stop, height)| div().flex_none().h(px(height)).track_focus(stop)),
            )
        }
    }

    impl Render for TabStops {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            (self.content)(self)
        }
    }

    /// The tab stops and the outer and the inner handle of a window with `content`.
    fn open(
        stops: usize,
        cx: &mut TestAppContext,
        content: fn(&TabStops) -> AnyElement,
    ) -> (Vec<FocusHandle>, [ScrollHandle; 2], VisualTestContext) {
        let handles = [ScrollHandle::new(), ScrollHandle::new()];
        let [outer, inner] = handles.clone();
        let window = cx.add_window(|_, cx| TabStops {
            stops: (0..stops)
                .map(|_| cx.focus_handle().tab_stop(true))
                .collect(),
            outer,
            inner,
            content,
        });
        let stops = window.read_with(cx, |view, _| view.stops.clone()).unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        draw(&mut cx);
        (stops, handles, cx)
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    }

    #[gpui::test]
    fn tab_scrolls_to_the_element_that_it_focuses(cx: &mut TestAppContext) {
        let (stops, [outer, _], mut cx) = open(24, cx, |view| {
            div()
                .id("outer")
                .size(px(210.))
                .border_5()
                .overflow_y_scroll()
                .track_scroll(&view.outer)
                .child(view.column([40.; 24]))
                .into_any_element()
        });
        let mut check = |move_focus: fn(&mut Window, &mut crate::App), row: usize, top: f32| {
            cx.update(|window, cx| {
                move_focus(window, cx);
                window.draw(cx).clear(cx);
                assert!(stops[row].is_focused(window));
            });
            assert_eq!(outer.offset().y, px(-top), "row {row}");
        };
        // Five rows are on screen.
        for row in 0..23 {
            check(Window::focus_next, row, 40. * row.saturating_sub(4) as f32);
        }
        for row in (0..22).rev() {
            check(Window::focus_prev, row, 40. * row.min(18) as f32);
        }
    }

    #[gpui::test]
    fn tab_reveal_keeps_the_focused_row_clear_of_the_scrollbars(cx: &mut TestAppContext) {
        let row_count = 10;
        let (stops, [outer, _], mut cx) = open(row_count, cx, |view| {
            div()
                .id("outer")
                .size(px(100.))
                .border_5()
                .overflow_scroll()
                .scrollbar_width(px(10.))
                .track_scroll(&view.outer)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .children(view.stops.iter().enumerate().map(|(ix, stop)| {
                            div()
                                .flex_none()
                                .h(px(40.))
                                .track_focus(stop)
                                .when(ix + 1 == view.stops.len(), |row| {
                                    row.debug_selector(|| "last-row".into())
                                })
                        })),
                )
                .into_any_element()
        });
        for _ in 0..row_count {
            cx.update(|window, cx| {
                window.focus_next(cx);
                window.draw(cx).clear(cx);
            });
        }
        cx.update(|window, _| assert!(stops[row_count - 1].is_focused(window)));
        assert_eq!(outer.offset().y, px(-320.));
        draw(&mut cx);
        let last_row = cx.debug_bounds("last-row").expect("last row is drawn");
        assert!(last_row.bottom() <= px(85.), "{last_row:?}");
        assert!(last_row.right() <= px(85.), "{last_row:?}");
    }

    #[gpui::test]
    fn tab_reveal_does_not_change_for_zero_width_or_visible_overflow(cx: &mut TestAppContext) {
        let (_, [outer, _], mut vcx) = open(10, cx, |view| {
            div()
                .id("outer")
                .size(px(100.))
                .border_5()
                .overflow_scroll()
                .scrollbar_width(px(0.))
                .track_scroll(&view.outer)
                .child(view.column([40.; 10]))
                .into_any_element()
        });
        for _ in 0..10 {
            vcx.update(|window, cx| {
                window.focus_next(cx);
                window.draw(cx).clear(cx);
            });
        }
        assert_eq!(outer.offset().y, px(-310.));

        let (_, [outer, _], mut vcx) = open(10, cx, |view| {
            div()
                .id("outer")
                .size(px(100.))
                .border_5()
                .overflow_y_scroll()
                .scrollbar_width(px(10.))
                .track_scroll(&view.outer)
                .child(view.column([40.; 10]))
                .into_any_element()
        });
        for _ in 0..10 {
            vcx.update(|window, cx| {
                window.focus_next(cx);
                window.draw(cx).clear(cx);
            });
        }
        assert_eq!(outer.offset().y, px(-310.));

        let (_, [outer, _], mut vcx) = open(10, cx, |view| {
            div()
                .id("outer")
                .flex()
                .size(px(100.))
                .border_5()
                .overflow_x_scroll()
                .scrollbar_width(px(10.))
                .track_scroll(&view.outer)
                .children(
                    view.stops
                        .iter()
                        .map(|stop| div().flex_none().w(px(40.)).h_full().track_focus(stop)),
                )
                .into_any_element()
        });
        for _ in 0..10 {
            vcx.update(|window, cx| {
                window.focus_next(cx);
                window.draw(cx).clear(cx);
            });
        }
        assert_eq!(outer.offset().x, px(-310.));
    }

    #[gpui::test]
    fn tab_scrolls_every_container_around_the_focused_element(cx: &mut TestAppContext) {
        let (_, [outer, inner], mut cx) = open(1, cx, |view| {
            // Its end sticks out of what the inner container can scroll to.
            let field = div()
                .absolute()
                .top(px(380.))
                .left(px(300.))
                .size(px(40.))
                .track_focus(&view.stops[0]);
            div()
                .id("outer")
                .size(px(200.))
                .overflow_y_scroll()
                .track_scroll(&view.outer)
                .child(div().h(px(300.)))
                .child(
                    div()
                        .id("inner")
                        .size(px(100.))
                        .overflow_scroll()
                        .track_scroll(&view.inner)
                        .child(div().relative().size(px(400.)).child(field)),
                )
                .child(div().h(px(300.)))
                .into_any_element()
        });
        cx.update(|window, cx| window.focus_next(cx));
        draw(&mut cx);
        assert_eq!(inner.offset(), point(px(-240.), px(-300.)));
        assert_eq!(outer.offset(), point(px(0.), px(-220.)));

        // The user can scroll away from the only tab stop, also after another Tab.
        cx.update(|window, cx| window.focus_next(cx));
        outer.set_offset(point(px(0.), px(0.)));
        draw(&mut cx);
        assert_eq!(outer.offset().y, px(0.));
    }

    #[gpui::test]
    fn tab_leaves_other_scroll_positions_alone(cx: &mut TestAppContext) {
        let (stops, [outer, inner], mut cx) = open(4, cx, |view| {
            div()
                .child(
                    div()
                        .id("outer")
                        .size(px(100.))
                        .overflow_y_scroll()
                        .track_scroll(&view.outer)
                        .child(view.column([40., 300., 40., 40.])),
                )
                .child(
                    div()
                        .id("inner")
                        .size(px(100.))
                        .overflow_y_scroll()
                        .track_scroll(&view.inner)
                        .child(div().h(px(500.))),
                )
                .into_any_element()
        });
        inner.set_offset(point(px(0.), px(-150.)));
        let next = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.focus_next(cx));
            draw(cx);
            outer.offset().y
        };
        assert_eq!(next(&mut cx), px(0.));
        // The start of a row that is higher than the container.
        assert_eq!(next(&mut cx), px(-40.));
        assert_eq!(next(&mut cx), px(-280.));

        // The user can scroll away from the focused row.
        outer.set_offset(point(px(0.), px(-10.)));
        draw(&mut cx);
        assert_eq!(outer.offset().y, px(-10.));

        // It stays when the row fills the container.
        cx.update(|window, cx| window.focus(&stops[0], cx));
        outer.set_offset(point(px(0.), px(-100.)));
        assert_eq!(next(&mut cx), px(-100.));

        // Only Tab scrolls.
        cx.update(|window, cx| {
            window.focus_next(cx);
            window.focus(&stops[3], cx);
        });
        draw(&mut cx);
        assert_eq!(outer.offset().y, px(-100.));
        assert_eq!(inner.offset().y, px(-150.));
    }
}
