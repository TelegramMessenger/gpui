use std::cell::RefCell;
use std::rc::Rc;

use crate::{Context, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div};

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
                .child(crate::deferred(div().text_right().child("deferred")))
        }
    }

    let aligns = Rc::new(RefCell::new(Vec::new()));
    let (_view, mut cx) = cx.add_window_view({
        let aligns = aligns.clone();
        move |_, _| StyledProbe { aligns }
    });
    let cx = &mut cx;
    cx.update(|window, _| window.refresh());
    cx.run_frame();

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

#[crate::test]
fn window_text_style_stack_reuses_slots_without_bleeding_sibling_overrides(
    cx: &mut TestAppContext,
) {
    struct SiblingProbe {
        styles: Rc<RefCell<Vec<(crate::TextAlign, crate::TextStyle)>>>,
    }

    impl Render for SiblingProbe {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let styles = self.styles.clone();
            styles.borrow_mut().clear();

            window.with_text_style(
                Some(crate::TextStyleRefinement {
                    color: Some(crate::red()),
                    font_family: Some("IBM Plex Sans".into()),
                    text_align: Some(crate::TextAlign::Center),
                    ..Default::default()
                }),
                |window| {
                    // Sibling 1 populates optional heap/Arc fields and nested depth.
                    window.with_text_style(
                        Some(crate::TextStyleRefinement {
                            color: Some(crate::blue()),
                            font_fallbacks: Some(crate::FontFallbacks::from_fonts(vec![
                                "FallbackA".into(),
                            ])),
                            text_overflow: Some(crate::TextOverflow::Truncate("...".into())),
                            text_align: Some(crate::TextAlign::Right),
                            line_clamp: Some(2),
                            ..Default::default()
                        }),
                        |window| {
                            styles
                                .borrow_mut()
                                .push((window.text_align(), window.text_style()));
                        },
                    );

                    // Sibling 2 only overrides color; every optional field from Sibling 1 must
                    // revert to the parent's values instead of bleeding through the reused slot.
                    window.with_text_style(
                        Some(crate::TextStyleRefinement {
                            color: Some(crate::green()),
                            ..Default::default()
                        }),
                        |window| {
                            styles
                                .borrow_mut()
                                .push((window.text_align(), window.text_style()));
                        },
                    );
                },
            );

            // After popping the entire stack, both text_align and text_style return to default.
            styles
                .borrow_mut()
                .push((window.text_align(), window.text_style()));

            div()
        }
    }

    let styles = Rc::new(RefCell::new(Vec::new()));
    let (_view, mut cx) = cx.add_window_view({
        let styles = styles.clone();
        move |_, _| SiblingProbe { styles }
    });
    cx.update(|window, _| window.refresh());
    cx.run_frame();

    let recorded = styles.borrow();
    assert_eq!(recorded.len(), 3);

    assert_eq!(recorded[0].0, crate::TextAlign::Right);
    assert_eq!(recorded[0].1.color, crate::blue());
    assert_eq!(recorded[0].1.font_family, "IBM Plex Sans");
    assert!(recorded[0].1.font_fallbacks.is_some());
    assert!(recorded[0].1.text_overflow.is_some());
    assert_eq!(recorded[0].1.line_clamp, Some(2));

    assert_eq!(recorded[1].0, crate::TextAlign::Center);
    assert_eq!(recorded[1].1.color, crate::green());
    assert_eq!(recorded[1].1.font_family, "IBM Plex Sans");
    assert!(recorded[1].1.font_fallbacks.is_none());
    assert!(recorded[1].1.text_overflow.is_none());
    assert_eq!(recorded[1].1.line_clamp, None);

    assert_eq!(recorded[2].0, crate::TextAlign::Left);
    assert_eq!(recorded[2].1, crate::TextStyle::default());
}
