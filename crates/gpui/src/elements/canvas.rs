use refineable::Refineable as _;

use crate::{
    App, Bounds, Display, Element, ElementId, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, Pixels, Style, StyleRefinement, Styled, Visibility, Window,
    element::{ElementBox, element_box},
};

/// Construct a canvas element with the given paint callback.
/// Useful for adding short term custom drawing to a view.
pub fn canvas<T>(
    prepaint: impl 'static + FnOnce(Bounds<Pixels>, &mut Window, &mut App) -> T,
    paint: impl 'static + FnOnce(Bounds<Pixels>, T, &mut Window, &mut App),
) -> Canvas<T> {
    Canvas {
        callbacks: element_box!((Some(prepaint), Some(paint)), dyn CanvasCallbacks<T>),
        style: StyleRefinement::default(),
        cursor_hitbox: None,
    }
}

/// A canvas element, meant for accessing the low level paint API without defining a whole
/// custom element
pub struct Canvas<T> {
    callbacks: ElementBox<dyn CanvasCallbacks<T>>,
    style: StyleRefinement,
    cursor_hitbox: Option<Hitbox>,
}

trait CanvasCallbacks<T> {
    fn prepaint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) -> T;
    fn paint(&mut self, bounds: Bounds<Pixels>, state: T, window: &mut Window, cx: &mut App);
}

impl<T, P, F> CanvasCallbacks<T> for (Option<P>, Option<F>)
where
    P: FnOnce(Bounds<Pixels>, &mut Window, &mut App) -> T,
    F: FnOnce(Bounds<Pixels>, T, &mut Window, &mut App),
{
    fn prepaint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) -> T {
        self.0.take().unwrap()(bounds, window, cx)
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, state: T, window: &mut Window, cx: &mut App) {
        self.1.take().unwrap()(bounds, state, window, cx)
    }
}

impl<T: 'static> Element for Canvas<T> {
    type RequestLayoutState = Style;
    type PrepaintState = Option<T>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (crate::LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<T> {
        if style.display == Display::None {
            return None;
        }

        if style.mouse_cursor.is_some() {
            self.cursor_hitbox = Some(window.insert_hitbox(bounds, HitboxBehavior::Normal));
        }
        let invisible = style.visibility == Visibility::Hidden;
        Some(window.with_invisible_contents(invisible, |window| {
            window.with_element_opacity(style.opacity, |window| {
                window.with_text_style(style.text_style().cloned(), |window| {
                    window.with_content_clip(window.overflow_clip(bounds, style), |window| {
                        self.callbacks.prepaint(bounds, window, cx)
                    })
                })
            })
        }))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(prepaint) = prepaint.take() else {
            return;
        };
        match style.visibility {
            Visibility::Visible => window.with_element_opacity(style.opacity, |window| {
                style.paint(bounds, window, cx, |window, cx| {
                    if let Some((cursor, hitbox)) =
                        style.mouse_cursor.zip(self.cursor_hitbox.as_ref())
                        && !cx.has_active_drag()
                    {
                        window.set_cursor_style(cursor, hitbox);
                    }
                    window.with_text_style(style.text_style().cloned(), |window| {
                        window.with_content_clip(window.overflow_clip(bounds, style), |window| {
                            self.callbacks.paint(bounds, prepaint, window, cx)
                        })
                    })
                });
            }),
            Visibility::Hidden => {}
        }
    }
}

impl<T> Styled for Canvas<T> {
    fn style(&mut self) -> &mut crate::StyleRefinement {
        &mut self.style
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyElement, Context, CursorStyle, IntoElement as _, Modifiers, ParentElement as _, Render,
        TestAppContext, black, container_query, div, fill, image_cache, point, px, retain_all,
        size,
    };
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    fn elements_without_listeners_show_their_cursor_style(cx: &mut TestAppContext) {
        struct Page(fn() -> AnyElement);

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl crate::IntoElement {
                (self.0)()
            }
        }

        let elements: [fn() -> AnyElement; 3] = [
            || {
                canvas(|_, _, _| {}, |_, _, _, _| {})
                    .size(px(50.))
                    .cursor_crosshair()
                    .into_any_element()
            },
            || {
                container_query(|_, _, _| div())
                    .size(px(50.))
                    .cursor_crosshair()
                    .into_any_element()
            },
            || {
                image_cache(retain_all("images"))
                    .size(px(50.))
                    .child(div())
                    .cursor_crosshair()
                    .into_any_element()
            },
        ];
        for element in elements {
            let (_, cx) = cx.add_window_view(|_, _| Page(element));
            let mut cursor_at = |x: f32| {
                cx.simulate_mouse_move(point(px(x), px(10.)), None, Modifiers::default());
                cx.update(|window, _| window.rendered_frame.cursor_style(window))
            };
            assert_eq!(cursor_at(10.), Some(CursorStyle::Crosshair));
            assert_eq!(cursor_at(60.), None);
        }
    }

    #[gpui::test]
    fn invisible_canvas_is_not_painted(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        let prepaint_size = Rc::new(Cell::new(None));
        let painted = Rc::new(Cell::new(false));

        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let prepaint_size = prepaint_size.clone();
            let painted = painted.clone();
            canvas(
                move |bounds, _, _| prepaint_size.set(Some(bounds.size)),
                move |_, _, _, _| painted.set(true),
            )
            .size(px(10.))
            .bg(black())
            .invisible()
        });

        assert_eq!(prepaint_size.get(), Some(size(px(10.), px(10.))));
        assert!(!painted.get());
        window.update(|window, _| assert!(window.rendered_frame.scene.quads.is_empty()));
    }

    #[gpui::test]
    fn hidden_canvas_skips_both_callbacks(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        let prepainted = Rc::new(Cell::new(false));
        let painted = Rc::new(Cell::new(false));

        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let prepainted = prepainted.clone();
            let painted = painted.clone();
            canvas(
                move |_, _, _| prepainted.set(true),
                move |_, _, window, _| {
                    painted.set(true);
                    let bounds = Bounds::new(point(px(5.), px(5.)), size(px(10.), px(10.)));
                    window.paint_quad(fill(bounds, black()));
                },
            )
            .size(px(10.))
            .hidden()
        });

        window.update(|window, _| {
            assert_eq!(
                (
                    prepainted.get(),
                    painted.get(),
                    window.rendered_frame.scene.quads.len()
                ),
                (false, false, 0),
                "Скрытый Canvas должен пропускать обе фазы и не добавлять quad в сцену",
            );
        });
    }

    #[gpui::test]
    fn canvas_applies_its_text_style_to_both_callbacks(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        let prepaint_color = Rc::new(Cell::new(None));
        let paint_color = Rc::new(Cell::new(None));

        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let prepaint_color = prepaint_color.clone();
            let paint_color = paint_color.clone();
            canvas(
                move |_, window, _| prepaint_color.set(Some(window.text_style().color)),
                move |_, _, window, _| paint_color.set(Some(window.text_style().color)),
            )
            .size(px(10.))
            .text_color(crate::red())
        });

        assert_eq!(
            (prepaint_color.get(), paint_color.get()),
            (Some(crate::red()), Some(crate::red()))
        );
    }

    #[gpui::test]
    fn canvas_overflow_clips_paint_and_hit_testing_together(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        for clipped in [false, true] {
            window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                let canvas = canvas(
                    |bounds, window, _| {
                        let content = Bounds::new(bounds.origin, size(px(20.), px(20.)));
                        window.insert_hitbox(content, crate::HitboxBehavior::Normal)
                    },
                    |_, hitbox, window, _| window.paint_quad(fill(hitbox.bounds, black())),
                )
                .size(px(10.));
                if clipped {
                    canvas.overflow_hidden()
                } else {
                    canvas
                }
            });

            window.update(|window, _| {
                let frame = &window.rendered_frame;
                let quad = &frame.scene.quads[0];
                let visible = quad.bounds.intersect(&quad.content_mask.bounds);
                let hits = |x| !frame.hit_test(point(px(x), px(5.))).ids.is_empty();
                let edge = px(if clipped { 10. } else { 20. });
                assert_eq!(visible.size, size(edge, edge).scale(window.scale_factor()));
                assert!(hits(5.));
                assert_eq!(hits(15.), !clipped);
            });
        }
    }

    #[gpui::test]
    fn canvas_overflow_is_clipped_inside_a_border_rounded_to_device_pixels(
        cx: &mut TestAppContext,
    ) {
        let window = cx.add_empty_window();
        window.update(|window, _| window.set_scale_factor(1.75));
        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            canvas(
                |bounds, window, _| {
                    window.insert_hitbox(bounds, crate::HitboxBehavior::Normal);
                },
                |bounds, _, window, _| window.paint_quad(fill(bounds, black())),
            )
            .size(px(100.))
            .border_1()
            .border_color(crate::red())
            .overflow_hidden()
        });

        window.update(|window, _| {
            let frame = &window.rendered_frame;
            let content = frame
                .scene
                .quads
                .iter()
                .find(|quad| quad.background == black().into())
                .expect("the canvas should paint its quad");
            // The border is 1.75 device pixels wide, painted as 2.
            assert_eq!(
                content.content_mask.bounds,
                Bounds::new(point(2., 2.), size(171., 171.)).map(crate::ScaledPixels)
            );
            let hits = |x: f32| !frame.hit_test(point(px(x / 1.75), px(50.))).ids.is_empty();
            assert!(!hits(1.9));
            assert!(hits(2.1));
        });
    }

    #[gpui::test]
    fn canvas_applies_its_opacity_to_both_callbacks(cx: &mut TestAppContext) {
        let window = cx.add_empty_window();
        let prepaint_opacity = Rc::new(Cell::new(None));

        window.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let prepaint_opacity = prepaint_opacity.clone();
            canvas(
                move |_, window, _| prepaint_opacity.set(Some(window.element_opacity())),
                |bounds, _, window, _| window.paint_quad(fill(bounds, black())),
            )
            .size(px(10.))
            .opacity(0.5)
        });

        assert_eq!(prepaint_opacity.get(), Some(0.5));
        window.update(|window, _| {
            let quad = window
                .rendered_frame
                .scene
                .quads
                .last()
                .expect("the canvas should paint its quad");
            assert_eq!(quad.background.solid.a, 0.5);
        });
    }
}
