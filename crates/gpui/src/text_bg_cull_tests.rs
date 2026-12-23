use crate::{
    AppContext as _, Bounds, ContentMask, Context, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, StyledText, TextAlign, TextRun, Window, black, canvas, div, hsla,
    point, px, size,
};

#[crate::test]
fn wrapped_line_paint_background_culls_offscreen_rows(cx: &mut crate::TestAppContext) {
    let ran = std::rc::Rc::new(std::cell::Cell::new(false));
    struct View {
        ran: std::rc::Rc<std::cell::Cell<bool>>,
    }
    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let ran = self.ran.clone();
            canvas(
                |_, _, _| {},
                move |_, _, window, cx| {
                    let word_count = 24usize;
                    let word = "alpha ";
                    let text = SharedString::from(word.repeat(word_count));
                    let runs: Vec<TextRun> = (0..word_count)
                        .map(|ix| TextRun {
                            len: word.len(),
                            color: black(),
                            background_color: Some(hsla(
                                ix as f32 / word_count as f32,
                                0.7,
                                0.5,
                                1.0,
                            )),
                            ..TextRun::default()
                        })
                        .collect();

                    let line_height = px(20.);
                    let wrap_width = px(120.);
                    let wrapped = window
                        .text_system()
                        .shape_text(text, px(15.), &runs, Some(wrap_width), None)
                        .unwrap()
                        .pop()
                        .unwrap();
                    assert!(wrapped.row_count() >= 6);

                    let origin = point(px(12.), px(100.));
                    let total_height = wrapped.size(line_height).height;
                    let bounds = Bounds::new(origin, size(wrap_width, total_height));

                    let quads = |window: &mut Window| {
                        window
                            .flatten_painted_scene()
                            .quads
                            .iter()
                            .map(|quad| (quad.bounds, quad.background.solid))
                            .collect::<Vec<_>>()
                    };

                    let empty_mask = Some(ContentMask {
                        bounds: Bounds::new(origin, size(wrap_width, px(0.))),
                    });
                    window.clear_painted_scene();
                    window.with_content_mask(empty_mask, |window| {
                        wrapped
                            .paint_background(
                                origin,
                                line_height,
                                TextAlign::Left,
                                Some(bounds),
                                window,
                                cx,
                            )
                            .unwrap();
                    });
                    assert!(quads(window).is_empty());

                    for offset in [px(-300.), total_height + px(40.)] {
                        let offscreen_mask = Some(ContentMask {
                            bounds: Bounds::new(
                                point(px(0.), origin.y + offset),
                                size(px(400.), line_height * 2.),
                            ),
                        });
                        window.clear_painted_scene();
                        window.with_content_mask(offscreen_mask, |window| {
                            wrapped
                                .paint_background(
                                    origin,
                                    line_height,
                                    TextAlign::Left,
                                    Some(bounds),
                                    window,
                                    cx,
                                )
                                .unwrap();
                        });
                        assert!(quads(window).is_empty());
                    }

                    let full_mask = Some(ContentMask {
                        bounds: Bounds::new(
                            point(px(0.), px(0.)),
                            size(px(800.), total_height + px(400.)),
                        ),
                    });
                    window.clear_painted_scene();
                    window.with_content_mask(full_mask, |window| {
                        wrapped
                            .paint_background(
                                origin,
                                line_height,
                                TextAlign::Left,
                                Some(bounds),
                                window,
                                cx,
                            )
                            .unwrap();
                    });
                    let all_quads = quads(window);
                    assert!(all_quads.len() >= 6);

                    let mid_mask = Some(ContentMask {
                        bounds: Bounds::new(
                            point(px(0.), origin.y + line_height * 2.25),
                            size(px(400.), line_height * 2.5),
                        ),
                    });
                    window.clear_painted_scene();
                    let snapped = window.with_content_mask(mid_mask, |window| {
                        wrapped
                            .paint_background(
                                origin,
                                line_height,
                                TextAlign::Left,
                                Some(bounds),
                                window,
                                cx,
                            )
                            .unwrap();
                        window.content_mask_snapped().bounds
                    });
                    let culled_quads = quads(window);
                    assert!(!culled_quads.is_empty());
                    assert!(culled_quads.len() < all_quads.len());

                    let expected: Vec<_> = all_quads
                        .into_iter()
                        .filter(|(quad_bounds, _)| {
                            quad_bounds.bottom() > snapped.top()
                                && quad_bounds.top() < snapped.bottom()
                        })
                        .collect();
                    assert_eq!(culled_quads, expected);
                    ran.set(true);
                },
            )
        }
    }

    let ran_clone = ran.clone();
    let window = cx.add_window(move |_, _| View { ran: ran_clone });
    cx.update_window(window.into(), |_, window, _| {
        window.refresh();
    })
    .unwrap();
    cx.run_until_parked();
    assert!(ran.get());
}

#[crate::test]
fn styled_text_paint_culls_offscreen_backgrounds(cx: &mut crate::TestAppContext) {
    use crate::HighlightStyle;

    let line_count = 40usize;
    let mut text = String::new();
    let mut highlights = Vec::with_capacity(line_count);
    for ix in 0..line_count {
        let start = text.len();
        text.push_str(&format!("line-{ix:03}-highlighted-text"));
        let end = text.len();
        highlights.push((
            start..end,
            HighlightStyle {
                background_color: Some(hsla(ix as f32 / line_count as f32, 0.7, 0.5, 1.0)),
                ..Default::default()
            },
        ));
        if ix + 1 < line_count {
            text.push('\n');
        }
    }
    let text = SharedString::from(text);

    struct View {
        text: SharedString,
        highlights: Vec<(std::ops::Range<usize>, HighlightStyle)>,
        clipped: bool,
    }

    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let styled = StyledText::new(self.text.clone()).with_highlights(self.highlights.clone());
            let mut container = div().w(px(300.)).text_size(px(15.)).line_height(px(20.));
            if self.clipped {
                container = container.h(px(60.)).overflow_hidden();
            }
            container.child(styled)
        }
    }

    let window = cx.add_window(|_, _| View {
        text,
        highlights,
        clipped: true,
    });
    let mut visual = crate::VisualTestContext::from_window(*window, cx);
    visual.refresh().unwrap();
    let clipped_quads = visual.update(|window, _| window.flatten_painted_scene().quads.len());
    assert!(clipped_quads > 0 && clipped_quads < 10);

    visual.update(|window, cx| {
        window
            .root::<View>()
            .flatten()
            .unwrap()
            .update(cx, |view, cx| {
                view.clipped = false;
                cx.notify();
            });
    });
    visual.refresh().unwrap();
    let unclipped_quads = visual.update(|window, _| window.flatten_painted_scene().quads.len());
    assert!(unclipped_quads >= line_count);
    assert!(clipped_quads < unclipped_quads);
}
