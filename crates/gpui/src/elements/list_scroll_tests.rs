use crate::{
    self as gpui, AppContext as _, Context, CursorStyle, IntoElement, ListAlignment, ListOffset,
    ListState, Modifiers, Pixels, Render, Styled as _, TestAppContext, VisualTestContext, Window,
    div, list, point, px, size, util::FluentBuilder as _,
};

fn offset(item_ix: usize, offset_in_item: f32) -> ListOffset {
    ListOffset {
        item_ix,
        offset_in_item: px(offset_in_item),
    }
}

struct Rows {
    state: ListState,
    padding: [f32; 2],
    row_height: fn(usize) -> f32,
}

impl Render for Rows {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let [top, bottom] = self.padding;
        let row_height = self.row_height;
        list(self.state.clone(), move |ix, _, _| {
            div().h(px(row_height(ix))).w_full().into_any_element()
        })
        .size_full()
        .pt(px(top))
        .pb(px(bottom))
    }
}

/// Draws a list that is 100 pixels wide and returns the top and bottom of `row`.
fn draw_rows(
    state: &ListState,
    height: f32,
    padding: [f32; 2],
    row_height: fn(usize) -> f32,
    row: usize,
    cx: &mut VisualTestContext,
) -> Option<(Pixels, Pixels)> {
    cx.draw(
        point(px(0.), px(0.)),
        size(px(100.), px(height)),
        |_, cx| {
            let state = state.clone();
            cx.new(|_| Rows {
                state,
                padding,
                row_height,
            })
            .into_any_element()
        },
    );
    let bounds = state.bounds_for_item(row)?;
    Some((bounds.top(), bounds.bottom()))
}

#[gpui::test]
fn list_shows_its_cursor_style(cx: &mut TestAppContext) {
    struct Pointers(ListState);

    impl Render for Pointers {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            list(self.0.clone(), |ix, _, _| {
                div()
                    .h(px(20.))
                    .when(ix == 1, |row| row.cursor_text())
                    .into_any_element()
            })
            .size(px(100.))
            .cursor_pointer()
        }
    }

    let state = ListState::new(2, ListAlignment::Top, px(0.));
    let (_, cx) = &mut cx.add_window_view(|_, _| Pointers(state));
    let mut cursor_at = |y: f32| {
        cx.simulate_mouse_move(point(px(10.), px(y)), None, Modifiers::default());
        cx.update(|window, _| window.rendered_frame.cursor_style(window))
    };
    assert_eq!(cursor_at(10.), Some(CursorStyle::PointingHand));
    assert_eq!(cursor_at(30.), Some(CursorStyle::IBeam));
    assert_eq!(cursor_at(90.), Some(CursorStyle::PointingHand));
    assert_eq!(cursor_at(150.), None);
}

#[gpui::test]
fn remeasuring_keeps_a_pending_reveal(cx: &mut TestAppContext) {
    let cx = &mut cx.add_empty_window();
    let requests: [fn(&ListState); 2] = [
        |state| {
            // Row 8 has to be measured before row 9 can be revealed.
            state.remeasure_items(8..9);
            state.scroll_to_reveal_item(9);
            state.remeasure();
        },
        |state| {
            state.splice(9..10, 1);
            state.scroll_to_reveal_item(9);
            state.remeasure_items(9..10);
        },
    ];
    for request in requests {
        let state = ListState::new(20, ListAlignment::Top, px(0.));
        for page in [0, 5, 0] {
            state.scroll_to(offset(page, 0.));
            draw_rows(&state, 100., [0.; 2], |_| 20., page, cx);
        }
        request(&state);
        let row = draw_rows(&state, 100., [0.; 2], |_| 20., 9, cx);
        assert_eq!(row, Some((px(80.), px(100.))));
    }
}

#[gpui::test]
fn reveal_keeps_a_row_that_fills_the_viewport(cx: &mut TestAppContext) {
    let cx = &mut cx.add_empty_window();
    let mut draw = |state: &ListState| {
        let row_height = |ix| if ix == 1 { 300. } else { 20. };
        draw_rows(state, 100., [10., 5.], row_height, 1, cx)
    };

    let state = ListState::new(3, ListAlignment::Top, px(0.));
    draw(&state);
    // The last position leaves a pixel for the next row, so the row moves.
    for (scrolled, revealed) in [(50., 50.), (215., 215.), (216., 10.)] {
        state.scroll_to(offset(1, scrolled));
        draw(&state);
        state.scroll_to_reveal_item(1);
        draw(&state);
        assert_eq!(state.logical_scroll_top(), offset(1, revealed));
    }

    let state = ListState::new(2, ListAlignment::Bottom, px(0.));
    draw(&state);
    for appended in [0, 1] {
        state.splice(2..2, appended);
        state.scroll_to_reveal_item(1);
        draw(&state);
        // The first row was never measured, so it adds no height.
        assert_eq!(state.scroll_px_offset_for_scrollbar().y, px(-215.));
    }
}

#[gpui::test]
fn reveal_follows_changes_before_the_next_layout(cx: &mut TestAppContext) {
    let cx = &mut cx.add_empty_window();
    let state = ListState::new(10, ListAlignment::Top, px(100.)).with_uniform_item_height(px(20.));
    let mut draw = |height: f32, row: usize| draw_rows(&state, height, [0.; 2], |_| 20., row, cx);
    draw(100., 0);
    state.scroll_to_reveal_item(5);
    // Showing the row also opened a panel that takes space from the list.
    assert_eq!(draw(60., 5), Some((px(40.), px(60.))));

    state.scroll_to_reveal_item(7);
    state.splice(6..7, 3);
    assert_eq!(draw(40., 9), Some((px(20.), px(40.))));

    // The reveal is over, so another resize keeps the top row.
    assert_eq!(draw(20., 8), Some((px(0.), px(20.))));

    // A later scroll replaces the reveal.
    state.scroll_to_reveal_item(9);
    state.scroll_to(offset(2, 0.));
    assert_eq!(draw(40., 2), Some((px(0.), px(20.))));
}

#[gpui::test]
fn reveal_fills_the_viewport_after_rows_shrink(cx: &mut TestAppContext) {
    let cx = &mut cx.add_empty_window();
    let state = ListState::new(20, ListAlignment::Top, px(0.));
    draw_rows(&state, 100., [0.; 2], |_| 30., 0, cx);
    state.remeasure_items(0..2);
    state.splice(2..20, 18);
    state.scroll_to_reveal_item(2);
    let last_row = draw_rows(&state, 100., [0.; 2], |_| 10., 9, cx);
    assert_eq!(last_row, Some((px(90.), px(100.))));
}
