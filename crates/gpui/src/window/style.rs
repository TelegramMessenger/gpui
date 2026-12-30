use crate::{
    AbsoluteLength, App, BorderStyle, Bounds, BoxShadow, Corners, Display, Edges, Fill, Hsla,
    Overflow, Pixels, Point, ScaledPixels, Style, StyleRefinement, TextStyleRefinement, Window,
    color::BackgroundTag, point, px, quad, window::ClipBounds,
};

impl ClipBounds {
    #[inline]
    pub(crate) fn is_clipped_out(self, bounds: Bounds<Pixels>) -> bool {
        !bounds.is_empty() && self.intersect(bounds.into()).is_empty()
    }
}

impl Window {
    /// Pushes a `TextStyleRefinement` onto the text style stack without cloning.
    /// Must be paired with [`Self::pop_text_style`].
    #[inline]
    pub(crate) fn push_text_style(&mut self, style: TextStyleRefinement) {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.text_style_stack.push(style);
    }

    /// Pops and returns the top `TextStyleRefinement` from the text style stack.
    #[inline]
    pub(crate) fn pop_text_style(&mut self) -> Option<TextStyleRefinement> {
        self.text_style_stack.pop()
    }

    /// Pops the top `TextStyleRefinement` directly into `dest`, avoiding returning the
    /// large refinement value through an `Option` wrapper.
    #[inline]
    pub(crate) fn pop_text_style_into(&mut self, dest: &mut TextStyleRefinement) {
        self.text_style_stack.pop_into(dest);
    }

    /// Pops and discards the top `TextStyleRefinement` without moving it back to the caller.
    #[inline]
    pub(crate) fn pop_text_style_discard(&mut self) {
        self.text_style_stack.pop_discard();
    }

    #[inline]
    pub(crate) fn overflow_clip_for_refinement(
        &self,
        bounds: Bounds<Pixels>,
        style: &StyleRefinement,
    ) -> Option<ClipBounds> {
        if style.overflow.x.unwrap_or(Overflow::Visible) == Overflow::Visible
            && style.overflow.y.unwrap_or(Overflow::Visible) == Overflow::Visible
        {
            return None;
        }
        if style
            .border_color
            .is_some_and(|color| !color.is_transparent())
        {
            let border_widths = Edges {
                top: style.border_widths.top.unwrap_or_default(),
                right: style.border_widths.right.unwrap_or_default(),
                bottom: style.border_widths.bottom.unwrap_or_default(),
                left: style.border_widths.left.unwrap_or_default(),
            };
            let bounds = self.snap_bounds(bounds);
            let widths = self.snap_border_widths(border_widths.to_pixels(self.rem_size()));
            let scale = self.scale_factor();
            let unscale = |point: Point<ScaledPixels>| point.map(|edge| px(edge.0 / scale));
            Some(ClipBounds::new(
                unscale(bounds.origin + point(widths.left, widths.top)),
                unscale(bounds.bottom_right() - point(widths.right, widths.bottom)),
            ))
        } else {
            Some(ClipBounds::from(bounds))
        }
    }
}

/// Use this struct for interfacing with the 'debug_below' styling from your own elements.
/// If a parent element has this style set on it, then this struct will be set as a global in
/// GPUI.
#[cfg(debug_assertions)]
pub struct DebugBelow;

#[cfg(debug_assertions)]
impl crate::Global for DebugBelow {}

pub(crate) struct PendingStylePaint {
    bounds: Bounds<Pixels>,
    corner_radii: Corners<Pixels>,
    border_widths: Edges<AbsoluteLength>,
    border_color: Hsla,
    border_style: BorderStyle,
    paint_border: bool,
    record_culled_border: bool,
    #[cfg(debug_assertions)]
    sets_debug_below: bool,
}

impl PendingStylePaint {
    #[inline]
    pub(crate) fn finish(self, window: &mut Window, cx: &mut App) {
        if self.record_culled_border {
            window.rendered_frame.scene.record_culled_primitive();
        } else if self.paint_border {
            let border_widths = self.border_widths.to_pixels(window.rem_size());
            let mut background = self.border_color;
            background.a = 0.;
            window.paint_quad(quad(
                self.bounds,
                self.corner_radii,
                background,
                border_widths,
                self.border_color,
                self.border_style,
            ));
        }

        #[cfg(debug_assertions)]
        if self.sets_debug_below {
            cx.remove_global::<DebugBelow>();
        }
        #[cfg(not(debug_assertions))]
        let _ = cx;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_resolved_fields_before(
    display: Display,
    background: Option<&Fill>,
    box_shadow: &[BoxShadow],
    border_color: Option<Hsla>,
    border_widths: Edges<AbsoluteLength>,
    border_style: BorderStyle,
    corner_radii: Corners<AbsoluteLength>,
    #[cfg(debug_assertions)] debug: bool,
    #[cfg(debug_assertions)] debug_below: bool,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    #[cfg(debug_assertions)] cx: &mut App,
    #[cfg(not(debug_assertions))] _cx: &mut App,
) -> PendingStylePaint {
    let noop = PendingStylePaint {
        bounds,
        corner_radii: Corners::default(),
        border_widths: Edges::default(),
        border_color: Hsla::default(),
        border_style,
        paint_border: false,
        record_culled_border: false,
        #[cfg(debug_assertions)]
        sets_debug_below: false,
    };

    // A hidden element has no size, but the spread of its shadow would still show.
    if display == Display::None {
        return noop;
    }

    // A nested `debug_below` must leave the global to the outermost one.
    #[cfg(debug_assertions)]
    let sets_debug_below = debug_below && !cx.has_global::<DebugBelow>();
    #[cfg(debug_assertions)]
    if sets_debug_below {
        cx.set_global(DebugBelow)
    }

    #[cfg(debug_assertions)]
    if debug || cx.has_global::<DebugBelow>() {
        window.paint_quad(crate::outline(bounds, crate::red(), BorderStyle::default()));
    }

    if background.is_none() && box_shadow.is_empty() && border_color.is_none() {
        return PendingStylePaint {
            #[cfg(debug_assertions)]
            sets_debug_below,
            ..noop
        };
    }

    let border_visible = border_color.is_some_and(|color| !color.is_transparent())
        && border_widths.any(|length| !length.is_zero());

    if box_shadow.is_empty()
        && window.rendered_frame.records.is_at_root()
        && !window.rendered_frame.scene.composite_recording()
        && window
            .snap_bounds(bounds)
            .intersect(&window.snapped_content_mask().bounds)
            .is_empty()
    {
        if background
            .and_then(Fill::color)
            .is_some_and(|color| !color.is_transparent())
        {
            window.rendered_frame.scene.record_culled_primitive();
        }
        return PendingStylePaint {
            record_culled_border: border_visible,
            #[cfg(debug_assertions)]
            sets_debug_below,
            ..noop
        };
    }

    let rem_size = window.rem_size();
    let corner_radii = if corner_radii == Corners::default() {
        Corners::default()
    } else {
        corner_radii
            .to_pixels(rem_size)
            .clamp_radii_for_quad_size(bounds.size)
    };

    if !box_shadow.is_empty() {
        window.paint_drop_shadows(bounds, corner_radii, box_shadow);
    }

    let background_color = background.and_then(Fill::color);
    if background_color.is_some_and(|color| !color.is_transparent()) {
        let mut bg_border_color = match background_color {
            Some(color) => match color.tag {
                BackgroundTag::Solid
                | BackgroundTag::PatternSlash
                | BackgroundTag::Checkerboard => color.solid,

                BackgroundTag::LinearGradient => color
                    .colors
                    .first()
                    .map(|stop| stop.color)
                    .unwrap_or_default(),
            },
            None => Hsla::default(),
        };
        bg_border_color.a = 0.;
        window.paint_quad(quad(
            bounds,
            corner_radii,
            background_color.unwrap_or_default(),
            Edges::default(),
            bg_border_color,
            border_style,
        ));
    }

    if box_shadow.iter().any(|shadow| shadow.inset) {
        let (bounds, corner_radii) = inside_border(border_widths, bounds, corner_radii, window);
        window.paint_inset_shadows(bounds, corner_radii, box_shadow);
    }

    PendingStylePaint {
        bounds,
        corner_radii,
        border_widths,
        border_color: border_color.unwrap_or_default(),
        border_style,
        paint_border: border_visible,
        record_culled_border: false,
        #[cfg(debug_assertions)]
        sets_debug_below,
    }
}

/// The area inside the border, where CSS draws inset shadows. The border is painted
/// last and would cover a shadow drawn under it.
fn inside_border(
    border_widths: Edges<AbsoluteLength>,
    bounds: Bounds<Pixels>,
    corner_radii: Corners<Pixels>,
    window: &Window,
) -> (Bounds<Pixels>, Corners<Pixels>) {
    let border = border_widths.to_pixels(window.rem_size());
    if !border_widths.any(|width| !width.is_zero()) {
        return (bounds, corner_radii);
    }

    // Snapped like the border quad, so the two meet at every scale factor.
    let outer = window.snap_bounds(bounds);
    let widths = window.snap_border_widths(border);
    let near = outer.origin + point(widths.left, widths.top);
    let far = outer.bottom_right() - point(widths.right, widths.bottom);
    let far = point(far.x.max(near.x), far.y.max(near.y));
    let scale_factor = window.scale_factor();
    let unscale = |point: Point<ScaledPixels>| point.map(|edge| px(edge.0 / scale_factor));
    let inside = Bounds::from_corners(unscale(near), unscale(far));

    let inner_radius = |radius: Pixels, x: Pixels, y: Pixels| (radius - x.max(y)).max(px(0.));
    let corner_radii = Corners {
        top_left: inner_radius(corner_radii.top_left, border.left, border.top),
        top_right: inner_radius(corner_radii.top_right, border.right, border.top),
        bottom_right: inner_radius(corner_radii.bottom_right, border.right, border.bottom),
        bottom_left: inner_radius(corner_radii.bottom_left, border.left, border.bottom),
    }
    .clamp_radii_for_quad_size(inside.size);
    (inside, corner_radii)
}

impl StyleRefinement {
    /// Paints background and shadows directly from `self` and returns the pending border
    /// paint state so callers can mutate disjoint fields while painting children.
    #[inline]
    pub(crate) fn paint_before_children(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> PendingStylePaint {
        let display = self.display.unwrap_or(Display::Block);
        let box_shadow = self.box_shadow.as_deref().unwrap_or(&[]);
        #[cfg(debug_assertions)]
        let debug = self.debug.unwrap_or(false);
        #[cfg(debug_assertions)]
        let debug_below = self.debug_below.unwrap_or(false);
        let border_widths = Edges {
            top: self.border_widths.top.unwrap_or_default(),
            right: self.border_widths.right.unwrap_or_default(),
            bottom: self.border_widths.bottom.unwrap_or_default(),
            left: self.border_widths.left.unwrap_or_default(),
        };
        let corner_radii = Corners {
            top_left: self.corner_radii.top_left.unwrap_or_default(),
            top_right: self.corner_radii.top_right.unwrap_or_default(),
            bottom_right: self.corner_radii.bottom_right.unwrap_or_default(),
            bottom_left: self.corner_radii.bottom_left.unwrap_or_default(),
        };
        paint_resolved_fields_before(
            display,
            self.background.as_ref(),
            box_shadow,
            self.border_color,
            border_widths,
            self.border_style.unwrap_or_default(),
            corner_radii,
            #[cfg(debug_assertions)]
            debug,
            #[cfg(debug_assertions)]
            debug_below,
            bounds,
            window,
            cx,
        )
    }

    /// Paints the background, shadows, and border directly from a base `StyleRefinement`,
    /// avoiding resolving or cloning visual fields into a separate `Style`.
    #[inline]
    pub(crate) fn paint(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
        continuation: impl FnOnce(&mut Window, &mut App),
    ) {
        let pending = self.paint_before_children(bounds, window, cx);
        continuation(window, cx);
        pending.finish(window, cx);
    }
}

impl Style {
    /// Paints background and shadows from `self` and returns the pending border paint state.
    #[inline]
    pub(crate) fn paint_before_children(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> PendingStylePaint {
        paint_resolved_fields_before(
            self.display,
            self.background.as_ref(),
            &self.box_shadow,
            self.border_color,
            self.border_widths,
            self.border_style,
            self.corner_radii,
            #[cfg(debug_assertions)]
            self.debug,
            #[cfg(debug_assertions)]
            self.debug_below,
            bounds,
            window,
            cx,
        )
    }

    /// Paints the background of an element styled with this style.
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
        continuation: impl FnOnce(&mut Window, &mut App),
    ) {
        let pending = self.paint_before_children(bounds, window, cx);
        continuation(window, cx);
        pending.finish(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Bounds, BoxShadow, Corners, Style, StyleRefinement, TestAppContext, blue, canvas, div,
        green, linear_color_stop, linear_gradient, point, prelude::*, px, red, size,
    };
    use refineable::Refineable;

    #[gpui::test]
    fn style_refinement_paint_matches_resolved_style_paint(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let cases: Vec<(&str, Bounds<crate::Pixels>, StyleRefinement)> = vec![
            (
                "empty",
                Bounds::new(point(px(10.), px(10.)), size(px(40.), px(30.))),
                StyleRefinement::default(),
            ),
            (
                "solid_bg_and_border",
                Bounds::new(point(px(10.), px(10.)), size(px(40.), px(30.))),
                StyleRefinement::default()
                    .bg(red())
                    .border(px(3.))
                    .border_color(blue())
                    .rounded(px(6.)),
            ),
            (
                "gradient_and_shadows",
                Bounds::new(point(px(12.), px(12.)), size(px(44.), px(34.))),
                StyleRefinement::default()
                    .bg(linear_gradient(
                        45.,
                        linear_color_stop(red(), 0.),
                        linear_color_stop(green(), 1.),
                    ))
                    .border(px(2.))
                    .border_color(blue())
                    .rounded(px(8.))
                    .shadow(vec![
                        BoxShadow::new(px(2.), px(3.), blue()).blur_radius(px(4.)),
                        BoxShadow::new(px(0.), px(0.), red())
                            .spread_radius(px(2.))
                            .inset(),
                    ]),
            ),
            (
                "display_none_with_shadow",
                Bounds::new(point(px(10.), px(10.)), size(px(40.), px(30.))),
                StyleRefinement::default().hidden().bg(red()).shadow(vec![
                    BoxShadow::new(px(0.), px(0.), blue()).spread_radius(px(5.)),
                ]),
            ),
            (
                "clipped_out_bg_and_border",
                Bounds::new(point(px(300.), px(300.)), size(px(40.), px(30.))),
                StyleRefinement::default()
                    .bg(red())
                    .border(px(2.))
                    .border_color(blue()),
            ),
            (
                "offscreen_bounds_with_visible_drop_shadow",
                Bounds::new(point(px(102.), px(10.)), size(px(40.), px(30.))),
                StyleRefinement::default().bg(red()).shadow(vec![
                    BoxShadow::new(px(-8.), px(0.), blue()).spread_radius(px(4.)),
                ]),
            ),
        ];

        for (name, bounds, refinement) in cases {
            let mut paint_case = |direct: bool| {
                let refinement = refinement.clone();
                cx.draw(
                    point(px(0.), px(0.)),
                    size(px(100.), px(100.)),
                    move |_, _| {
                        let refinement = refinement.clone();
                        div().size_full().overflow_hidden().child(canvas(
                            |_, _, _| (),
                            move |_, _, window, cx| {
                                if direct {
                                    refinement.paint(bounds, window, cx, |_, _| {});
                                } else {
                                    let style = Style::default().refined(refinement.clone());
                                    style.paint(bounds, window, cx, |_, _| {});
                                }
                            },
                        ))
                    },
                );
                cx.update(|window, _| {
                    let scene = &window.rendered_frame.scene;
                    (
                        scene.quads.clone(),
                        scene.shadows.clone(),
                        scene.culled_primitives(),
                    )
                })
            };

            let direct = paint_case(true);
            let resolved = paint_case(false);
            assert_eq!(direct.0, resolved.0, "{name}: quads");
            assert_eq!(direct.1, resolved.1, "{name}: shadows");
            assert_eq!(direct.2, resolved.2, "{name}: culled_primitives");
            if name == "offscreen_bounds_with_visible_drop_shadow" {
                assert_eq!(direct.1.len(), 1, "{name}: the shadow reaches into view");
            }
        }
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn inset_shadow_lies_inside_the_border(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            let ring = BoxShadow::new(px(0.), px(0.), red())
                .spread_radius(px(2.))
                .inset();
            div()
                .size(px(50.))
                .border(px(4.))
                .border_color(red())
                .rounded(px(10.))
                .shadow(vec![ring])
        });
        cx.update(|window, _| {
            let scale = window.scale_factor();
            let [shadow] = window.rendered_frame.scene.shadows.as_slice() else {
                panic!("expected one shadow");
            };
            let inside = Bounds::new(point(px(4.), px(4.)), size(px(42.), px(42.)));
            assert_eq!(shadow.bounds, inside.scale(scale));
            assert_eq!(shadow.corner_radii, Corners::all(px(6.)).scale(scale));
        });
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn hidden_element_paints_no_shadow(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        for (hidden, shadows) in [(false, 1), (true, 0)] {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                let ring = BoxShadow::new(px(0.), px(0.), red()).spread_radius(px(2.));
                div().size_full().child(
                    div()
                        .size(px(50.))
                        .shadow(vec![ring])
                        .when(hidden, |element| element.hidden()),
                )
            });
            let painted = cx.update(|window, _| window.rendered_frame.scene.shadows.len());
            assert_eq!(painted, shadows, "hidden: {hidden}");
        }
    }

    #[cfg(debug_assertions)]
    #[gpui::test]
    fn nested_debug_below_keeps_outlining_later_siblings(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();

        let [single, nested] = [false, true].map(|nested| {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                div()
                    .size(px(50.))
                    .debug_below()
                    .child(
                        div()
                            .size(px(10.))
                            .when(nested, |inner| inner.debug_below()),
                    )
                    .child(div().size(px(10.)))
            });
            cx.update(|window, _| window.rendered_frame.scene.quads.len())
        });

        assert_ne!(single, 0);
        assert_eq!(nested, single);
    }
}
