use std::cell::RefCell;
use std::rc::Rc;

use crate::{
    Context, IntoElement, ListAlignment, ListState, ParentElement, Render, Styled, TestAppContext,
    Window, div, px,
};

#[crate::test]
fn list_state_remeasure_and_splice_ignore_inverted_ranges() {
    let state = ListState::new(5, ListAlignment::Top, px(100.));
    assert_eq!(state.item_count(), 5);

    #[allow(clippy::reversed_empty_ranges)]
    state.remeasure_items(4..2);
    assert_eq!(state.item_count(), 5);

    #[allow(clippy::reversed_empty_ranges)]
    state.splice(4..2, 1);
    assert_eq!(state.item_count(), 6);
}

#[crate::test]
fn window_text_style_stack_tracks_nested_sibling_and_deferred_styles(cx: &mut TestAppContext) {
    struct StyledProbe {
        aligns: Rc<RefCell<Vec<(crate::TextAlign, crate::Hsla)>>>,
    }

    impl Render for StyledProbe {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let aligns = self.aligns.clone();
            let red = crate::red();
            let blue = crate::blue();
            let green = crate::green();
            aligns.borrow_mut().clear();

            window.with_text_style(
                Some(crate::TextStyleRefinement {
                    color: Some(red),
                    text_align: Some(crate::TextAlign::Center),
                    ..Default::default()
                }),
                |window| {
                    aligns
                        .borrow_mut()
                        .push((window.text_align(), window.text_style().color));
                    window.with_text_style(
                        Some(crate::TextStyleRefinement {
                            color: Some(blue),
                            text_align: Some(crate::TextAlign::Right),
                            ..Default::default()
                        }),
                        |window| {
                            aligns
                                .borrow_mut()
                                .push((window.text_align(), window.text_style().color));
                        },
                    );
                    aligns
                        .borrow_mut()
                        .push((window.text_align(), window.text_style().color));
                    window.with_text_style(
                        Some(crate::TextStyleRefinement {
                            color: Some(green),
                            ..Default::default()
                        }),
                        |window| {
                            aligns
                                .borrow_mut()
                                .push((window.text_align(), window.text_style().color));
                        },
                    );
                },
            );
            aligns
                .borrow_mut()
                .push((window.text_align(), window.text_style().color));

            div()
                .text_color(red)
                .child(div().text_center().child("centered"))
                .child(crate::deferred(
                    div().text_right().child("deferred"),
                ))
        }
    }

    let aligns = Rc::new(RefCell::new(Vec::new()));
    let (_view, cx) = cx.add_window_view({
        let aligns = aligns.clone();
        move |_, _| StyledProbe { aligns }
    });
    cx.refresh().unwrap();

    assert_eq!(
        *aligns.borrow(),
        vec![
            (crate::TextAlign::Center, crate::red()),
            (crate::TextAlign::Right, crate::blue()),
            (crate::TextAlign::Center, crate::red()),
            (crate::TextAlign::Center, crate::green()),
            (crate::TextAlign::Left, crate::black()),
        ]
    );
}
